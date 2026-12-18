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

pub struct Feed {
    pub pipeline: gst::Pipeline,
    pub widget: gtk::Widget,
    sink: gst::Element,
    pub hw: bool,
    _file: Option<Rc<File>>,
    live: bool,
    frames: u64,
    last_seek: f64,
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
        let accepted = self
            .pipeline
            .seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                gst::ClockTime::from_mseconds((seconds.max(0.) * 1000.) as u64),
            )
            .is_ok();
        if accepted {
            self.last_seek = seconds.max(0.);
            self.state = Health::Running;
        }
        accepted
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
                gst::MessageView::Eos(_) => {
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
