use crate::model::{Camera, Config};
use crate::zoom::{Adjustment, Zoom};
use anyhow::{Context, Result};
use gst::prelude::*;
use gtk::prelude::{BoxExt, ContainerExt, WidgetExt};
use std::cell::Cell;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

mod live_h264;

#[derive(PartialEq, Debug, Clone, Copy)]
pub enum Health {
    Waiting,
    Running,
    Ended,
    Failed,
    Unauthorized,
}

// A replacement pipeline or flushing seek starts a distinct sink counter,
// even when the next sample has already exceeded the previous total.
fn next_counter() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub struct Observation {
    pub clip_codec: Option<&'static str>,
    pub width: i32,
    pub height: i32,
    pub hw: bool,
    pub rendered: u64,
    pub counter: u64,
    pub dropped: Option<u64>,
}

// Leave room for rapid switches, but never accumulate an unbounded
// number of decoders if file reads are stuck during teardown.
static PLAYBACK_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
// Looping sample tiles can occupy the entire wall for the session. Keep
// the review player's slots free, including during asynchronous teardown.
static SAMPLE_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(36);
pub(crate) type PlaybackSlot = tokio::sync::SemaphorePermit<'static>;

/// A parked decoder can be incompatible with the next file. Its permit
/// remains held until asynchronous teardown finishes. Keep the common path
/// immediate and let GTK continue processing input during a bounded wait.
pub(crate) fn playback_slot(
    ready: impl FnOnce(Option<PlaybackSlot>) + 'static,
) -> Option<glib::JoinHandle<()>> {
    request_slot(&PLAYBACK_SLOTS, Duration::from_secs(2), ready)
}

fn request_slot(
    pool: &'static tokio::sync::Semaphore,
    timeout: Duration,
    ready: impl FnOnce(Option<PlaybackSlot>) + 'static,
) -> Option<glib::JoinHandle<()>> {
    if let Ok(slot) = pool.try_acquire() {
        ready(Some(slot));
        return None;
    }
    Some(
        glib::MainContext::ref_thread_default().spawn_local(async move {
            let slot = glib::future_with_timeout(timeout, pool.acquire())
                .await
                .ok()
                .and_then(Result::ok);
            ready(slot);
        }),
    )
}

/// Keep the decoder choice tied to the same descriptor the archive verified.
/// Inspect on the archive reader thread, never on the GTK event loop.
pub struct PlaybackFile {
    file: File,
    codec: Option<&'static str>,
}

impl PlaybackFile {
    pub fn inspect(file: File) -> Self {
        let codec = kestrel_wall::mp4::playback_codec(&file);
        Self { file, codec }
    }

    pub fn file(&self) -> &File {
        &self.file
    }

    pub fn try_clone(&self) -> Result<Self> {
        Ok(Self {
            file: self.file.try_clone()?,
            codec: self.codec,
        })
    }

    fn compatible(&self, previous: Option<&str>) -> bool {
        self.codec.is_some() && self.codec == previous
    }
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
    transform: Option<gst::Element>,
    gl_update: Option<GlUpdate>,
    picture: Option<Arc<std::sync::Mutex<Picture>>>,
    zoom: Rc<Cell<ZoomState>>,
    viewport_revision: u64,
    square_pixels: bool,
    // filesrc can open or reopen its location after the initial state change.
    clip: Option<File>,
    clip_codec: Option<&'static str>,
    painted_time: Rc<Cell<Option<f64>>>,
    playback_slot: Option<PlaybackSlot>,
    trim: Option<(gst::Pad, gst::PadProbeId)>,
    pub hw: bool,
    watch: Option<gst::bus::BusWatchGuard>,
    live: bool,
    frames: u64,
    last_seek: f64,
    seek_seqnum: Option<gst::Seqnum>,
    counter: u64,
    last: Instant,
    state: Health,
}

// Queue a complete GL viewport at the serialized input of the next buffer.
// The transform and sink are adjacent. For a full-frame reset also wait
// for delivery beyond that input's sink count before enabling edits. This
// excludes an already cropped picture on its way to a stalled gtkglsink.
struct GlUpdate {
    probe: Option<(gst::Pad, gst::PadProbeId)>,
    before: Arc<AtomicU64>,
    armed: Arc<std::sync::Mutex<bool>>,
}

impl GlUpdate {
    fn queue(
        pending: &mut Option<Self>,
        filter: &gst::Element,
        sink: &gst::Element,
        state: ZoomState,
    ) {
        // Cancel an older pending viewport before installing the newest.
        // GL rebuilds its matrix after each property. All four writes must
        // happen on the streaming thread, including a paused seek's preroll.
        *pending = None;
        *pending = Some(Self::arm(filter, sink, move |filter| {
            state.apply_gl(filter)
        }));
    }

    fn arm(
        filter: &gst::Element,
        sink: &gst::Element,
        reset: impl Fn(&gst::Element) + Send + Sync + 'static,
    ) -> Self {
        let armed = Arc::new(std::sync::Mutex::new(true));
        let enabled = armed.clone();
        let transform = filter.downgrade();
        let before = Arc::new(AtomicU64::new(u64::MAX));
        let count = before.clone();
        let sink = sink.downgrade();
        let probe = filter.static_pad("sink").and_then(|pad| {
            let id = pad.add_probe(
                gst::PadProbeType::BUFFER
                    | gst::PadProbeType::BUFFER_LIST
                    | gst::PadProbeType::EVENT_DOWNSTREAM
                    | gst::PadProbeType::EVENT_FLUSH,
                move |_, info| {
                    if let Some(event) = info.event() {
                        // A flushing seek resets the sink count. If the last
                        // input was dropped, arm again before the next input
                        // instead of waiting to exceed the previous loop.
                        if event.type_() == gst::EventType::FlushStop {
                            count.store(u64::MAX, Ordering::Release);
                        }
                        return gst::PadProbeReturn::Ok;
                    }
                    if count.load(Ordering::Acquire) == u64::MAX {
                        // Both operations run on the serialized input of
                        // the same buffer. A magnified frame cannot count
                        // as delivered and a single fresh frame is enough.
                        let Ok(armed) = enabled.lock() else {
                            return gst::PadProbeReturn::Ok;
                        };
                        if !*armed {
                            return gst::PadProbeReturn::Ok;
                        }
                        let Some(filter) = transform.upgrade() else {
                            return gst::PadProbeReturn::Ok;
                        };
                        reset(&filter);
                        if let Some(rendered) = sink.upgrade().and_then(|s| {
                            s.property::<gst::Structure>("stats")
                                .get::<u64>("rendered")
                                .ok()
                        }) {
                            count.store(rendered, Ordering::Release);
                        }
                    }
                    gst::PadProbeReturn::Ok
                },
            )?;
            Some((pad, id))
        });
        // If the probe could not be armed, drawing must stay disabled.
        Self {
            probe,
            before,
            armed,
        }
    }

    fn delivered(&self, rendered: u64) -> bool {
        rendered > self.before.load(Ordering::Acquire)
    }
}

impl Drop for GlUpdate {
    fn drop(&mut self) {
        // Finish or cancel this property update before applying a new zoom.
        if let Ok(mut armed) = self.armed.lock() {
            *armed = false;
        }
        if let Some((pad, id)) = self.probe.take() {
            pad.remove_probe(id);
        }
    }
}

#[derive(Clone, Copy, Default)]
struct ZoomState {
    zoom: Zoom,
    editing: bool,
}

impl ZoomState {
    fn visible(self) -> Zoom {
        if self.editing {
            Zoom::default()
        } else {
            self.zoom
        }
    }

    fn apply_gl(self, filter: &gst::Element) {
        let zoom = self.visible();
        let scale = zoom.scale() as f32;
        let (x, y) = zoom.translation();
        filter.set_properties(&[
            ("scale-x", &scale),
            ("scale-y", &scale),
            ("translation-x", &x),
            ("translation-y", &y),
        ]);
    }
}

