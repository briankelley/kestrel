use crate::model::{Camera, Config};
use crate::zoom::{anchor, Zoom};
use anyhow::{Context, Result};
use gst::prelude::*;
use gtk::prelude::WidgetExt;
use std::path::Path;
use std::time::{Duration, Instant};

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
    transform: Option<gst::Element>,
    zoom: Zoom,
    square_pixels: bool,
    crop_size: Option<(i32, i32)>,
    pub hw: bool,
    live: bool,
    frames: u64,
    last: Instant,
    state: Health,
}

impl Feed {
    pub fn new(config: &Config, cam: &Camera, file: Option<&Path>, zoomable: bool) -> Result<Self> {
        let codec = &cam.codec;
        let hw = gst::ElementFactory::find(&format!("nv{codec}dec")).is_some()
            && gst::ElementFactory::find("gtkglsink").is_some()
            && gst::ElementFactory::find("glcolorconvert").is_some();
        let zoomable = zoomable
            && gst::ElementFactory::find(if hw { "gltransformation" } else { "videocrop" })
                .is_some();
        let input = if file.is_some() {
            "filesrc name=source ! qtdemux name=m m.video_0 ! queue".to_string()
        } else {
            kestrel_wall::stream::input(cam, false)
        };
        let transform = match (zoomable, hw) {
            (false, _) => "",
            (true, true) => "gltransformation name=zoom ! ",
            (true, false) => "videocrop name=zoom ! ",
        };
        let decode = if hw {
            format!("nv{codec}dec max-display-delay=0 ! video/x-raw(memory:GLMemory) ! glcolorconvert ! {transform}gtkglsink")
        } else {
            format!("avdec_{codec} ! videoconvert ! {transform}gtksink")
        };
        let description = format!(
            "{input} ! {codec}parse ! {decode} name=output sync={} enable-last-sample=false",
            file.is_some()
        );
        let pipeline = match gst::parse_launch(&description) {
            Err(_) if zoomable => return Self::new(config, cam, file, false),
            other => other?,
        }
        .downcast::<gst::Pipeline>()
        .ok()
        .context("No pipeline")?;
        let source = pipeline.by_name("source").context("No source")?;
        if let Some(path) = file {
            // Never substitute a different path after the archive checked containment.
            let location = path.to_str().context("Video path must use UTF-8")?;
            source.set_property("location", location);
        } else {
            kestrel_wall::stream::configure(&source, config, cam);
        }
        let sink = pipeline.by_name("output").context("No video widget")?;
        if cam.force_square_pixels {
            // Correct the pixel shape, keeping the entire frame fitted to its tile.
            sink.set_property("video-aspect-ratio-override", gst::Fraction::new(1, 1));
        }
        let widget = sink.property::<gtk::Widget>("widget");
        Ok(Self {
            transform: pipeline.by_name("zoom"),
            zoom: Zoom::default(),
            square_pixels: cam.force_square_pixels,
            crop_size: None,
            pipeline,
            widget,
            sink,
            hw,
            live: file.is_none(),
            frames: 0,
            last: Instant::now(),
            state: Health::Waiting,
        })
    }
    pub fn zoom(&mut self, steps: f64, pointer: (f64, f64)) -> Option<f64> {
        let filter = self.transform.as_ref()?;
        // Use the unmodified source dimensions even after a software crop.
        let caps = filter.static_pad("sink")?.current_caps()?;
        let video = caps.structure(0)?;
        let w = video.get::<i32>("width").ok()?;
        let h = video.get::<i32>("height").ok()?;
        let mut aspect = w as f64 / h as f64;
        if !self.square_pixels {
            if let Ok(par) = video.get::<gst::Fraction>("pixel-aspect-ratio") {
                if par.numer() > 0 {
                    aspect *= par.numer() as f64 / par.denom() as f64;
                }
            }
        }
        let size = (
            self.widget.allocated_width(),
            self.widget.allocated_height(),
        );
        if !self.zoom.scroll(steps, anchor(pointer, size, aspect)) {
            return None;
        }
        if self.hw {
            let scale = self.zoom.scale() as f32;
            let (x, y) = self.zoom.translation();
            filter.set_properties(&[
                ("scale-x", &scale),
                ("scale-y", &scale),
                ("translation-x", &x),
                ("translation-y", &y),
            ]);
        } else {
            self.crop_size = (self.zoom.scale() > 1.).then_some((w, h));
            self.apply_crop(filter, w, h);
        }
        Some(self.zoom.scale())
    }
    fn apply_crop(&self, filter: &gst::Element, w: i32, h: i32) {
        let [left, right, top, bottom] = self.zoom.crop(w, h);
        filter.set_properties(&[
            ("left", &left),
            ("right", &right),
            ("top", &top),
            ("bottom", &bottom),
        ]);
    }
    fn refresh_crop(&mut self) -> Option<()> {
        let previous = self.crop_size?;
        let filter = self.transform.as_ref()?;
        let caps = filter.static_pad("sink")?.current_caps()?;
        let video = caps.structure(0)?;
        let w = video.get::<i32>("width").ok()?;
        let h = video.get::<i32>("height").ok()?;
        if previous != (w, h) {
            self.apply_crop(filter, w, h);
            self.crop_size = Some((w, h));
        }
        Some(())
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
            self.state = Health::Running;
        }
        accepted
    }
    pub fn position(&self) -> f64 {
        self.pipeline
            .query_position::<gst::ClockTime>()
            .map(|p| p.mseconds() as f64 / 1000.)
            .unwrap_or(0.)
    }
    pub fn check(&mut self) -> Health {
        self.refresh_crop();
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
