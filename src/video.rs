use crate::model::{Camera, Config};
use crate::zoom::{anchor, Zoom};
use anyhow::{Context, Result};
use gst::prelude::*;
use gtk::prelude::WidgetExt;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(PartialEq, Debug, Clone, Copy)]
pub enum Health {
    Waiting,
    Running,
    Ended,
    Failed,
    Unauthorized,
}

pub struct Observation {
    pub width: i32,
    pub height: i32,
    pub hw: bool,
    pub rendered: u64,
    pub dropped: Option<u64>,
}

pub struct Feed {
    pub pipeline: gst::Pipeline,
    pub widget: gtk::Widget,
    sink: gst::Element,
    transform: Option<gst::Element>,
    zoom: Arc<Mutex<ZoomState>>,
    square_pixels: bool,
    // filesrc can open or reopen its location after the initial state change.
    _clip: Option<File>,
    pub hw: bool,
    live: bool,
    frames: u64,
    last: Instant,
    state: Health,
}

#[derive(Default)]
struct ZoomState {
    zoom: Zoom,
    input: Option<(i32, i32)>,
    editing: bool,
}

impl ZoomState {
    fn restore(&mut self, filter: &gst::Element, hw: bool, zoom: Zoom) {
        self.zoom = zoom;
        // GL accepts normalized coordinates now. Software crop gets its
        // dimensions from this clip's first CAPS event, before preroll.
        self.apply(filter, hw);
    }

    fn editing(&mut self, filter: &gst::Element, hw: bool, editing: bool) {
        if self.editing != editing {
            self.editing = editing;
            self.apply(filter, hw);
        }
    }

    fn apply(&self, filter: &gst::Element, hw: bool) {
        let full_frame = Zoom::default();
        let zoom = if self.editing {
            &full_frame
        } else {
            &self.zoom
        };
        if hw {
            let scale = zoom.scale() as f32;
            let (x, y) = zoom.translation();
            filter.set_properties(&[
                ("scale-x", &scale),
                ("scale-y", &scale),
                ("translation-x", &x),
                ("translation-y", &y),
            ]);
            return;
        }
        let Some((w, h)) = self.input else { return };
        let [left, right, top, bottom] = zoom.crop(w, h);
        filter.set_properties(&[
            ("left", &left),
            ("right", &right),
            ("top", &top),
            ("bottom", &bottom),
        ]);
    }
}

fn watch_software_crop(filter: &gst::Element, state: Arc<Mutex<ZoomState>>) -> Result<()> {
    // videocrop includes its current pixel offsets in caps queries. A smaller
    // input can therefore be rejected before the CAPS event even arrives.
    // gtksink accepts any frame size, so advertise the common raw formats
    // independently of the previous offsets. Only actual events change zoom.
    let pad = filter.static_pad("sink").context("Missing crop input")?;
    let output = filter.static_pad("src").context("Missing crop output")?;
    pad.add_probe(
        gst::PadProbeType::QUERY_DOWNSTREAM | gst::PadProbeType::PUSH,
        move |pad, info| {
            let formats = || {
                pad.pad_template_caps()
                    .intersect(&output.peer_query_caps(None))
            };
            match info.query_mut().map(|q| q.view_mut()) {
                Some(gst::QueryViewMut::Caps(q)) => {
                    let mut caps = formats();
                    if let Some(request) = q.filter() {
                        caps = request.intersect(&caps);
                    }
                    q.set_result(&caps);
                }
                Some(gst::QueryViewMut::AcceptCaps(q)) => {
                    q.set_result(q.caps().is_subset(&formats()));
                }
                _ => return gst::PadProbeReturn::Ok,
            }
            gst::PadProbeReturn::Handled
        },
    )
    .context("Cannot monitor crop negotiation")?;
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |pad, info| {
        if let Some(gst::EventView::Caps(caps)) = info.event().map(|e| e.view()) {
            if let (Some(video), Some(filter), Ok(mut state)) =
                (caps.caps().structure(0), pad.parent_element(), state.lock())
            {
                if let (Ok(w), Ok(h)) = (video.get::<i32>("width"), video.get::<i32>("height")) {
                    if state.input != Some((w, h)) {
                        state.input = Some((w, h));
                        if !state.editing && state.zoom.scale() > 1. {
                            state.apply(&filter, false);
                        }
                    }
                }
            }
        }
        gst::PadProbeReturn::Ok
    })
    .context("Cannot monitor crop resolution")?;
    Ok(())
}