fn dimensions(sink: &gst::Element, square_pixels: bool) -> Option<(i32, i32, f64)> {
    let caps = sink.static_pad("sink")?.current_caps()?;
    caps_dimensions(&caps, square_pixels)
}

// CAPS can describe the next frame while gtksink still paints the
// previous one. last-sample keeps the caps paired with the rendered or
// prerolled buffer and does not copy its pixels.
fn retained_dimensions(sink: &gst::Element, square_pixels: bool) -> Option<(i32, i32, f64)> {
    let sample = sink.property::<Option<gst::Sample>>("last-sample")?;
    caps_dimensions(sample.caps()?, square_pixels)
}

fn caps_dimensions(caps: &gst::CapsRef, square_pixels: bool) -> Option<(i32, i32, f64)> {
    let video = caps.structure(0)?;
    let w = video.get::<i32>("width").ok()?;
    let h = video.get::<i32>("height").ok()?;
    if w < 1 || h < 1 {
        return None;
    }
    let mut aspect = w as f64 / h as f64;
    if !square_pixels {
        if let Ok(par) = video.get::<gst::Fraction>("pixel-aspect-ratio") {
            if par.numer() > 0 {
                aspect *= par.numer() as f64 / par.denom() as f64;
            }
        }
    }
    Some((w, h, aspect))
}

// Caps changes are serialized ahead of the corresponding buffers. Never
// use a new ratio for input until a buffer reached the final sink and GTK
// subsequently drew it. This keeps no extra decoded frame per camera.
#[derive(Default)]
struct Picture {
    aspect: Option<f64>,
    before: Option<u64>,
    painted: bool,
}

fn rendered(sink: &gst::Element) -> u64 {
    sink.property::<gst::Structure>("stats")
        .get::<u64>("rendered")
        .unwrap_or(0)
}

impl Picture {
    fn track(sink: &gst::Element, square_pixels: bool) -> Option<Arc<std::sync::Mutex<Self>>> {
        let picture = Arc::new(std::sync::Mutex::new(Self::default()));
        let incoming = picture.clone();
        let pad = sink.static_pad("sink")?;
        let weak = sink.downgrade();
        let events = gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::EVENT_FLUSH;
        pad.add_probe(events, move |_, info| {
            let event = info.event().map(|e| e.view());
            if let Some(gst::EventView::Caps(event)) = event {
                let aspect = caps_dimensions(event.caps(), square_pixels).map(|v| v.2);
                let before = weak.upgrade().map(|sink| rendered(&sink));
                if let Ok(mut state) = incoming.lock() {
                    if state.aspect != aspect {
                        state.aspect = aspect;
                        state.before = before;
                        state.painted = false;
                    }
                }
            } else if matches!(event, Some(gst::EventView::FlushStop(_))) {
                // A sample can loop with new caps but no frame yet.
                if let Ok(mut state) = incoming.lock() {
                    if state.before.is_some() {
                        state.before = Some(0);
                    }
                }
            }
            gst::PadProbeReturn::Ok
        })?;
        Some(picture)
    }

    fn delivered(&mut self, frames: u64, reset: bool) -> bool {
        let changed = self.before.is_some_and(|before| frames > before);
        if changed {
            self.before = None;
        }
        if changed || reset {
            self.painted = false;
        }
        changed || reset
    }

    fn draw(&mut self) -> Option<f64> {
        self.painted = self.before.is_none();
        self.visible()
    }

    fn visible(&self) -> Option<f64> {
        self.aspect.filter(|_| self.painted)
    }
}

// Clip to the same fitted picture as gtksink. Zooming must leave its black
// bars in place, including when the camera uses non-square pixels.
fn zoom_picture(
    cr: &gtk::cairo::Context,
    zoom: Zoom,
    (w, h, aspect): (i32, i32, f64),
    (tile_w, tile_h): (i32, i32),
) {
    // The sink centers on whole pixels but scales by the full fractional size.
    let width = (tile_w as f64).min(tile_h as f64 * aspect);
    let height = (tile_h as f64).min(tile_w as f64 / aspect);
    let x = ((tile_w - width as i32) / 2) as f64;
    let y = ((tile_h - height as i32) / 2) as f64;
    cr.rectangle(x, y, width, height);
    cr.clip();

    let [left, right, top, bottom] = zoom.crop(w, h);
    cr.translate(x, y);
    cr.scale(
        w as f64 / (w - left - right) as f64,
        h as f64 / (h - top - bottom) as f64,
    );
    cr.translate(
        -x - width * left as f64 / w as f64,
        -y - height * top as f64 / h as f64,
    );
}

fn software_view(
    sink: &gst::Element,
    child: gtk::Widget,
    square_pixels: bool,
    state: Rc<Cell<ZoomState>>,
) -> gtk::Widget {
    // Changing the upstream crop can make gtksink draw its previous buffer
    // with the next frame's dimensions. Keep caps stable and transform the
    // sink's existing Cairo draw instead, even on a paused or stalled frame.
    let view = gtk::Box::new(gtk::Orientation::Vertical, 0);
    view.pack_start(&child, true, true, 0);
    child.show();
    let sink = sink.downgrade();
    view.connect_draw(move |view, cr| {
        let zoom = state.get().visible();
        if zoom.scale() == 1. {
            return glib::Propagation::Proceed;
        }
        let Some(video) = sink
            .upgrade()
            .and_then(|sink| retained_dimensions(&sink, square_pixels))
        else {
            return glib::Propagation::Proceed;
        };
        let _ = cr.save();
        cr.set_source_rgb(0., 0., 0.);
        let _ = cr.paint();
        zoom_picture(
            cr,
            zoom,
            video,
            (view.allocated_width(), view.allocated_height()),
        );
        view.propagate_draw(&child, cr);
        let _ = cr.restore();
        glib::Propagation::Stop
    });
    view.upcast()
}

fn live_source(source: &gst::Element, config: &Config, cam: &Camera) {
    kestrel_wall::stream::configure(source, config, cam);
    // Sink teardown stays on GTK. Give the viewer a short grace period to
    // send RTSP TEARDOWN so a group of silent cameras doesn't add 100 ms
    // apiece to a single UI update. The recorder has its own shutdown path.
    source.set_property(
        "teardown-timeout",
        gst::ClockTime::from_mseconds(3).nseconds(),
    );
}

// At a known presentation timestamp on a variable-rate stream, the
// parser's nominal duration may extend a prior picture past the requested
// frame. Keep those reference packets for decoding, but end them at the
// seek boundary. Ordinary scrubs may intentionally land between pictures.
pub(crate) fn trim_preroll(
    pipeline: &gst::Pipeline,
    target: gst::ClockTime,
) -> Option<(gst::Pad, gst::PadProbeId)> {
    let pad = pipeline.by_name("parsed")?.static_pad("src")?;
    let id = pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        let trim = || {
            let segment = pad.sticky_event::<gst::event::Segment>(0)?;
            let segment = segment.segment().downcast_ref::<gst::ClockTime>()?;
            let buffer = info.buffer()?;
            if segment.time()? != target {
                return None;
            }
            let remaining = segment.start()?.checked_sub(buffer.pts()?)?;
            (!remaining.is_zero() && buffer.duration().is_none_or(|d| d > remaining))
                .then_some(remaining)
        };
        if let Some(limit) = trim() {
            if let Some(buffer) = info.buffer_mut() {
                buffer.make_mut().set_duration(limit);
            }
        }
        gst::PadProbeReturn::Ok
    })?;
    Some((pad, id))
}

// A pipeline parsed with a delayed m.video_0 link loses it after its
// first trip back to READY. Attach only the first video track on every open.
fn link_video(pipeline: &gst::Pipeline) -> Result<()> {
    let inlet = pipeline
        .by_name("inlet")
        .and_then(|queue| queue.static_pad("sink"))
        .context("Missing video queue")?;
    let demux = pipeline.by_name("m").context("Missing MP4 reader")?;
    demux.connect_pad_added(move |_, pad| {
        if pad.name() == "video_0" {
            let _ = pad.link(&inlet);
        }
    });
    Ok(())
}

