use crate::model::{Camera, Config};
use anyhow::{Context, Result};
use gst::prelude::*;
use std::time::{Duration, Instant};
use std::{fs::File, os::fd::AsRawFd, rc::Rc};

#[derive(PartialEq, Debug, Clone, Copy)]
pub enum Health {
    Waiting,
    Running,
    Ended,
    Failed,
    Unauthorized,
}

// A flushing seek resets the decoder, but an earlier EOS may still be
// queued on the bus. Keep the sequence number of the accepted seek so
// errors and an immediate EOS from the new segment still reach the player.
fn send_seek(pipeline: &gst::Pipeline, rate: f64, target: gst::ClockTime) -> Option<gst::Seqnum> {
    let event = gst::event::Seek::new(
        rate,
        gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
        gst::SeekType::Set,
        target,
        gst::SeekType::None,
        gst::ClockTime::NONE,
    );
    let seqnum = event.seqnum();
    pipeline.send_event(event).then_some(seqnum)
}

fn current_eos(message: &gst::MessageRef, seek: Option<gst::Seqnum>) -> bool {
    seek.is_none_or(|seqnum| message.seqnum() >= seqnum)
}

pub struct Feed {
    pub pipeline: gst::Pipeline,
    pub widget: gtk::Widget,
    sink: gst::Element,
    pub hw: bool,
    _file: Option<Rc<File>>,
    live: bool,
    frames: u64,
    last_seek: f64,
    seek_seqnum: Option<gst::Seqnum>,
    last: Instant,
    state: Health,
}

impl Feed {
    pub fn new(config: &Config, cam: &Camera, file: Option<Rc<File>>) -> Result<Self> {
        let codec = &cam.codec;
        let hw = gst::ElementFactory::find(&format!("nv{codec}dec")).is_some()
            && gst::ElementFactory::find("gtkglsink").is_some()
            && gst::ElementFactory::find("glcolorconvert").is_some();
        let input = if file.is_some() {
            "filesrc name=source ! qtdemux name=m m.video_0 ! queue".to_string()
        } else {
            kestrel_wall::stream::input(cam, false)
        };
        let decode = if hw {
            format!("nv{codec}dec max-display-delay=0 ! video/x-raw(memory:GLMemory) ! glcolorconvert ! gtkglsink")
        } else {
            format!("avdec_{codec} ! videoconvert ! gtksink")
        };
        let description = format!(
            "{input} ! {codec}parse ! {decode} name=output sync={} enable-last-sample=false",
            file.is_some()
        );
        let pipeline = gst::parse_launch(&description)?
            .downcast::<gst::Pipeline>()
            .ok()
            .context("No pipeline")?;
        let source = pipeline.by_name("source").context("No source")?;
        if let Some(clip) = &file {
            // Pin the verified inode until the pipeline is done reopening it.
            source.set_property("location", format!("/proc/self/fd/{}", clip.as_raw_fd()));
        } else {
            kestrel_wall::stream::configure(&source, config, cam);
        }
        let sink = pipeline.by_name("output").context("No video widget")?;
        let widget = sink.property::<gtk::Widget>("widget");
        Ok(Self {
            pipeline,
            widget,
            sink,
            hw,
            live: file.is_none(),
            _file: file,
            frames: 0,
            last_seek: 0.,
            seek_seqnum: None,
            last: Instant::now(),
            state: Health::Waiting,
        })
    }
    pub fn start(&mut self) {
        self.last = Instant::now();
        if self.pipeline.set_state(gst::State::Playing).is_err() {
            self.state = Health::Failed;
        }
    }
    pub fn waiting(&self) -> bool {
        self.state == Health::Waiting
    }
    pub fn seek(&mut self, seconds: f64) -> bool {
        let target = gst::ClockTime::from_mseconds((seconds.max(0.) * 1000.) as u64);
        let Some(seqnum) = send_seek(&self.pipeline, 1., target) else {
            return false;
        };
        self.seek_seqnum = Some(seqnum);
        self.last_seek = seconds.max(0.);
        self.state = Health::Running;
        true
    }
    // At EOS the container duration is an exclusive bound, unlike the
    // timestamp of the last frame. A seek past a short file can itself
    // produce EOS, so never rewind across the requested offset.
    pub fn ended_span(&self) -> Option<f64> {
        if self.state != Health::Ended {
            return None;
        }
        self.pipeline
            .query_duration::<gst::ClockTime>()
            .filter(|duration| !duration.is_zero())
            .map(|duration| (duration.nseconds() as f64 / 1e9).max(self.last_seek))
    }

    pub fn position(&self) -> f64 {
        self.pipeline
            .query_position::<gst::ClockTime>()
            .map(|p| p.mseconds() as f64 / 1000.)
            .unwrap_or(0.)
    }
    pub fn check(&mut self) -> Health {
        let bus = self.pipeline.bus().unwrap();
        while let Some(msg) = bus.pop() {
            match msg.view() {
                gst::MessageView::Eos(_) if current_eos(&msg, self.seek_seqnum) => {
                    self.state = Health::Ended;
                    return self.state;
                }
                gst::MessageView::Error(e) => {
                    // Error details can contain private RTSP URLs.
                    eprintln!(
                        "Video error from {} ({:?})",
                        msg.src().map(|s| s.name().to_string()).unwrap_or_default(),
                        e.error().domain()
                    );
                    self.state = if e.error().matches(gst::ResourceError::NotAuthorized) {
                        Health::Unauthorized
                    } else {
                        Health::Failed
                    };
                    return self.state;
                }
                _ => {}
            }
        }
        let frames = self
            .sink
            .property::<gst::Structure>("stats")
            .get::<u64>("rendered")
            .unwrap_or(0);
        // A paused file can preroll without increasing the rendered-frame count.
        // Once the transition completes, review can apply a queued seek while paused.
        let prerolled = !self.live
            && self.state == Health::Waiting
            && self.pipeline.current_state() == gst::State::Paused
            && self.pipeline.pending_state() == gst::State::VoidPending;
        if frames != self.frames || prerolled {
            self.frames = frames;
            self.last = Instant::now();
            self.state = Health::Running;
        } else if self.live && self.last.elapsed() > Duration::from_secs(12) {
            self.state = Health::Failed;
        }
        self.state
    }
}
impl Drop for Feed {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeking_back_ignores_queued_eos_but_keeps_the_next_end() -> Result<()> {
        gst::init()?;
        let pipeline = gst::parse_launch("videotestsrc num-buffers=1 ! fakesink")?
            .downcast::<gst::Pipeline>()
            .unwrap();
        let bus = pipeline.bus().unwrap();
        let end = || {
            bus.timed_pop_filtered(gst::ClockTime::from_seconds(3), &[gst::MessageType::Eos])
                .context("Missing end of stream")
        };
        let result = (|| -> Result<_> {
            pipeline.set_state(gst::State::Playing)?;
            let first = end()?;
            let seek = send_seek(&pipeline, 1., gst::ClockTime::ZERO).context("Seek rejected")?;
            Ok((first, seek, end()?))
        })();
        pipeline.set_state(gst::State::Null)?;
        let (first, seek, next) = result?;
        assert!(current_eos(&first, None));
        assert!(!current_eos(&first, Some(seek)));
        assert!(current_eos(&next, Some(seek)));
        Ok(())
    }
}