impl Feed {
    pub fn playback(config: &Config, cam: &Camera, file: File, zoom: Zoom) -> Result<Self> {
        let path = format!("/proc/self/fd/{}", file.as_raw_fd());
        let mut feed = Self::new(config, cam, Some(Path::new(&path)), true)?;
        feed._clip = Some(file);
        // Keep a single sample for the review player only. A paused sink may
        // be showing a preroll frame ahead of the pipeline's clock.
        feed.sink.set_property("enable-last-sample", true);
        if let (Some(filter), Ok(mut state)) = (&feed.transform, feed.zoom.lock()) {
            state.restore(filter, feed.hw, zoom);
        }
        Ok(feed)
    }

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
            let delay = kestrel_wall::stream::low_delay(codec);
            format!("nv{codec}dec{delay} ! video/x-raw(memory:GLMemory) ! glcolorconvert ! {transform}gtkglsink")
        } else {
            format!("avdec_{codec} ! videoconvert ! {transform}gtksink")
        };
        let description = format!(
            "{input} ! {codec}parse name=parsed ! {decode} name=output sync={} enable-last-sample=false",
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
            kestrel_wall::stream::wait_for_keyframe(
                &pipeline.by_name("parsed").context("Missing parser")?,
            )?;
        }
        let sink = pipeline.by_name("output").context("No video widget")?;
        if cam.force_square_pixels {
            // Correct the pixel shape, keeping the entire frame fitted to its tile.
            sink.set_property("video-aspect-ratio-override", gst::Fraction::new(1, 1));
        }
        let widget = sink.property::<gtk::Widget>("widget");
        let transform = pipeline.by_name("zoom");
        let zoom = Arc::new(Mutex::new(ZoomState::default()));
        if let Some(filter) = transform.as_ref().filter(|_| !hw) {
            watch_software_crop(filter, zoom.clone())?;
        }
        Ok(Self {
            transform,
            zoom,
            square_pixels: cam.force_square_pixels,
            _clip: None,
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
    fn dimensions(&self) -> Option<(i32, i32, f64)> {
        // Use the unmodified source dimensions even after a software crop.
        let filter = self.transform.as_ref().unwrap_or(&self.sink);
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
        Some((w, h, aspect))
    }

    pub fn aspect(&self) -> Option<f64> {
        self.dimensions().map(|(_, _, aspect)| aspect)
    }

    pub fn observation(&self) -> Option<Observation> {
        if self.state != Health::Running {
            return None;
        }
        let (width, height, _) = self.dimensions()?;
        let stats = self.sink.property::<gst::Structure>("stats");
        Some(Observation {
            width,
            height,
            hw: self.hw,
            rendered: self.frames,
            dropped: stats.get("dropped").ok(),
        })
    }

    /// Editing uses the whole picture without losing the operator's zoom.
    pub fn editing(&mut self, editing: bool) {
        if let (Some(filter), Ok(mut state)) = (&self.transform, self.zoom.lock()) {
            state.editing(filter, self.hw, editing);
        }
    }

    pub fn current_zoom(&self) -> Zoom {
        self.zoom.lock().map(|state| state.zoom).unwrap_or_default()
    }

    pub fn zoom(&mut self, steps: f64, pointer: (f64, f64)) -> Option<f64> {
        let filter = self.transform.as_ref()?;
        let aspect = self.aspect()?;
        let size = (
            self.widget.allocated_width(),
            self.widget.allocated_height(),
        );
        let mut state = self.zoom.lock().ok()?;
        if state.editing || !state.zoom.scroll(steps, anchor(pointer, size, aspect)) {
            return None;
        }
        state.apply(filter, self.hw);
        Some(state.zoom.scale())
    }
    pub fn start(&mut self) {
        self.last = Instant::now();
        if kestrel_wall::stream::play(&self.pipeline).is_err() {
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
                gst::ClockTime::from_nseconds((seconds.max(0.) * 1e9).round() as u64),
            )
            .is_ok();
        if accepted {
            self.state = Health::Running;
        }
        accepted
    }
    pub fn displayed_time(&self) -> Option<f64> {
        let sample = self.sink.property::<Option<gst::Sample>>("last-sample")?;
        let segment = sample.segment()?.downcast_ref::<gst::ClockTime>()?;
        let pts = segment.to_stream_time(sample.buffer()?.pts()?)?;
        Some(pts.nseconds() as f64 / 1e9)
    }
    pub fn position(&self) -> Option<f64> {
        self.pipeline
            .query_position::<gst::ClockTime>()
            .map(|p| p.nseconds() as f64 / 1e9)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_zoom_applies_to_the_first_paused_frame_and_seek() -> Result<()> {
        gst::init()?;
        let mut zoom = Zoom::default();
        zoom.scroll(4., (0.75, 0.25));
        // Use the same normalized viewport across two different source sizes.
        for (width, height) in [(640, 480), (320, 180)] {
            let pipeline = gst::parse_launch(&format!(
                "videotestsrc num-buffers=60 ! video/x-raw,format=BGRx,width={width},height={height},framerate=10/1 ! \
                 videocrop name=zoom ! fakesink name=output sync=false"
            ))?.downcast::<gst::Pipeline>().unwrap();
            let filter = pipeline.by_name("zoom").unwrap();
            let output = pipeline.by_name("output").unwrap();
            let state = Arc::new(Mutex::new(ZoomState::default()));
            watch_software_crop(&filter, state.clone())?;
            state.lock().unwrap().restore(&filter, false, zoom);
            let check = |expected: Zoom| -> Result<()> {
                let (result, actual, _) = pipeline.state(gst::ClockTime::from_seconds(3));
                result?;
                anyhow::ensure!(actual == gst::State::Paused);
                let frame = output
                    .property::<Option<gst::Sample>>("last-sample")
                    .context("No preroll")?;
                let video = frame.caps().unwrap().structure(0).unwrap();
                let [left, right, top, bottom] = expected.crop(width, height);
                anyhow::ensure!(video.get::<i32>("width")? == width - left - right);
                anyhow::ensure!(video.get::<i32>("height")? == height - top - bottom);
                anyhow::ensure!(filter.property::<i32>("left") == left);
                anyhow::ensure!(filter.property::<i32>("top") == top);
                Ok(())
            };
            let result = (|| {
                pipeline.set_state(gst::State::Paused)?;
                check(zoom)?;
                // Multiple wheel changes can be rendered with one seek. The
                // pipeline should stay paused and keep the requested time.
                let mut adjusted = zoom;
                adjusted.scroll(2., (0.25, 0.75));
                adjusted.scroll(2., (0.25, 0.75));
                state.lock().unwrap().restore(&filter, false, adjusted);
                let at = gst::ClockTime::from_seconds(1);
                pipeline.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE, at)?;
                check(adjusted)?;
                anyhow::ensure!(pipeline.query_position::<gst::ClockTime>() == Some(at));
                Ok::<_, anyhow::Error>(())
            })();
            pipeline.set_state(gst::State::Null)?;
            result?;
        }
        Ok(())
    }

    #[test]
    fn restored_gl_zoom_sets_scale_and_offsets_before_playback() -> Result<()> {
        gst::init()?;
        let filter = gst::ElementFactory::make("gltransformation").build()?;
        let mut zoom = Zoom::default();
        zoom.scroll(4., (0.75, 0.25));
        let mut state = ZoomState::default();
        state.restore(&filter, true, zoom);
        assert_eq!(state.zoom, zoom);
        assert_eq!(filter.property::<f32>("scale-x"), 2.);
        assert_eq!(filter.property::<f32>("scale-y"), 2.);
        assert_eq!(filter.property::<f32>("translation-x"), -0.25);
        assert_eq!(filter.property::<f32>("translation-y"), 0.25);
        Ok(())
    }

    #[test]
    fn software_crop_survives_a_smaller_stream_while_zoomed() -> Result<()> {
        gst::init()?;
        let pipeline = gst::parse_launch(
            "videotestsrc is-live=true ! capsfilter name=size caps=video/x-raw,width=640,height=480 ! \
             videoconvert ! videocrop name=zoom ! video/x-raw,format=BGRx ! fakesink sync=false",
        )?
        .downcast::<gst::Pipeline>()
        .unwrap();
        let filter = pipeline.by_name("zoom").unwrap();
        let size = pipeline.by_name("size").unwrap();
        let output = filter.static_pad("src").unwrap();
        let state = Arc::new(Mutex::new(ZoomState::default()));
        state.lock().unwrap().zoom.scroll(8., (0.5, 0.5));
        watch_software_crop(&filter, state.clone())?;
        pipeline.set_state(gst::State::Playing)?;
        let bus = pipeline.bus().unwrap();
        let check = |dimensions| -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                if bus.pop_filtered(&[gst::MessageType::Error]).is_some() {
                    anyhow::bail!("GStreamer rejected the stream");
                }
                if let Some(caps) = output.current_caps() {
                    let video = caps.structure(0).unwrap();
                    if (video.get::<i32>("width")?, video.get::<i32>("height")?) == dimensions {
                        return Ok(());
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            anyhow::bail!("Timed out waiting for the new crop")
        };
        let resize = |w: i32, h: i32| {
            size.set_property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", w)
                    .field("height", h)
                    .build(),
            );
        };
        let result = check((160, 120)).and_then(|()| {
            resize(128, 96);
            check((32, 24))?;
            state.lock().unwrap().editing(&filter, false, true);
            check((128, 96))?;
            resize(480, 320);
            check((480, 320))?;
            state.lock().unwrap().editing(&filter, false, false);
            check((120, 80))
        });
        pipeline.set_state(gst::State::Null)?;
        result
    }
}