impl Feed {
    pub fn live(config: &Config, cam: &Camera, zoom: Zoom) -> Result<Self> {
        Self::new(config, cam, None, None, zoom, true)
    }

    // Modal previews can be opened again before a previous RTSP teardown
    // finishes. Bound these independently of archive playback and never
    // wait for a stalled decoder on the GTK thread.
    pub fn preview(config: &Config, cam: &Camera) -> Result<Self> {
        static PREVIEWS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let slot = PREVIEWS.try_acquire().context("Preview decoders busy")?;
        let mut feed = Self::live(config, cam, Zoom::default())?;
        feed.playback_slot = Some(slot);
        Ok(feed)
    }

    pub fn recording(
        config: &Config,
        cam: &Camera,
        input: PlaybackFile,
        zoom: Zoom,
        slot: PlaybackSlot,
    ) -> Result<Self> {
        let feed = Self::file_feed(config, cam, input, zoom, slot)?;
        // A paused sink may show a preroll frame ahead of the pipeline
        // clock. Review needs its PTS on both software and hardware sinks.
        feed.sink.set_property("enable-last-sample", true);
        // last-sample may advance while GTK is busy. Only latch a new
        // timestamp when the actual sink widget is drawing, including
        // redraws through the software zoom container.
        let sink = feed.sink.downgrade();
        let painted = feed.painted_time.clone();
        feed.sink
            .property::<gtk::Widget>("widget")
            .connect_draw(move |_, _| {
                if let Some(at) = sink.upgrade().and_then(|sink| Self::sample_time(&sink)) {
                    painted.set(Some(at));
                }
                glib::Propagation::Proceed
            });
        Ok(feed)
    }

    pub fn sample(config: &Config, cam: &Camera, input: PlaybackFile, zoom: Zoom) -> Result<Self> {
        let slot = SAMPLE_SLOTS.try_acquire().context("Sample decoders busy")?;
        Self::file_feed(config, cam, input, zoom, slot)
    }

    fn file_feed(
        config: &Config,
        cam: &Camera,
        input: PlaybackFile,
        zoom: Zoom,
        slot: PlaybackSlot,
    ) -> Result<Self> {
        let PlaybackFile { file, codec } = input;
        let path = format!("/proc/self/fd/{}", file.as_raw_fd());
        let mut feed = Self::new(config, cam, Some(Path::new(&path)), codec, zoom, true)?;
        feed.clip = Some(file);
        feed.playback_slot = Some(slot);
        Ok(feed)
    }

    // Keep the GL sink and decoder context across files from the same
    // selection. READY closes the input. Discard old stream messages and
    // timing probes before opening a new verified descriptor.
    pub fn park(mut self) -> tokio::sync::oneshot::Receiver<Self> {
        let (send, receive) = tokio::sync::oneshot::channel();
        self.watch.take();
        let Some(bus) = self.pipeline.bus() else {
            return receive;
        };
        bus.set_flushing(true);
        let transition = park_playback(self.pipeline.clone());
        // Keep the descriptor, permit and GTK references on this context
        // until READY completes, even when the next file has already won.
        glib::MainContext::ref_thread_default().spawn_local(async move {
            if matches!(transition.await, Ok(true)) {
                if let Some((pad, id)) = self.trim.take() {
                    pad.remove_probe(id);
                }
                self.clip.take();
                let _ = send.send(self);
            }
        });
        receive
    }

    pub fn can_reopen(&self, input: &PlaybackFile) -> bool {
        input.compatible(self.clip_codec)
    }

    /// An inconclusive probe can use the camera's configured fallback only
    /// in a fresh pipeline. A parked parser and decoder have a fixed format.
    pub fn reopen(&mut self, input: PlaybackFile) -> Result<(), PlaybackFile> {
        if !self.can_reopen(&input) {
            return Err(input);
        }
        let file = input.file;
        let path = format!("/proc/self/fd/{}", file.as_raw_fd());
        self.pipeline
            .by_name("source")
            .unwrap()
            .set_property("location", path);
        self.clip = Some(file);
        self.painted_time.set(None);
        self.pipeline.bus().unwrap().set_flushing(false);
        self.state = Health::Waiting;
        self.frames = 0;
        self.last_seek = 0.;
        self.seek_seqnum = None;
        // The widget can outlive the clip. End any gesture held across it.
        self.viewport_revision = self.viewport_revision.wrapping_add(1);
        self.counter = next_counter();
        Ok(())
    }

    fn new(
        config: &Config,
        cam: &Camera,
        file: Option<&Path>,
        clip_codec: Option<&'static str>,
        initial: Zoom,
        gl_zoom: bool,
    ) -> Result<Self> {
        let codec = clip_codec.unwrap_or(&cam.codec);
        // A hardware path without a transform loses saved zoom and cannot
        // zoom while paused. The software renderer supports both cases.
        let hw = gl_zoom
            && gst::ElementFactory::find("gltransformation").is_some()
            && gst::ElementFactory::find(&format!("nv{codec}dec")).is_some()
            && gst::ElementFactory::find("gtkglsink").is_some()
            && gst::ElementFactory::find("glcolorconvert").is_some();
        let input = if file.is_some() {
            "filesrc name=source ! qtdemux name=m queue name=inlet".to_string()
        } else {
            kestrel_wall::stream::input(cam, false)
        };
        let decode = if hw {
            let delay = kestrel_wall::stream::low_delay(codec);
            format!("nv{codec}dec{delay} ! video/x-raw(memory:GLMemory) ! glcolorconvert ! gltransformation name=zoom ! gtkglsink")
        } else {
            let decoder = if file.is_none() {
                kestrel_wall::stream::software_live(codec)
            } else {
                format!("avdec_{codec}")
            };
            format!("{decoder} ! videoconvert ! gtksink")
        };
        let description = format!(
            "{input} ! {codec}parse name=parsed ! {decode} name=output sync={} enable-last-sample=false",
            file.is_some()
        );
        let pipeline = match gst::parse::launch(&description) {
            Err(_) if hw => return Self::new(config, cam, file, clip_codec, initial, false),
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
            link_video(&pipeline)?;
        } else {
            live_source(&source, config, cam);
            let parsed = pipeline.by_name("parsed").context("Missing parser")?;
            kestrel_wall::stream::wait_for_keyframe(&parsed)?;
            live_h264::watch(&parsed);
        }
        let sink = pipeline.by_name("output").context("No video widget")?;
        if cam.force_square_pixels {
            // Correct the pixel shape, keeping the entire frame fitted to its tile.
            sink.set_property("video-aspect-ratio-override", gst::Fraction::new(1, 1));
        }
        let widget = sink.property::<gtk::Widget>("widget");
        let transform = pipeline.by_name("zoom");
        let zoom = Rc::new(Cell::new(ZoomState {
            zoom: initial,
            editing: false,
        }));
        let widget = if hw {
            if let Some(filter) = &transform {
                zoom.get().apply_gl(filter);
            }
            widget
        } else {
            sink.set_property("enable-last-sample", true);
            software_view(&sink, widget, cam.force_square_pixels, zoom.clone())
        };
        Ok(Self {
            transform,
            gl_update: None,
            picture: None,
            zoom,
            viewport_revision: 0,
            square_pixels: cam.force_square_pixels,
            clip: None,
            clip_codec,
            painted_time: Rc::default(),
            playback_slot: None,
            trim: None,
            pipeline,
            widget,
            sink,
            hw,
            watch: None,
            live: file.is_none(),
            frames: 0,
            last_seek: 0.,
            seek_seqnum: None,
            counter: next_counter(),
            last: Instant::now(),
            state: Health::Waiting,
        })
    }
    fn dimensions(&self) -> Option<(i32, i32, f64)> {
        let source = self.transform.as_ref().unwrap_or(&self.sink);
        dimensions(source, self.square_pixels)
    }

    pub fn aspect(&self) -> Option<f64> {
        let video = if self.hw {
            self.dimensions()
        } else {
            retained_dimensions(&self.sink, self.square_pixels)
        };
        video.map(|(_, _, aspect)| aspect)
    }

    pub fn observation(&self) -> Option<Observation> {
        if self.state != Health::Running {
            return None;
        }
        let (width, height, _) = self.dimensions()?;
        let stats = self.sink.property::<gst::Structure>("stats");
        Some(Observation {
            clip_codec: self.clip_codec,
            width,
            height,
            hw: self.hw,
            rendered: stats.get("rendered").ok()?,
            counter: self.counter,
            dropped: stats.get("dropped").ok(),
        })
    }

    pub fn watch_picture(&mut self, invalidate: impl Fn() + 'static) {
        let Some(picture) = Picture::track(&self.sink, self.square_pixels) else {
            return;
        };
        self.picture = Some(picture.clone());
        let zoom = self.zoom.clone();
        let previous = Cell::new(None);
        self.sink
            .property::<gtk::Widget>("widget")
            .connect_draw(move |_, _| {
                let current = picture.lock().ok().and_then(|mut p| p.draw());
                // A new picture may be drawn between two wall ticks. Stop any
                // drag using the old rectangle before the next pointer event.
                let old = previous.replace(current);
                if zoom.get().editing && old.is_some() && old != current {
                    invalidate();
                }
                glib::Propagation::Proceed
            });
    }

    pub fn editing_aspect(&self) -> Option<f64> {
        if self.state != Health::Running || self.gl_update.is_some() {
            return None;
        }
        self.picture.as_ref()?.lock().ok()?.visible()
    }

    fn set_zoom(&mut self, state: ZoomState) {
        let previous = self.zoom.replace(state);
        if previous.visible() == state.visible() {
            return;
        }
        self.viewport_revision = self.viewport_revision.wrapping_add(1);
        if let Some(filter) = &self.transform {
            GlUpdate::queue(&mut self.gl_update, filter, &self.sink, state);
        } else {
            // The next full-frame paint uses the existing software buffer.
            // Until then the old cropped coordinates cannot accept edits.
            if previous.visible().scale() > 1. && state.visible().scale() == 1. {
                if let Some(mut picture) = self.picture.as_ref().and_then(|p| p.lock().ok()) {
                    picture.painted = false;
                }
            }
            self.widget.queue_draw();
        }
    }

    /// Editing uses the whole picture without losing the operator's zoom.
    pub fn editing(&mut self, editing: bool) {
        let state = self.zoom.get();
        if state.editing != editing {
            self.set_zoom(ZoomState { editing, ..state });
        }
    }

    pub fn pan_target(&self) -> (gtk::Widget, u64) {
        (self.widget.clone(), self.viewport_revision)
    }

    pub fn current_zoom(&self) -> Zoom {
        self.zoom.get().zoom
    }

    pub fn zoom(&mut self, change: Adjustment) -> Option<f64> {
        let mut state = self.zoom.get();
        if state.editing || (self.hw && self.transform.is_none()) {
            return None;
        }
        let size = (
            self.widget.allocated_width(),
            self.widget.allocated_height(),
        );
        if !state.zoom.adjust(change, size, self.aspect()?) {
            return None;
        }
        self.set_zoom(state);
        Some(state.zoom.scale())
    }
    pub fn start(&mut self) {
        // Standalone live previews also need painted coordinates, even
        // when there is no wall editor to notify of a geometry change.
        if self.live && self.picture.is_none() {
            self.watch_picture(|| {});
        }
        self.last = Instant::now();
        if kestrel_wall::stream::play(&self.pipeline).is_err() {
            self.state = Health::Failed;
        }
    }
    pub fn preroll(&mut self) {
        self.last = Instant::now();
        if kestrel_wall::stream::preroll(&self.pipeline).is_err() {
            self.state = Health::Failed;
        }
    }
    pub fn waiting(&self) -> bool {
        self.state == Health::Waiting
    }
    pub fn seek(&mut self, seconds: f64) -> bool {
        self.seek_at_rate(seconds, 1., false)
    }
    pub fn seek_at_rate(&mut self, seconds: f64, rate: f64, frame: bool) -> bool {
        if let Some((pad, id)) = self.trim.take() {
            pad.remove_probe(id);
        }
        let target = gst::ClockTime::from_nseconds((seconds.max(0.) * 1e9).round() as u64);
        if frame {
            let Some(trim) = trim_preroll(&self.pipeline, target) else {
                return false;
            };
            self.trim = Some(trim);
        }
        let Some(seqnum) = send_seek(&self.pipeline, rate, target) else {
            return false;
        };
        self.seek_seqnum = Some(seqnum);
        self.last_seek = seconds.max(0.);
        self.counter = next_counter();
        self.state = Health::Running;
        true
    }
    pub fn displayed_time(&self) -> Option<f64> {
        self.painted_time.get()
    }
    fn sample_time(sink: &gst::Element) -> Option<f64> {
        let sample = sink.property::<Option<gst::Sample>>("last-sample")?;
        let segment = sample.segment()?.downcast_ref::<gst::ClockTime>()?;
        let pts = segment.to_stream_time(sample.buffer()?.pts()?)?;
        Some(pts.nseconds() as f64 / 1e9)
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

    pub fn position(&self) -> Option<f64> {
        self.pipeline
            .query_position::<gst::ClockTime>()
            .map(|p| p.nseconds() as f64 / 1e9)
    }
    // Wake just the active player as soon as the next clip can seek or
    // the current one ends. A wall with many cameras keeps its shared timer.
    pub fn watch_playback(&mut self, notify: impl Fn(&gst::MessageRef) + 'static) {
        self.watch = self.pipeline.bus().and_then(|bus| {
            bus.add_watch_local(move |_, message| {
                if matches!(
                    message.type_(),
                    gst::MessageType::AsyncDone | gst::MessageType::Eos | gst::MessageType::Error
                ) {
                    notify(message);
                }
                glib::ControlFlow::Continue
            })
            .ok()
        });
    }

    fn terminal(&mut self, msg: &gst::MessageRef) -> bool {
        match msg.view() {
            gst::MessageView::Eos(_) if current_eos(msg, self.seek_seqnum) => {
                self.state = Health::Ended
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
            }
            _ => return false,
        }
        // Count the final buffer before a looping sample flushes the sink.
        // A frame rendered before an error cannot make a stopped preview
        // appear live on the next poll.
        self.frames = self.check_delivery();
        true
    }

    fn check_delivery(&mut self) -> u64 {
        let frames = rendered(&self.sink);
        let reset = self.gl_update.as_ref().is_some_and(|r| r.delivered(frames));
        if reset {
            self.gl_update = None;
        }
        if self
            .picture
            .as_ref()
            .and_then(|p| p.lock().ok())
            .is_some_and(|mut p| p.delivered(frames, reset))
        {
            self.widget.queue_draw();
        }
        frames
    }

    pub fn check(&mut self) -> Health {
        self.check_message(None)
    }

    pub fn check_message(&mut self, message: Option<&gst::MessageRef>) -> Health {
        if message.is_some_and(|m| self.terminal(m)) {
            return self.state;
        }
        // Only one reader per bus. If installing the watch failed, periodic
        // checks can still handle preroll, failures and clip changes.
        if self.watch.is_none() {
            let bus = self.pipeline.bus().unwrap();
            while let Some(msg) = bus.pop() {
                if self.terminal(&msg) {
                    return self.state;
                }
            }
        }
        let frames = self.check_delivery();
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
// READY can wait for a stalled filesrc just like NULL.
fn park_playback(pipeline: gst::Pipeline) -> gtk::gio::JoinHandle<bool> {
    gtk::gio::spawn_blocking(move || {
        matches!(
            pipeline.set_state(gst::State::Ready),
            Ok(gst::StateChangeSuccess::Success)
        )
    })
}

// Wait for streaming threads away from GTK. Pin the descriptor until
// filesrc is stopped and return the pipeline for final release on GTK.
fn stop_playback(
    pipeline: gst::Pipeline,
    clip: Option<File>,
    slot: PlaybackSlot,
) -> gtk::gio::JoinHandle<gst::Pipeline> {
    gtk::gio::spawn_blocking(move || {
        let _ = pipeline.set_state(gst::State::Null);
        drop(clip);
        drop(slot);
        pipeline
    })
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.watch.take();
        if let Some(slot) = self.playback_slot.take() {
            let widget = self.widget.clone();
            let stopped = stop_playback(self.pipeline.clone(), self.clip.take(), slot);
            glib::MainContext::ref_thread_default().spawn_local(async move {
                drop(stopped.await);
                drop(widget);
            });
        } else {
            let _ = self.pipeline.set_state(gst::State::Null);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_codec_probe_must_not_reuse_a_parked_decoder() -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let input = tempfile::NamedTempFile::new()?;
        input.as_file().set_len(16)?;
        let pinned = File::options()
            .read(true)
            .custom_flags(nix::libc::O_PATH)
            .open(input.path())?;
        assert!(kestrel_wall::mp4::video_codec(&pinned).is_err());
        let fallback = PlaybackFile::inspect(pinned);
        assert!(!fallback.compatible(None));
        assert!(!fallback.compatible(Some("h264")));
        assert!(!fallback.compatible(Some("h265")));
        Ok(())
    }

    #[test]
    fn parked_playback_requires_a_matching_verified_stream_format() -> Result<()> {
        gst::init()?;
        let unknown = PlaybackFile::inspect(tempfile::tempfile()?);
        assert!(!unknown.compatible(None));
        assert!(!unknown.compatible(Some("h264")));
        for (codec, other, encoder) in [
            ("h264", "h265", "x264enc threads=1"),
            (
                "h265",
                "h264",
                "x265enc option-string=pools=none:frame-threads=1",
            ),
        ] {
            let file = tempfile::tempfile()?;
            let pipeline = gst::parse::launch(&format!(
                "videotestsrc pattern=black num-buffers=2 ! \
                 video/x-raw,width=160,height=120,format=I420 ! \
                 {encoder} tune=zerolatency speed-preset=ultrafast ! \
                 {codec}parse ! mp4mux ! filesink location=/proc/self/fd/{}",
                file.as_raw_fd()
            ))?;
            pipeline.set_state(gst::State::Playing)?;
            let end = pipeline.bus().unwrap().timed_pop_filtered(
                gst::ClockTime::from_seconds(6),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            );
            pipeline.set_state(gst::State::Null)?;
            assert!(end.is_some_and(|e| e.type_() == gst::MessageType::Eos));
            let input = PlaybackFile::inspect(file);
            assert!(input.compatible(Some(codec)));
            assert!(!input.compatible(Some(other)));
            assert!(!input.compatible(None));
        }
        Ok(())
    }

    #[test]
    fn seeking_back_ignores_queued_eos_but_keeps_the_next_end() -> Result<()> {
        gst::init()?;
        let pipeline = gst::parse::launch("videotestsrc num-buffers=1 ! fakesink")?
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

    #[test]
    fn decoder_pressure_allows_async_replacement_cancellation_and_timeout() -> Result<()> {
        static POOL: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| -> Result<()> {
            let old = POOL.try_acquire()?;
            let wait = Duration::from_secs(2);
            let (send, receive) = tokio::sync::oneshot::channel();
            let superseded = request_slot(&POOL, wait, move |_| {
                let _ = send.send(());
            })
            .unwrap();
            let (send, next) = tokio::sync::oneshot::channel();
            let _replacement = request_slot(&POOL, wait, move |slot| {
                let _ = send.send(slot);
            })
            .unwrap();
            ctx.spawn_local(async move {
                glib::timeout_future(Duration::from_millis(10)).await;
                superseded.abort();
                drop(old);
            });
            let replacement = ctx.block_on(next)?.context("decoder not replaced")?;
            assert!(ctx.block_on(receive).is_err());
            assert_eq!(POOL.available_permits(), 0);

            let (send, timeout) = tokio::sync::oneshot::channel();
            let _pending = request_slot(&POOL, Duration::from_millis(10), move |slot| {
                let _ = send.send(slot);
            })
            .unwrap();
            assert!(ctx.block_on(timeout)?.is_none());
            drop(replacement);
            assert!(request_slot(&POOL, wait, |slot| assert!(slot.is_some())).is_none());
            assert_eq!(POOL.available_permits(), 1);
            Ok(())
        })?
    }

    #[test]
    fn blocked_playback_teardown_keeps_its_file_and_does_not_block_the_caller() -> Result<()> {
        blocked_transition(false)
    }

    #[test]
    #[ignore = "Run under a private Xvfb display"]
    fn parked_feed_owns_the_clip_until_ready() -> Result<()> {
        gtk::init()?;
        blocked_transition(true)
    }

    fn blocked_transition(ready: bool) -> Result<()> {
        use std::sync::{mpsc, Mutex};
        gst::init()?;
        let pipeline =
            gst::parse::launch("videotestsrc num-buffers=1 ! fakesink name=output sync=false")?
                .downcast::<gst::Pipeline>()
                .unwrap();
        let (entered, blocked) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        pipeline
            .by_name("output")
            .unwrap()
            .static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                let _ = entered.send(());
                let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(5));
                gst::PadProbeReturn::Remove
            })
            .context("Missing output probe")?;
        let file = tempfile::tempfile()?;
        let descriptor = format!("/proc/self/fd/{}", file.as_raw_fd());
        let slot = PLAYBACK_SLOTS.try_acquire()?;
        pipeline.set_state(gst::State::Playing)?;
        blocked.recv_timeout(Duration::from_secs(2))?;
        // GIO delivers the completion on the context that initiated the
        // task. Drive that same context, as the GTK application does.
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| -> Result<()> {
            if ready {
                let feed = Feed {
                    transform: None,
                    gl_update: None,
                    picture: None,
                    zoom: Rc::new(Cell::new(ZoomState {
                        zoom: Zoom::default(),
                        editing: false,
                    })),
                    viewport_revision: 0,
                    square_pixels: false,
                    clip_codec: None,
                    clip: Some(file),
                    painted_time: Rc::default(),
                    playback_slot: Some(slot),
                    trim: None,
                    sink: pipeline.by_name("output").unwrap(),
                    pipeline,
                    widget: gtk::DrawingArea::new().upcast(),
                    hw: false,
                    watch: None,
                    live: false,
                    frames: 0,
                    last_seek: 0.,
                    seek_seqnum: None,
                    counter: next_counter(),
                    last: Instant::now(),
                    state: Health::Waiting,
                };
                let parked = feed.park();
                assert!(Path::new(&descriptor).exists());
                release.send(())?;
                let mut parked =
                    ctx.block_on(glib::future_with_timeout(Duration::from_secs(3), parked))??;
                assert_eq!(parked.pipeline.current_state(), gst::State::Ready);
                assert!(parked.clip.is_none());
                assert!(!Path::new(&descriptor).exists());
                parked.playback_slot.take();
                return Ok(());
            }
            let stopped = stop_playback(pipeline, Some(file), slot);
            // If shutdown was synchronous the probe timed out, dropping wait.
            assert!(Path::new(&descriptor).exists());
            release.send(())?;
            let pipeline = ctx
                .block_on(glib::future_with_timeout(Duration::from_secs(3), stopped))?
                .unwrap();
            assert_eq!(pipeline.current_state(), gst::State::Null);
            Ok(())
        })?
    }

    #[test]
    fn viewer_bounds_teardown_without_changing_the_connection_deadline() -> Result<()> {
        gst::init()?;
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        let cam = &cfg.camera[0];
        let description = kestrel_wall::stream::input(cam, false);
        let pipeline = gst::parse::launch(&format!("{description} ! fakesink"))?
            .downcast::<gst::Pipeline>()
            .unwrap();
        let source = pipeline.by_name("source").unwrap();
        let timeout = source.property::<u64>("tcp-timeout");
        live_source(&source, &cfg, cam);
        assert_eq!(source.property::<u64>("tcp-timeout"), timeout);
        let grace = source.property::<u64>("teardown-timeout");
        assert!((1..=5_000_000).contains(&grace));
        assert_eq!(pipeline.current_state(), gst::State::Null);
        Ok(())
    }

    fn viewport(
        state: ZoomState,
        video: (i32, i32, f64),
        tile: (i32, i32),
    ) -> Result<(f64, f64, f64, f64)> {
        use gtk::cairo::{Context, Format, ImageSurface};
        let surface = ImageSurface::create(Format::Rgb24, tile.0, tile.1)?;
        let cr = Context::new(&surface)?;
        zoom_picture(&cr, state.visible(), video, tile);
        Ok(cr.clip_extents()?)
    }

    #[test]
    fn software_zoom_redraws_the_same_paused_frame_without_seeking() -> Result<()> {
        gst::init()?;
        let mut state = ZoomState::default();
        state.zoom.scroll(4., (0.75, 0.25));
        let pipeline = gst::parse::launch(
            "videotestsrc num-buffers=60 ! video/x-raw,format=BGRx,width=640,height=480,framerate=10/1 ! \
             fakesink name=output sync=false",
        )?
        .downcast::<gst::Pipeline>()
        .unwrap();
        let sink = pipeline.by_name("output").unwrap();
        let wait_for_preroll = || -> Result<()> {
            let (result, actual, _) = pipeline.state(gst::ClockTime::from_seconds(3));
            result?;
            anyhow::ensure!(actual == gst::State::Paused);
            Ok(())
        };
        let result = (|| {
            pipeline.set_state(gst::State::Paused)?;
            wait_for_preroll()?;
            let at = gst::ClockTime::from_seconds(1);
            pipeline.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE, at)?;
            wait_for_preroll()?;
            let frame = || {
                sink.property::<Option<gst::Sample>>("last-sample")
                    .context("No preroll")
            };
            let original = frame()?;
            let video = retained_dimensions(&sink, false).context("No dimensions")?;
            let visible = |state| viewport(state, video, (640, 480));
            anyhow::ensure!(visible(state)? == (240., 60., 560., 300.));
            state.zoom.scroll(4., (0.25, 0.75));
            anyhow::ensure!(visible(state)? == (280., 150., 440., 270.));
            state.zoom.scroll(-12., (0., 0.));
            anyhow::ensure!(visible(state)? == (0., 0., 640., 480.));
            anyhow::ensure!(original.buffer() == frame()?.buffer());
            anyhow::ensure!(pipeline.query_position::<gst::ClockTime>() == Some(at));
            Ok::<_, anyhow::Error>(())
        })();
        pipeline.set_state(gst::State::Null)?;
        result
    }

    #[test]
    fn renegotiation_waits_for_sink_delivery_and_a_new_paint() -> Result<()> {
        use std::sync::{mpsc, Mutex};
        gst::init()?;
        let pipeline = gst::parse::launch(
            "videotestsrc is-live=true ! capsfilter name=size caps=video/x-raw,width=320,height=240 ! fakesink name=sink sync=false",
        )?.downcast::<gst::Pipeline>().unwrap();
        let sink = pipeline.by_name("sink").unwrap();
        let size = pipeline.by_name("size").unwrap();
        let picture = Picture::track(&sink, false).unwrap();
        // Stop the first 16:9 buffer after CAPS and before render.
        let (entered, blocked) = mpsc::sync_channel(1);
        let (release, ready) = mpsc::sync_channel(1);
        let wait = Mutex::new(ready);
        sink.static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |pad, _| {
                if pad
                    .current_caps()
                    .and_then(|c| caps_dimensions(&c, false))
                    .is_some_and(|d| d.1 == 180)
                {
                    let _ = entered.send(());
                    let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(4));
                    return gst::PadProbeReturn::Remove;
                }
                gst::PadProbeReturn::Ok
            })
            .unwrap();
        let delivery = || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let frames = rendered(&sink);
                if picture.lock().unwrap().delivered(frames, false) {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            anyhow::bail!("Missing synthetic frame")
        };
        let result = (|| -> Result<()> {
            pipeline.set_state(gst::State::Playing)?;
            delivery()?;
            assert_eq!(picture.lock().unwrap().draw(), Some(4. / 3.));
            size.set_property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", 320)
                    .field("height", 180)
                    .build(),
            );
            blocked.recv_timeout(Duration::from_secs(3))?;
            assert_eq!(dimensions(&sink, false).unwrap().2, 16. / 9.);
            let draw = retained_dimensions(&sink, false).unwrap();
            assert_eq!(draw, (320, 240, 4. / 3.));
            let mut state = ZoomState::default();
            state.zoom.scroll(4., (0.5, 0.5));
            assert_eq!(viewport(state, draw, (800, 600))?, (200., 150., 600., 450.));
            assert_eq!(picture.lock().unwrap().visible(), None);
            assert_eq!(picture.lock().unwrap().draw(), None);
            release.send(())?;
            delivery()?;
            let draw = retained_dimensions(&sink, false).unwrap();
            assert_eq!(draw, (320, 180, 16. / 9.));
            assert_eq!(
                viewport(state, draw, (800, 600))?,
                (200., 187.5, 600., 412.5)
            );
            let mut state = picture.lock().unwrap();
            assert_eq!(state.visible(), None);
            assert_eq!(state.draw(), Some(16. / 9.));
            assert!(state.delivered(0, true));
            assert_eq!(state.visible(), None);
            assert_eq!(state.draw(), Some(16. / 9.));
            Ok(())
        })();
        pipeline.set_state(gst::State::Null)?;
        result
    }

    fn finished_sample() -> Result<(Feed, gst::Message)> {
        gtk::init()?;
        gst::init()?;
        let cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        let mut cam = cfg.camera[0].clone();
        // An offline wall can select a sample predating a codec change.
        cam.codec = "h265".to_owned();
        let file = tempfile::tempfile()?;
        let create = gst::parse::launch(&format!(
            "videotestsrc num-buffers=3 ! video/x-raw,width=160,height=120,format=I420 ! x264enc threads=1 tune=zerolatency ! h264parse ! mp4mux ! filesink location=/proc/self/fd/{}",
            file.as_raw_fd()
        ))?;
        let eos = |pipeline: &gst::Element| -> Result<gst::Message> {
            pipeline
                .bus()
                .unwrap()
                .timed_pop_filtered(gst::ClockTime::from_seconds(4), &[gst::MessageType::Eos])
                .context("Missing sample EOS")
        };
        create.set_state(gst::State::Playing)?;
        let done = eos(&create);
        create.set_state(gst::State::Null)?;
        done?;
        let input = PlaybackFile::inspect(file);
        let mut feed = Feed::sample(&cfg, &cam, input.try_clone()?, Zoom::default())?;
        assert_eq!(feed.clip_codec, Some("h264"));
        assert_eq!(cam.codec, "h265");
        feed.watch_picture(|| {});
        feed.start();
        let end = eos(feed.pipeline.upcast_ref())?;
        Ok((feed, end))
    }

    #[test]
    #[ignore = "requires an isolated GTK display and software sample plugins"]
    fn stepping_uses_the_last_drawn_frame_while_the_next_preroll_waits() -> Result<()> {
        use gtk::prelude::*;
        let (source, _) = finished_sample()?;
        let file = source.clip.as_ref().unwrap().try_clone()?;
        let cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        let mut cam = cfg.camera[0].clone();
        cam.codec = "h264".to_owned();
        let mut zoom = Zoom::default();
        zoom.scroll(2., (0.5, 0.5));
        let mut feed = Feed::recording(
            &cfg,
            &cam,
            PlaybackFile::inspect(file),
            zoom,
            PLAYBACK_SLOTS.try_acquire()?,
        )?;
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.add(&feed.widget);
        window.show_all();
        feed.preroll();
        let draw = |feed: &Feed, wanted: f64| -> Result<()> {
            let until = Instant::now() + Duration::from_secs(3);
            while !feed
                .displayed_time()
                .is_some_and(|at| (at - wanted).abs() < 0.001)
            {
                anyhow::ensure!(Instant::now() < until, "No draw at {wanted}");
                glib::MainContext::default().iteration(false);
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(())
        };
        draw(&feed, 0.)?;
        assert_eq!(feed.current_zoom().scale(), zoom.scale());
        assert!(feed.seek(1. / 30.));
        feed.pipeline.state(gst::ClockTime::from_seconds(3)).0?;
        let newer = feed
            .sink
            .property::<Option<gst::Sample>>("last-sample")
            .unwrap();
        assert!(newer.buffer().unwrap().pts().unwrap() > gst::ClockTime::ZERO);
        assert_eq!(feed.displayed_time(), Some(0.));
        draw(&feed, 1. / 30.)?;
        window.close();
        Ok(())
    }

    #[test]
    #[ignore = "requires an isolated GTK display and software sample plugins"]
    fn only_a_keyboard_zoom_that_moves_the_viewport_cancels_a_held_click() -> Result<()> {
        use gtk::gdk::{self, EventType::*};
        use std::cell::RefCell;
        let (mut feed, _) = finished_sample()?;
        let key = crate::zoom::focused_key(gdk::keys::constants::plus, false, (160, 120), 4. / 3.)
            .unwrap();
        let change = |steps| Adjustment::Scroll(steps, (80., 60.));
        assert_eq!(feed.zoom(change(4.)), Some(2.));
        let surface = gtk::EventBox::new();
        let feed = Rc::new(RefCell::new(feed));
        let target = feed.clone();
        let pan = feed.clone();
        let clicks = Rc::new(Cell::new(0));
        let observed = clicks.clone();
        crate::zoom::connect(
            &surface,
            move || Some(target.borrow().pan_target()),
            move |_| observed.set(observed.get() + 1),
            move |change| pan.borrow_mut().zoom(change).is_some(),
        );
        let send = |event| {
            let mut button = gdk::Event::new(event)
                .downcast::<gdk::EventButton>()
                .unwrap();
            button.as_mut().button = 1;
            let name = if event == ButtonPress {
                "button-press-event"
            } else {
                "button-release-event"
            };
            surface.emit_by_name::<bool>(name, &[&*button]);
        };
        send(ButtonPress);
        assert!(feed.borrow_mut().zoom(key).is_some());
        send(ButtonRelease);
        assert_eq!(clicks.get(), 0);
        assert_eq!(feed.borrow_mut().zoom(change(12.)), Some(8.));
        send(ButtonPress);
        assert!(feed.borrow_mut().zoom(key).is_none());
        send(ButtonRelease);
        assert_eq!(clicks.get(), 1);
        // A pan changes the viewport too. Its own motion must not
        // invalidate the gesture before the final distance on release.
        send(ButtonPress);
        let start = feed.borrow().current_zoom();
        let mut motion = gdk::Event::new(MotionNotify)
            .downcast::<gdk::EventMotion>()
            .unwrap();
        motion.as_mut().x = 32.;
        surface.emit_by_name::<bool>("motion-notify-event", &[&*motion]);
        assert_ne!(feed.borrow().current_zoom(), start);
        send(ButtonRelease);
        assert_eq!(feed.borrow().current_zoom(), start);
        assert_eq!(clicks.get(), 1);
        // Automatic advance can reuse this widget and its zoom. A press
        // begun on the previous file must not toggle the next one.
        send(ButtonPress);
        let next = feed.borrow().clip.as_ref().unwrap().try_clone()?;
        feed.borrow().pipeline.set_state(gst::State::Ready)?;
        assert!(feed
            .borrow_mut()
            .reopen(PlaybackFile::inspect(next))
            .is_ok());
        send(ButtonRelease);
        assert_eq!(clicks.get(), 1);
        send(ButtonPress);
        send(ButtonRelease);
        assert_eq!(clicks.get(), 2);
        Ok(())
    }

    #[test]
    #[ignore = "requires an isolated GTK display and software sample plugins"]
    fn a_preview_error_after_delivery_never_reuses_the_old_picture_as_live() -> Result<()> {
        for (code, expected) in [
            (gst::ResourceError::Read, Health::Failed),
            (gst::ResourceError::NotAuthorized, Health::Unauthorized),
        ] {
            let (mut feed, _) = finished_sample()?;
            // The sample is now stationary, with frames between checks.
            feed.live = true;
            assert!(rendered(&feed.sink) > feed.frames);
            feed.pipeline
                .bus()
                .unwrap()
                .post(gst::message::Error::builder(code, "Synthetic preview stopped").build())?;
            assert_eq!(feed.check(), expected);
            assert_eq!(feed.check(), expected);
            assert_eq!(
                feed.picture.as_ref().unwrap().lock().unwrap().draw(),
                Some(4. / 3.)
            );
            assert_eq!(feed.editing_aspect(), None);
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires an isolated GTK display and software sample plugins"]
    fn looping_sample_accounts_for_reset_on_final_buffer_before_seeking() -> Result<()> {
        let (mut feed, end) = finished_sample()?;
        let frames = rendered(&feed.sink);
        assert!(frames > 0);
        // Isolate the delivery check from the GL implementation. Its
        // transform probe observed the counter just before the last frame.
        feed.gl_update = Some(GlUpdate {
            probe: None,
            before: Arc::new(AtomicU64::new(frames - 1)),
            armed: Arc::new(std::sync::Mutex::new(true)),
        });
        assert_eq!(feed.check_message(Some(&end)), Health::Ended);
        assert!(feed.gl_update.is_none());
        assert!(feed.seek(0.));
        // A delayed watch notification from the previous loop is stale.
        assert!(!feed.terminal(&end));
        assert_eq!(feed.ended_span(), None);
        assert!(feed.editing_aspect().is_none());
        feed.picture.as_ref().unwrap().lock().unwrap().draw();
        assert_eq!(feed.editing_aspect(), Some(4. / 3.));
        if !feed.hw {
            // An already full-size picture can accept input immediately.
            feed.editing(true);
            assert_eq!(feed.editing_aspect(), Some(4. / 3.));
            feed.editing(false);
            let mut state = feed.zoom.get();
            state.zoom.scroll(4., (0.5, 0.5));
            feed.set_zoom(state);
            feed.picture.as_ref().unwrap().lock().unwrap().draw();
            feed.editing(true);
            assert_eq!(feed.editing_aspect(), None);
            feed.picture.as_ref().unwrap().lock().unwrap().draw();
            assert_eq!(feed.editing_aspect(), Some(4. / 3.));
        }

        // Now simulate the reset input being dropped at the end of a
        // loop. Wait for an actual flushing seek and post-seek delivery.
        let (mut sample, end) = finished_sample()?;
        let frames = rendered(&sample.sink);
        assert!(frames > 0);
        let pending = GlUpdate::arm(&sample.sink, &sample.sink, |_| {});
        pending.before.store(frames, Ordering::Release);
        sample.gl_update = Some(pending);
        assert_eq!(sample.check_message(Some(&end)), Health::Ended);
        assert!(sample.gl_update.is_some());
        assert!(sample.seek(0.));
        assert!(sample.editing_aspect().is_none());
        sample
            .pipeline
            .bus()
            .unwrap()
            .timed_pop_filtered(gst::ClockTime::from_seconds(4), &[gst::MessageType::Eos])
            .context("Missing loop EOS")?;
        assert!(sample.check_delivery() > 0);
        assert!(sample.gl_update.is_none());
        assert!(sample.editing_aspect().is_none());
        sample.picture.as_ref().unwrap().lock().unwrap().draw();
        assert_eq!(sample.editing_aspect(), Some(4. / 3.));
        Ok(())
    }

    #[test]
    fn resetting_a_crop_waits_for_fresh_transform_input_and_sink_delivery() -> Result<()> {
        gst::init()?;
        let pipeline = gst::parse::launch(
            "videotestsrc num-buffers=3 ! identity name=filter ! fakesink name=sink sync=false",
        )?
        .downcast::<gst::Pipeline>()
        .unwrap();
        let sink = pipeline.by_name("sink").unwrap();
        let filter = pipeline.by_name("filter").unwrap();
        let applied = Arc::new(AtomicU64::new(0));
        let count = applied.clone();
        let reset = GlUpdate::arm(&filter, &sink, move |_| {
            count.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(applied.load(Ordering::Relaxed), 0);
        // A sink update before the next input cannot release the editor.
        assert!(!reset.delivered(1));
        let result = (|| {
            pipeline.set_state(gst::State::Paused)?;
            pipeline.state(gst::ClockTime::from_seconds(3)).0?;
            anyhow::ensure!(applied.load(Ordering::Relaxed) == 1);
            anyhow::ensure!(reset.before.load(Ordering::Relaxed) == 0);
            anyhow::ensure!(!reset.delivered(0));
            pipeline.set_state(gst::State::Playing)?;
            let bus = pipeline.bus().unwrap();
            bus.timed_pop_filtered(gst::ClockTime::from_seconds(3), &[gst::MessageType::Eos])
                .context("Missing EOS")?;
            let rendered = sink
                .property::<gst::Structure>("stats")
                .get::<u64>("rendered")?;
            anyhow::ensure!(reset.delivered(rendered));
            anyhow::ensure!(applied.load(Ordering::Relaxed) == 1);
            Ok::<_, anyhow::Error>(())
        })();
        pipeline.set_state(gst::State::Null)?;
        result
    }

    #[test]
    #[ignore = "requires an isolated display with software GL"]
    fn gl_zoom_changes_apply_to_the_next_preroll_as_a_unit() -> Result<()> {
        gst::init()?;
        let pipeline = gst::parse::launch(
            "videotestsrc num-buffers=100 ! video/x-raw,width=160,height=120,framerate=20/1 ! \
             glupload ! glcolorconvert ! gltransformation name=zoom ! fakesink name=sink sync=false",
        )?.downcast::<gst::Pipeline>().unwrap();
        let filter = pipeline.by_name("zoom").unwrap();
        let sink = pipeline.by_name("sink").unwrap();
        let mut pending = None;
        let mut state = ZoomState::default();
        state.apply_gl(&filter);
        let check = |x, y, u, v| {
            anyhow::ensure!(
                (
                    filter.property::<f32>("scale-x"),
                    filter.property::<f32>("scale-y"),
                    filter.property::<f32>("translation-x"),
                    filter.property::<f32>("translation-y")
                ) == (x, y, u, v),
                "Unexpected viewport"
            );
            Ok::<_, anyhow::Error>(())
        };
        let result = (|| -> Result<()> {
            pipeline.set_state(gst::State::Paused)?;
            pipeline.state(gst::ClockTime::from_seconds(3)).0?;
            state.zoom.scroll(2., (0.75, 0.25));
            GlUpdate::queue(&mut pending, &filter, &sink, state);
            state.zoom.scroll(2., (0.75, 0.25));
            GlUpdate::queue(&mut pending, &filter, &sink, state);
            check(1., 1., 0., 0.)?;
            pipeline.seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                gst::ClockTime::from_seconds(1),
            )?;
            pipeline.state(gst::ClockTime::from_seconds(3)).0?;
            check(2., 2., -0.25, 0.25)?;
            state.editing = true;
            GlUpdate::queue(&mut pending, &filter, &sink, state);
            check(2., 2., -0.25, 0.25)?;
            pipeline.set_state(gst::State::Playing)?;
            let bus = pipeline.bus().unwrap();
            bus.timed_pop_filtered(gst::ClockTime::from_seconds(5), &[gst::MessageType::Eos])
                .context("Missing EOS")?;
            check(1., 1., 0., 0.)?;
            anyhow::ensure!(pending.as_ref().unwrap().delivered(rendered(&sink)));
            Ok(())
        })();
        pipeline.set_state(gst::State::Null)?;
        result
    }

    #[test]
    fn restored_gl_zoom_sets_scale_and_offsets_before_playback() -> Result<()> {
        gst::init()?;
        let filter = gst::ElementFactory::make("gltransformation").build()?;
        let mut zoom = Zoom::default();
        zoom.scroll(4., (0.75, 0.25));
        let mut state = ZoomState {
            zoom,
            editing: false,
        };
        state.apply_gl(&filter);
        state.editing = true;
        state.apply_gl(&filter);
        assert_eq!(filter.property::<f32>("scale-x"), 1.);
        assert_eq!(filter.property::<f32>("translation-x"), 0.);
        state.editing = false;
        state.apply_gl(&filter);
        assert_eq!(state.zoom, zoom);
        assert_eq!(filter.property::<f32>("scale-x"), 2.);
        assert_eq!(filter.property::<f32>("scale-y"), 2.);
        assert_eq!(filter.property::<f32>("translation-x"), -0.25);
        assert_eq!(filter.property::<f32>("translation-y"), 0.25);
        Ok(())
    }

    #[test]
    fn software_zoom_refits_after_resize_and_restores_after_editing() -> Result<()> {
        gst::init()?;
        let pipeline = gst::parse::launch(
            "videotestsrc is-live=true ! capsfilter name=size caps=video/x-raw,width=640,height=480,pixel-aspect-ratio=2/1 ! \
             videoconvert ! video/x-raw,format=BGRx ! fakesink name=output sync=false",
        )?
        .downcast::<gst::Pipeline>()
        .unwrap();
        let size = pipeline.by_name("size").unwrap();
        let sink = pipeline.by_name("output").unwrap();
        let mut state = ZoomState::default();
        state.zoom.scroll(8., (0.5, 0.5));
        state.editing = true;
        pipeline.set_state(gst::State::Playing)?;
        let bus = pipeline.bus().unwrap();
        let wait = |width| -> Result<_> {
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                if bus.pop_filtered(&[gst::MessageType::Error]).is_some() {
                    anyhow::bail!("GStreamer rejected the stream");
                }
                if let Some(video) = dimensions(&sink, false).filter(|v| v.0 == width) {
                    return Ok(video);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            anyhow::bail!("Timed out waiting for source dimensions")
        };
        let visible = |state, video| viewport(state, video, (800, 600));
        let result = (|| {
            let wide = wait(640)?;
            // Reconnect while editing. Show the entire letterboxed frame.
            anyhow::ensure!(visible(state, wide)? == (0., 150., 800., 450.));
            state.editing = false;
            anyhow::ensure!(visible(state, wide)? == (300., 262.5, 500., 337.5));
            let square = dimensions(&sink, true).context("No dimensions")?;
            anyhow::ensure!(visible(state, square)? == (300., 225., 500., 375.));
            size.set_property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", 128)
                    .field("height", 96)
                    .field("pixel-aspect-ratio", gst::Fraction::new(1, 2))
                    .build(),
            );
            let tall = wait(128)?;
            anyhow::ensure!(visible(state, tall)? == (350., 225., 450., 375.));
            state.editing = true;
            anyhow::ensure!(visible(state, tall)? == (200., 0., 600., 600.));
            Ok::<_, anyhow::Error>(())
        })();
        pipeline.set_state(gst::State::Null)?;
        result
    }
}
