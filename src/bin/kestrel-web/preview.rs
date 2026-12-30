//! On-demand JPEG previews. Authenticate and authorize each poll before calling
//! jpeg(). A camera has at most one decoder. Each requested size keeps only
//! its latest JPEG, shared across viewers until the next requested frame.
#[path = "preview/live.rs"]
pub(crate) mod live;
use anyhow::{ensure, Context, Result};
use axum::{body::Bytes, http::HeaderValue};
use gst::prelude::*;
use kestrel_wall::{
    activity,
    model::{Archive, Config, PlaybackFile},
    stream,
};
use std::{
    fs::File,
    os::fd::AsRawFd,
    sync::{Arc, Mutex, Weak},
    thread,
    time::{Duration, Instant},
};
use tokio::sync::watch;

const IDLE: Duration = Duration::from_secs(10);
const STALE: Duration = Duration::from_secs(2);
const STALLED: Duration = Duration::from_secs(12);
// A healthy camera can send delta frames for an entire long GOP before
// the decoder is allowed to start. Bound that wait independently.
const FIRST_KEYFRAME: Duration = Duration::from_secs(60);
const RETRY: Duration = Duration::from_secs(10);
// A camera may temporarily reject its configured credentials. Back off
// across all viewers and only reconnect if another preview is requested.
const REFUSAL_RETRY: Duration = Duration::from_secs(300);
const MAX_JPEG: usize = 2 * 1024 * 1024;
const RECENT: Duration = Duration::from_millis(180);
const WAIT: Duration = Duration::from_millis(450);
const MAX_WAITERS: usize = 32;
const CADENCE: Duration = Duration::from_millis(250);
const EARLY: Duration = Duration::from_millis(200);

#[derive(Clone, Copy)]
pub enum Size {
    Full,
    Tile,
}

#[derive(Clone)]
pub struct Frame {
    pub jpeg: Bytes,
    pub tag: HeaderValue,
}

struct Output {
    pending: Option<Instant>,
    frame: Option<(Instant, Frame)>,
    updated: watch::Sender<()>,
}

impl Output {
    fn new() -> Self {
        Self {
            pending: None,
            frame: None,
            updated: watch::Sender::new(()),
        }
    }

    fn current(&self, age: Duration) -> Option<Frame> {
        self.frame
            .as_ref()
            .filter(|(at, _)| at.elapsed() < age)
            .map(|(_, frame)| frame.clone())
    }

    fn publish(&mut self, jpeg: &[u8]) -> Option<()> {
        self.publish_at(jpeg, Instant::now())
    }

    fn publish_at(&mut self, jpeg: &[u8], captured: Instant) -> Option<()> {
        // Identical pictures still prove the camera is producing fresh
        // frames. Keep their validator and storage for conditional polls.
        if let Some((at, _)) = self.frame.as_mut().filter(|(_, f)| f.jpeg == jpeg) {
            *at = captured;
        } else {
            let mut id = [0; 16];
            getrandom::fill(&mut id).ok()?;
            let frame = Frame {
                jpeg: Bytes::copy_from_slice(jpeg),
                tag: format!("\"{:032x}\"", u128::from_be_bytes(id))
                    .parse()
                    .ok()?,
            };
            self.frame = Some((captured, frame));
        }
        self.pending = None;
        self.updated.send_replace(());
        Some(())
    }
}

enum State {
    Idle,
    Running,
    Retry(Instant),
    Refused(Instant),
}

// A worker chooses a retry policy, never an absolute restart time. Pipeline
// shutdown can block after that choice while the camera is still in use.
enum Exit {
    Uncertain,
    Idle,
    Retry,
    Refused,
}

impl Exit {
    fn after_close(self, closed: Instant) -> State {
        match self {
            Self::Uncertain => State::Retry(closed + REFUSAL_RETRY),
            Self::Idle => State::Idle,
            Self::Retry => State::Retry(closed + RETRY),
            Self::Refused => State::Refused(closed + REFUSAL_RETRY),
        }
    }
}

struct Slot {
    #[cfg(test)]
    before_start: Option<std::sync::mpsc::Sender<()>>,
    state: State,
    requested: Instant,
    next_frame: Instant,
    outputs: [Output; 2],
}

impl Slot {
    fn new() -> Self {
        Self {
            #[cfg(test)]
            before_start: None,
            state: State::Idle,
            requested: Instant::now(),
            next_frame: Instant::now(),
            outputs: [Output::new(), Output::new()],
        }
    }

    // Average four downloads per second under sustained demand. Borrow
    // part of the next interval to get a newly focused camera on screen
    // promptly. Quiet periods must not accumulate a burst of work.
    fn admit(&mut self, now: Instant) -> bool {
        if self.next_frame > now + EARLY || self.outputs.iter().all(|v| v.pending.is_none()) {
            return false;
        }
        self.next_frame = self.next_frame.max(now) + CADENCE;
        true
    }
}

// Recorder status is scoped to the resolved profile, ordered cameras and
// login. Live workers share one bounded IPC read without touching a slot
// lock, a Tokio worker, or the cache used by browser activity requests.
struct Recorder {
    address: Option<activity::Address>,
    latest: Mutex<Option<super::CachedStatus>>,
}

impl Recorder {
    fn allows(&self, camera: usize, opening: bool) -> bool {
        self.allows_since(camera, opening.then(Instant::now))
    }

    fn allows_since(&self, camera: usize, requested: Option<Instant>) -> bool {
        let Ok(mut latest) = self.latest.lock() else {
            return false;
        };
        // New connections, including decoder fallback, require a report
        // started after their request. A reader may have paused between
        // receiving a report and publishing it to the shared cache.
        if latest.as_ref().is_none_or(|entry| {
            entry.read_at.elapsed() >= Duration::from_millis(500)
                || requested.is_some_and(|at| entry.started <= at)
        }) {
            *latest = Some(super::CachedStatus::read(self.address.as_ref()));
        }
        latest
            .as_ref()
            .and_then(|entry| entry.snapshot.as_ref())
            .and_then(|report| report.cameras.get(camera))
            .is_some_and(|status| {
                matches!(
                    status.state,
                    activity::State::Watching | activity::State::Recording
                )
            })
    }
}

pub struct Previews {
    config: Arc<Config>,
    // None means live. Some always means offline, even if a file is missing.
    samples: Option<Vec<Option<Arc<File>>>>,
    slots: Vec<Arc<Mutex<Slot>>>,
    recorder: Option<Arc<Recorder>>,
}

// An open descriptor follows in-place edits. Only retain private, sealed
// snapshots made while the selected recording's verified version is current.
pub(super) fn samples(archive: &Archive, cfg: &Config) -> Vec<Option<File>> {
    let mut remaining = 256 * 1024 * 1024;
    cfg.camera
        .iter()
        .map(|cam| {
            let source = archive.sample_versioned(cam).ok()?;
            sample(&source, &mut remaining).ok()
        })
        .collect()
}

fn sample(source: &PlaybackFile, remaining: &mut u64) -> Result<File> {
    let (input, version) = source.checked_parts()?;
    let snapshot = super::compat::snapshot_up_to(input, *remaining, || true)?;
    source.checked_parts()?;
    ensure!(
        snapshot.metadata()?.len() == version.len(),
        "Sample changed"
    );
    *remaining -= version.len();
    Ok(snapshot)
}

impl Previews {
    pub fn new(
        config: Arc<Config>,
        samples: Option<Vec<Option<File>>>,
        activity: Option<activity::Address>,
    ) -> Self {
        let recorder = (samples.is_none() && config.store.is_some()).then(|| {
            Arc::new(Recorder {
                address: activity,
                latest: Mutex::default(),
            })
        });
        let slots = config
            .camera
            .iter()
            .map(|_| Arc::new(Mutex::new(Slot::new())))
            .collect();
        // The companion shares one immutable startup sample per camera.
        let samples = samples.map(|files| files.into_iter().map(|f| f.map(Arc::new)).collect());
        Self {
            config,
            samples,
            slots,
            recorder,
        }
    }

    pub async fn jpeg(
        &self,
        camera: usize,
        size: Size,
        seen: Option<&HeaderValue>,
    ) -> Result<Option<Frame>> {
        let slot = self.slots.get(camera).context("Unknown camera")?;
        let shared = Arc::downgrade(slot);
        let unavailable = |_| anyhow::anyhow!("Preview unavailable");
        let mut updates = {
            let mut slot = slot.lock().map_err(unavailable)?;
            slot.requested = Instant::now();
            match slot.state {
                State::Running => (),
                State::Refused(at) if slot.requested < at => {
                    anyhow::bail!("Camera rejected preview credentials")
                }
                State::Retry(at) if slot.requested < at => return Ok(None),
                _ => {
                    self.start(camera, shared)?;
                    slot.state = State::Running;
                    // Free this HTTP connection while the decoder waits
                    // for its first keyframe. A browser may have only six
                    // connections to start a wall of many more cameras.
                    slot.outputs[size as usize].pending = Some(slot.requested);
                    return Ok(None);
                }
            }
            let output = &mut slot.outputs[size as usize];
            if let Some(frame) = output.current(RECENT).filter(|f| Some(&f.tag) != seen) {
                return Ok(Some(frame));
            }
            // Subscribe under the same lock as the demand flag. Concurrent
            // viewers can all await one picture without blocking the decoder.
            if output.updated.receiver_count() >= MAX_WAITERS {
                return Ok(output.current(STALE));
            }
            output.pending.get_or_insert_with(Instant::now);
            output.updated.subscribe()
        };
        let _ = tokio::time::timeout(WAIT, updates.changed()).await;
        let slot = slot.lock().map_err(unavailable)?;
        Ok(slot.outputs[size as usize].current(STALE))
    }

    fn start(&self, camera: usize, shared: Weak<Mutex<Slot>>) -> Result<()> {
        let sample = self
            .samples
            .as_ref()
            .map(|files| {
                files
                    .get(camera)
                    .cloned()
                    .flatten()
                    .context("Preview sample unavailable")
            })
            .transpose()?;
        let cfg = self.config.clone();
        let recorder = self.recorder.clone();
        // Hold the slot lock through spawn so concurrent requests cannot start
        // another worker. All media operations, including shutdown, run off it.
        thread::Builder::new()
            .name(format!("preview-{camera}"))
            .spawn(move || {
                let exit = if let Some(recorder) = recorder {
                    live::supervise(&cfg, camera, &shared, &recorder)
                } else {
                    try_decoders(hardware(&cfg, camera), &shared, |hw| {
                        run(&cfg, camera, sample.as_deref(), &shared, hw, None)
                    })
                }
                .unwrap_or(Exit::Retry);
                if let Some(slot) = shared.upgrade() {
                    if let Ok(mut slot) = slot.lock() {
                        for output in &mut slot.outputs {
                            output.frame = None;
                            output.pending = None;
                            output.updated.send_replace(());
                        }
                        slot.state = exit.after_close(Instant::now());
                    }
                }
            })?;
        Ok(())
    }
}

fn hardware(cfg: &Config, camera: usize) -> bool {
    let codec = &cfg.camera[camera].codec;
    gst::ElementFactory::find(&format!("nv{codec}dec")).is_some()
        && gst::ElementFactory::find("cudadownload").is_some()
}

fn wanted(shared: &Weak<Mutex<Slot>>) -> bool {
    shared.upgrade().is_some_and(|slot| {
        slot.lock()
            .is_ok_and(|slot| slot.requested.elapsed() < IDLE)
    })
}

// Fall back once, after the failed pipeline has shut down. A refused login,
// disconnected camera or idle viewer must not trigger a second connection.
fn try_decoders(
    hardware: bool,
    shared: &Weak<Mutex<Slot>>,
    mut run: impl FnMut(bool) -> Result<Exit>,
) -> Result<Exit> {
    if hardware {
        if let Ok(state) = run(true) {
            return Ok(state);
        }
    }
    if !wanted(shared) {
        return Ok(Exit::Idle);
    }
    run(false)
}

#[derive(Default)]
struct InputProgress {
    last_input: Option<Instant>,
    first_keyframe: Option<Instant>,
}

impl InputProgress {
    fn watch(parser: &gst::Element) -> Result<Arc<Mutex<Self>>> {
        let progress = Arc::new(Mutex::new(Self::default()));
        let input = progress.clone();
        // Observe compressed input even if the parser or keyframe gate
        // discards it before the decoder can see a complete picture.
        parser
            .static_pad("sink")
            .context("Missing parser input")?
            .add_probe(
                gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
                move |_, _| {
                    if let Ok(mut clock) = input.lock() {
                        clock.last_input = Some(Instant::now());
                    }
                    gst::PadProbeReturn::Ok
                },
            )
            .context("Cannot track preview input")?;
        stream::wait_for_keyframe(parser)?;
        let ready = progress.clone();
        // Probes run in registration order. The gate drops every buffer
        // before the first clean access unit.
        parser
            .static_pad("src")
            .context("Missing parser output")?
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                if let Ok(mut clock) = ready.lock() {
                    clock.first_keyframe = Some(Instant::now());
                }
                gst::PadProbeReturn::Remove
            })
            .context("Cannot track preview startup")?;
        Ok(progress)
    }

    fn stalled(&self, start: Instant, now: Instant) -> bool {
        now.saturating_duration_since(self.last_input.unwrap_or(start)) >= STALLED
            || (self.first_keyframe.is_none()
                && now.saturating_duration_since(start) >= FIRST_KEYFRAME)
    }
}

fn output_stalled(outputs: &[Output; 2], ready: Option<Instant>, now: Instant) -> bool {
    ready.is_some_and(|ready| {
        outputs
            .iter()
            .filter_map(|out| out.pending)
            .any(|since| now.saturating_duration_since(since.max(ready)) >= STALLED)
    })
}

struct Pipeline(gst::Pipeline);
impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

// A shared decoder stays warm for quick navigation. Admit pictures before
// downloading GPU memory and again before scaling each requested size.
fn on_demand(
    pipe: &gst::Pipeline,
    shared: &Weak<Mutex<Slot>>,
    element: &str,
    pad: &str,
    size: Option<Size>,
) -> Result<()> {
    let target = shared.clone();
    pipe.by_name(element)
        .and_then(|e| e.static_pad(pad))
        .context("Missing preview stage")?
        .add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            move |_, _| {
                let wanted = target.upgrade().is_some_and(|slot| {
                    slot.lock().is_ok_and(|mut slot| match size {
                        Some(size) => slot.outputs[size as usize].pending.is_some(),
                        None => slot.admit(Instant::now()),
                    })
                });
                if wanted {
                    gst::PadProbeReturn::Ok
                } else {
                    stream::DISCARD_PROBE_DATA
                }
            },
        )
        .context("Cannot monitor preview demand")?;
    Ok(())
}

fn jpeg_encoder(side: u32) -> String {
    // JPEG viewers expect full-range BT.601 YCbCr (1:4:16:4). Changing
    // only the range on I420 can relabel limited-range pixels unchanged.
    // Scale first so the RGB conversion only touches the requested preview.
    format!(
        "videoscale name=scale{side} add-borders=false ! \
         video/x-raw,width=[1,{side}],height=[1,{side}],pixel-aspect-ratio=1/1 ! \
         videoconvert ! video/x-raw,format=BGRx ! \
         videoconvert ! video/x-raw,format=I420,colorimetry=1:4:16:4 ! jpegenc quality=76"
    )
}

fn run(
    cfg: &Config,
    camera: usize,
    sample: Option<&File>,
    shared: &Weak<Mutex<Slot>>,
    hardware: bool,
    admit: Option<&dyn Fn(bool) -> bool>,
) -> Result<Exit> {
    let cam = &cfg.camera[camera];
    let codec = match cam.codec.as_str() {
        "h264" => "h264",
        "h265" => "h265",
        _ => anyhow::bail!("Unsupported preview codec"),
    };
    let input = if sample.is_some() {
        "filesrc name=source ! qtdemux name=m m.video_0 ! queue max-size-buffers=4".to_owned()
    } else {
        stream::input(cam, false)
    };
    let (decode, download) = if hardware {
        // Avoid downloading high resolution frames the web viewer never sees.
        (
            format!(
                "nv{codec}dec{} ! video/x-raw(memory:CUDAMemory)",
                stream::low_delay(codec)
            ),
            "video/x-raw(memory:CUDAMemory) ! cudadownload ! video/x-raw ! ",
        )
    } else {
        (stream::software_live(codec), "")
    };
    // JPEG clients assume square pixels. Override incorrect camera metadata
    // before fitting both dimensions into the bounding box.
    let aspect = if cam.force_square_pixels {
        r#"capssetter caps="video/x-raw,pixel-aspect-ratio=1/1" ! "#
    } else {
        ""
    };
    // Both branches consume in memory without waiting for a clock or an
    // HTTP reader. Pace archived input upstream, even when both are idle.
    let mut desc = format!(
        "{input} ! {codec}parse name=parsed ! {decode} ! \
         identity name=pace sync={} signal-handoffs=false ! {download}{aspect}tee name=views",
        sample.is_some()
    );
    let sizes = [(Size::Full, 960), (Size::Tile, 512)];
    for (_, side) in sizes {
        let encoder = jpeg_encoder(side);
        desc.push_str(&format!(
            " views. ! {encoder} ! fakesink name=preview{side} sync=false async=false \
             signal-handoffs=true enable-last-sample=false"
        ));
    }
    let pipe = Pipeline(
        gst::parse::launch(&desc)?
            .downcast::<gst::Pipeline>()
            .ok()
            .context("Missing preview pipeline")?,
    );
    let source = pipe.0.by_name("source").context("Missing preview input")?;
    let progress = if let Some(file) = sample {
        source.set_property("location", format!("/proc/self/fd/{}", file.as_raw_fd()));
        None
    } else {
        stream::configure(&source, cfg, cam);
        Some(InputProgress::watch(
            &pipe.0.by_name("parsed").context("Missing parser")?,
        )?)
    };
    on_demand(&pipe.0, shared, "pace", "src", None)?;
    for (size, side) in sizes {
        on_demand(&pipe.0, shared, &format!("scale{side}"), "sink", Some(size))?;
        let sink = pipe
            .0
            .by_name(&format!("preview{side}"))
            .context("Missing preview sink")?;
        let target = shared.clone();
        sink.connect("handoff", false, move |values| {
            let slot = target.upgrade()?;
            let buffer = values.get(1)?.get::<gst::Buffer>().ok()?;
            if (1..=MAX_JPEG).contains(&buffer.size()) {
                let jpeg = buffer.map_readable().ok()?;
                slot.lock().ok()?.outputs[size as usize].publish(&jpeg)?;
            }
            None
        });
    }
    let bus = pipe.0.bus().context("Missing preview bus")?;
    // Setting Playing is what first opens RTSP. Returning Ok also prevents
    // GPU fallback from opening another session when capture needs its slot.
    let mut refusal = Exit::Idle;
    let mut start = Instant::now();
    #[cfg(test)]
    if let Some(slot) = shared.upgrade() {
        if let Some(arrived) = slot.lock().unwrap().before_start.take() {
            let _ = arrived.send(());
        }
    }
    let Some(playing) = stream::play_if(&pipe.0, || {
        if !wanted(shared) {
            return false;
        }
        if admit.is_some_and(|ready| !ready(true)) {
            refusal = Exit::Retry;
            return false;
        }
        start = Instant::now();
        wanted(shared)
    }) else {
        return Ok(refusal);
    };
    let mut looped = start;
    loop {
        // A synchronous state change can fail after posting an authorization
        // error. Check the bus before treating it as a retryable failure.
        if let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(150)) {
            match msg.view() {
                gst::MessageView::Error(e)
                    if e.error().matches(gst::ResourceError::NotAuthorized) =>
                {
                    return Ok(Exit::Refused)
                }
                gst::MessageView::Error(e)
                    if msg.src() == Some(source.upcast_ref())
                        && e.error().is::<gst::ResourceError>() =>
                {
                    return Ok(Exit::Retry);
                }
                gst::MessageView::Error(_) => anyhow::bail!("Preview failed"),
                gst::MessageView::Eos(_) if sample.is_some() => {
                    thread::sleep(Duration::from_millis(250).saturating_sub(looped.elapsed()));
                    looped = Instant::now();
                    pipe.0.seek_simple(
                        gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT,
                        gst::ClockTime::ZERO,
                    )?;
                }
                gst::MessageView::Eos(_) => return Ok(Exit::Retry),
                _ => (),
            }
        } else {
            ensure!(playing.is_ok(), "Preview could not start");
        }
        // Yield even with continuous browser demand or no first keyframe.
        if admit.is_some_and(|ready| !ready(false)) {
            return Ok(Exit::Retry);
        }
        let Some(slot) = shared.upgrade() else {
            return Ok(Exit::Idle);
        };
        let slot = slot
            .lock()
            .map_err(|_| anyhow::anyhow!("Preview unavailable"))?;
        if slot.requested.elapsed() >= IDLE {
            return Ok(Exit::Idle);
        }
        let now = Instant::now();
        let ready = if let Some(progress) = &progress {
            let input = progress
                .lock()
                .map_err(|_| anyhow::anyhow!("Preview unavailable"))?;
            if input.stalled(start, now) {
                // Switching decoders cannot help a missing input or keyframe.
                return Ok(Exit::Retry);
            }
            input.first_keyframe
        } else {
            Some(start)
        };
        ensure!(
            !output_stalled(&slot.outputs, ready, now),
            "Preview stalled"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path};

    #[test]
    fn startup_samples_preserve_verified_contents_and_share_a_hard_budget() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        let index = root.path().join("index.db");
        rusqlite::Connection::open(&index)?.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES ('gate','clip.mp4',0,10);",
        )?;
        cfg.archive_db = Some(index);
        cfg.recordings = Some(root.path().to_owned());
        let path = root.path().join("clip.mp4");
        fs::write(&path, b"selected")?;
        let archive = Archive::imported_reader(&cfg)?;
        let source = archive.sample_versioned(&cfg.camera[0])?;
        let mut budget = 15;
        let first = sample(&source, &mut budget)?;
        assert_eq!(budget, 7);
        assert!(sample(&source, &mut budget).is_err());
        assert_eq!(budget, 7);
        assert!(first.set_len(0).is_err());
        fs::write(&path, b"replacement")?;
        let mut fresh = 100;
        assert!(sample(&source, &mut fresh).is_err());
        assert_eq!(fresh, 100);
        assert_eq!(std::io::read_to_string(first)?, "selected");
        Ok(())
    }

    fn report(first: activity::State) -> activity::Snapshot {
        let status = |state| activity::CameraStatus {
            state,
            last_motion: None,
            invalid_zones: false,
        };
        // Use only fields from the recorder's web status channel.
        serde_json::from_value(serde_json::json!({
            "pending": 0,
            "cameras": [status(first), status(activity::State::Recording)],
        }))
        .unwrap()
    }

    #[test]
    fn a_late_status_publication_cannot_authorize_a_new_connection() {
        let end = Instant::now();
        let started = end - Duration::from_secs(2);
        let recorder = Recorder {
            address: None,
            latest: Mutex::new(Some(super::super::CachedStatus {
                started,
                read_at: end,
                snapshot: Some(report(activity::State::Watching)),
            })),
        };
        // Completion governs ordinary expiry. An opener waiting before
        // the read began can share it, but a later opener needs a new read.
        assert!(recorder.allows(0, false));
        assert!(recorder.allows_since(0, Some(started - Duration::from_millis(1))));
        assert!(!recorder.allows_since(0, Some(started + Duration::from_millis(1))));
        assert!(!recorder.allows(0, false));
    }

    #[test]
    fn recorder_priority_is_per_camera_and_rechecked_before_fallback() -> Result<()> {
        use activity::State::*;
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        assert!(Previews::new(Arc::new(cfg.clone()), None, None)
            .recorder
            .is_none());
        cfg.store = Some(dir.path().join("store"));
        let cfg = Arc::new(cfg);
        assert!(Previews::new(cfg.clone(), Some(vec![]), None)
            .recorder
            .is_none());
        let previews = Previews::new(cfg, None, None);
        let recorder = previews.recorder.as_ref().unwrap();
        let set = |state| {
            *recorder.latest.lock().unwrap() = Some(super::super::CachedStatus {
                started: Instant::now(),
                read_at: Instant::now(),
                snapshot: Some(report(state)),
            });
        };
        for state in [Connecting, Stalled, Denied, Retry] {
            set(state);
            assert!(!recorder.allows(0, false));
            assert!(recorder.allows(1, false));
            assert!(!recorder.allows(2, false));
        }
        set(Watching);
        assert!(recorder.allows(0, false));
        // A recent report is enough for the existing stream only. Even
        // immediate fallback needs a fresh confirmation from the recorder.
        let result = try_decoders(true, &Arc::downgrade(&previews.slots[0]), |hardware| {
            ensure!(!hardware, "hardware unavailable");
            assert!(!recorder.allows(0, true));
            Ok(Exit::Retry)
        })?;
        assert!(matches!(result, Exit::Retry));
        assert!(!recorder.allows(1, false));
        Ok(())
    }

    #[test]
    fn retry_delays_start_only_after_the_pipeline_closed() {
        let closed = Instant::now() + Duration::from_secs(2);
        assert!(
            matches!(Exit::Retry.after_close(closed), State::Retry(at) if at == closed + RETRY)
        );
        assert!(
            matches!(Exit::Refused.after_close(closed), State::Refused(at) if at == closed + REFUSAL_RETRY)
        );
        assert!(matches!(Exit::Idle.after_close(closed), State::Idle));
    }

    #[test]
    fn startup_wait_cannot_reuse_a_stale_recorder_grant() -> Result<()> {
        use std::{net::TcpListener, sync::mpsc};
        gst::init()?;
        let socket = TcpListener::bind(("127.0.0.1", 0))?;
        socket.set_nonblocking(true)?;
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.camera[0].url = format!("rtsp://{}/fixture", socket.local_addr()?);
        cfg.store = Some(dir.path().join("store"));
        let address = activity::Address::from_resolved(&dir.path().join("profile"), &cfg)?;
        let server = address.listen()?;
        let previews = Previews::new(Arc::new(cfg), None, Some(address));

        // Hold the same startup lock as an earlier camera's transition.
        let blocker = gst::parse::launch("fakesrc num-buffers=1 ! fakesink")?
            .downcast::<gst::Pipeline>()
            .unwrap();
        let (started, ready) = mpsc::sync_channel(1);
        let (release, resume) = mpsc::sync_channel(1);
        let gate = Mutex::new(Some(resume));
        blocker.bus().unwrap().set_sync_handler(move |_, _| {
            if let Some(wait) = gate.lock().unwrap().take() {
                let _ = started.send(());
                let _ = wait.recv_timeout(Duration::from_secs(10));
            }
            gst::BusSyncReply::Pass
        });
        let holder = thread::spawn(move || {
            let blocker = Pipeline(blocker);
            stream::play(&blocker.0)
        });
        ready.recv_timeout(Duration::from_secs(5))?;
        let (at_start, arrived) = mpsc::channel();
        previews.slots[0].lock().unwrap().before_start = Some(at_start);
        let shared = Arc::downgrade(&previews.slots[0]);
        let cfg = previews.config.clone();
        let recorder = previews.recorder.clone().unwrap();
        let worker = thread::spawn(move || {
            run(
                &cfg,
                0,
                None,
                &shared,
                false,
                Some(&|opening| recorder.allows(0, opening)),
            )
        });
        // Keep the recorder healthy through pipeline construction. Only
        // switch to Retry once this worker reaches the held startup gate.
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            server.publish(&report(activity::State::Watching))?;
            match arrived.recv_timeout(Duration::from_millis(5)) {
                Ok(()) => break,
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < until => {}
                Err(error) => return Err(error.into()),
            }
        }
        server.publish(&report(activity::State::Retry))?;
        release.send(())?;
        holder.join().unwrap()?;
        let until = Instant::now() + Duration::from_secs(3);
        while !worker.is_finished() {
            ensure!(Instant::now() < until, "Preview ignored recorder retry");
            server.publish(&report(activity::State::Retry))?;
            thread::sleep(Duration::from_millis(5));
        }
        assert!(matches!(worker.join().unwrap()?, Exit::Retry));
        assert_eq!(
            socket.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        Ok(())
    }

    #[test]
    fn preview_releases_its_rtsp_connection_on_recorder_retry() -> Result<()> {
        use std::{io::Read, net::TcpListener};
        gst::init()?;
        let socket = TcpListener::bind(("127.0.0.1", 0))?;
        socket.set_nonblocking(true)?;
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.camera[0].url = format!("rtsp://{}/fixture", socket.local_addr()?);
        cfg.store = Some(dir.path().join("store"));
        let address = activity::Address::from_resolved(&dir.path().join("profile"), &cfg)?;
        let previews = Previews::new(Arc::new(cfg), None, Some(address.clone()));
        let shared = Arc::downgrade(&previews.slots[0]);
        let recorder = previews.recorder.clone().unwrap();
        // Even the first poll must not open a camera before the recorder.
        assert!(matches!(
            run(
                &previews.config,
                0,
                None,
                &shared,
                false,
                Some(&|opening| recorder.allows(0, opening))
            )?,
            Exit::Retry
        ));
        assert_eq!(
            socket.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        let server = address.listen()?;
        let cfg = previews.config.clone();
        let worker = thread::spawn(move || {
            run(
                &cfg,
                0,
                None,
                &shared,
                false,
                Some(&|opening| recorder.allows(0, opening)),
            )
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut client = None;
        while !worker.is_finished() {
            ensure!(
                Instant::now() < deadline,
                "Preview held the camera during recorder retry"
            );
            previews.slots[0].lock().unwrap().requested = Instant::now();
            if client.is_none() {
                client = socket.accept().ok().map(|(client, _)| client);
            }
            // Stop reporting a healthy camera during RTSP negotiation,
            // before the browser has seen a single keyframe.
            server.publish(&report(if client.is_some() {
                activity::State::Retry
            } else {
                activity::State::Watching
            }))?;
            thread::sleep(Duration::from_millis(10));
        }
        assert!(matches!(worker.join().unwrap()?, Exit::Retry));
        let mut client = client.context("No healthy preview connection")?;
        client.set_nonblocking(false)?;
        client.set_read_timeout(Some(Duration::from_secs(1)))?;
        let mut request = vec![];
        client.read_to_end(&mut request)?;
        assert!(request.starts_with(b"OPTIONS "));
        Ok(())
    }

    #[test]
    fn only_hardware_failures_retry_once_in_software() -> Result<()> {
        let cfg = Arc::new(Config::load(Path::new("cameras.example.toml"))?);
        let previews = Previews::new(cfg, Some(vec![]), None);
        let shared = Arc::downgrade(&previews.slots[0]);
        let mut attempts = Vec::new();
        let result = try_decoders(true, &shared, |hw| {
            attempts.push(hw);
            ensure!(!hw, "Unsupported decoder");
            Ok(Exit::Idle)
        })?;
        assert!(matches!(result, Exit::Idle));
        assert_eq!(attempts, [true, false]);
        for state in [Exit::Refused, Exit::Idle, Exit::Retry] {
            let mut value = Some(state);
            try_decoders(true, &shared, |hw| {
                assert!(hw);
                Ok(value.take().unwrap())
            })?;
        }
        let mut attempts = 0;
        assert!(try_decoders(false, &shared, |hw| {
            assert!(!hw);
            attempts += 1;
            anyhow::bail!("Software decoding failed")
        })
        .is_err());
        assert_eq!(attempts, 1);
        Ok(())
    }

    #[test]
    fn a_late_hardware_failure_cannot_reconnect_without_preview_demand() -> Result<()> {
        for gone in [false, true] {
            let cfg = Arc::new(Config::load(Path::new("cameras.example.toml"))?);
            let mut previews = Some(Previews::new(cfg, Some(vec![]), None));
            let shared = Arc::downgrade(&previews.as_ref().unwrap().slots[0]);
            let result = try_decoders(true, &shared, |hardware| {
                assert!(hardware, "software fallback after the last poll");
                if gone {
                    previews.take();
                } else {
                    shared.upgrade().unwrap().lock().unwrap().requested = Instant::now() - IDLE;
                }
                anyhow::bail!("late hardware error")
            })?;
            assert!(matches!(result, Exit::Idle));
        }
        Ok(())
    }

    #[test]
    fn startup_progress_distinguishes_long_groups_from_lost_input_and_stuck_output() {
        let start = Instant::now();
        let poll = start + Duration::from_secs(15);
        let mut outputs = [Output::new(), Output::new()];
        outputs[0].pending = Some(start);
        let mut input = InputProgress::default();
        assert!(input.stalled(start, start + STALLED));
        input.last_input = Some(poll);
        assert!(!input.stalled(start, poll));
        assert!(!output_stalled(&outputs, input.first_keyframe, poll));
        assert!(input.stalled(start, poll + STALLED));
        input.last_input = Some(start + FIRST_KEYFRAME);
        assert!(input.stalled(start, start + FIRST_KEYFRAME));
        input.first_keyframe = Some(poll);
        assert!(!input.stalled(start, start + FIRST_KEYFRAME));
        assert!(!output_stalled(&outputs, input.first_keyframe, poll));
        assert!(output_stalled(
            &outputs,
            input.first_keyframe,
            poll + STALLED
        ));
        outputs[0].pending = None;
        assert!(!output_stalled(
            &outputs,
            input.first_keyframe,
            poll + STALLED
        ));
    }

    #[test]
    fn compressed_input_advances_before_the_first_independent_frame() -> Result<()> {
        gst::init()?;
        let pipe=Pipeline(gst::parse::launch(
            "appsrc name=input format=time ! identity name=parsed ! fakesink sync=false async=false"
        )?.downcast::<gst::Pipeline>().unwrap());
        let progress = InputProgress::watch(&pipe.0.by_name("parsed").unwrap())?;
        let source = pipe.0.by_name("input").unwrap();
        pipe.0.set_state(gst::State::Playing)?;
        let push = |delta: bool| -> Result<()> {
            let mut frame = gst::Buffer::from_mut_slice(vec![1u8]);
            let data = frame.get_mut().unwrap();
            data.set_pts(gst::ClockTime::from_seconds(if delta { 1 } else { 2 }));
            if delta {
                data.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
            source
                .emit_by_name::<gst::FlowReturn>("push-buffer", &[&frame])
                .into_result()?;
            Ok(())
        };
        push(true)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while progress.lock().unwrap().last_input.is_none() {
            ensure!(Instant::now() < deadline, "No preview input");
            thread::sleep(Duration::from_millis(2));
        }
        assert!(progress.lock().unwrap().first_keyframe.is_none());
        push(false)?;
        source
            .emit_by_name::<gst::FlowReturn>("end-of-stream", &[])
            .into_result()?;
        let msg = pipe
            .0
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(3),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .context("No preview EOS")?;
        assert_eq!(msg.type_(), gst::MessageType::Eos);
        let times = progress.lock().unwrap();
        assert!(times.first_keyframe.is_some() && times.first_keyframe >= times.last_input);
        Ok(())
    }

    #[tokio::test]
    async fn offline_samples_never_fall_back_to_a_camera() -> Result<()> {
        let cfg = Arc::new(Config::load(Path::new("cameras.example.toml"))?);
        for samples in [vec![], vec![None]] {
            let previews = Previews::new(cfg.clone(), Some(samples), None);
            assert!(previews.jpeg(0, Size::Tile, None).await.is_err());
            assert!(previews.jpeg(usize::MAX, Size::Full, None).await.is_err());
            assert!(matches!(
                previews.slots[0].lock().unwrap().state,
                State::Idle
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn share_current_frame_but_suppress_stale_and_refused_inputs() -> Result<()> {
        let cfg = Arc::new(Config::load(Path::new("cameras.example.toml"))?);
        let previews = Previews::new(cfg, Some(vec![]), None);
        let slot = &previews.slots[0];
        let frame = {
            let mut slot = slot.lock().unwrap();
            slot.state = State::Running;
            slot.outputs[0].publish(&[1, 2]).unwrap();
            slot.outputs[0].current(RECENT).unwrap()
        };
        let shared = previews.jpeg(0, Size::Full, None).await?.unwrap();
        assert_eq!(frame.jpeg.as_ptr(), shared.jpeg.as_ptr());
        assert_eq!(frame.tag, shared.tag);
        slot.lock().unwrap().outputs[0].frame = Some((Instant::now() - STALE, frame));
        assert!(previews.jpeg(0, Size::Full, None).await?.is_none());
        slot.lock().unwrap().state = State::Retry(Instant::now() + RETRY);
        assert!(previews.jpeg(0, Size::Full, None).await?.is_none());
        let until = Instant::now() + REFUSAL_RETRY;
        slot.lock().unwrap().state = State::Refused(until);
        for size in [Size::Full, Size::Tile] {
            assert!(previews.jpeg(0, size, None).await.is_err());
            assert!(matches!(slot.lock().unwrap().state, State::Refused(at) if at == until));
        }
        Ok(())
    }

    #[test]
    fn one_frame_budget_covers_both_sizes_and_idle_does_not_bank_work() -> Result<()> {
        let cfg = Arc::new(Config::load(Path::new("cameras.example.toml"))?);
        let previews = Previews::new(cfg, Some(vec![]), None);
        let mut slot = previews.slots[0].lock().unwrap();
        let now = Instant::now();
        assert!(!slot.admit(now));
        slot.outputs[1].pending = Some(now);
        assert!(slot.admit(now));
        slot.outputs[0].pending = Some(now);
        assert!(!slot.admit(now));
        // Permit a prompt first focused picture when leaving the wall.
        assert!(slot.admit(now + Duration::from_millis(80)));
        assert!(!slot.admit(now + CADENCE));
        let long_after = now + Duration::from_secs(20);
        let admitted = (0..10_000)
            .filter(|ms| slot.admit(long_after + Duration::from_millis(*ms)))
            .count();
        assert_eq!(admitted, 41);
        Ok(())
    }

    #[tokio::test]
    async fn simultaneous_polls_share_one_update_per_requested_size() -> Result<()> {
        let cfg = Arc::new(Config::load(Path::new("cameras.example.toml"))?);
        let previews = Previews::new(cfg, Some(vec![]), None);
        let slot = &previews.slots[0];
        slot.lock().unwrap().state = State::Running;
        let deliver = async {
            // Let each request reach its first await before simulating the
            // decoder handoffs. A small picture cannot satisfy a large poll.
            tokio::task::yield_now().await;
            let mut slot = slot.lock().unwrap();
            let [full, tile] = &mut slot.outputs;
            assert_eq!(full.updated.receiver_count(), 2);
            assert_eq!(tile.updated.receiver_count(), 1);
            tile.publish(&[3]).unwrap();
            assert!(tile.pending.is_none());
            assert!(full.pending.is_some());
            full.publish(&[1, 2]).unwrap();
        };
        let (a, b, c, ()) = tokio::join!(
            previews.jpeg(0, Size::Full, None),
            previews.jpeg(0, Size::Full, None),
            previews.jpeg(0, Size::Tile, None),
            deliver
        );
        let (a, b, c) = (a?.unwrap(), b?.unwrap(), c?.unwrap());
        assert_eq!(a.jpeg.as_ptr(), b.jpeg.as_ptr());
        assert_eq!(a.tag, b.tag);
        assert_ne!(a.tag, c.tag);
        assert_eq!(c.jpeg.as_ref(), [3]);
        let mut slot = slot.lock().unwrap();
        let full = &mut slot.outputs[0];
        full.frame.as_mut().unwrap().0 = Instant::now() - STALE;
        full.publish(&[1, 2]).unwrap();
        let same = full.current(RECENT).unwrap();
        assert_eq!(same.tag, a.tag);
        assert_eq!(same.jpeg.as_ptr(), a.jpeg.as_ptr());
        full.publish(&[2, 1]).unwrap();
        assert_ne!(full.current(RECENT).unwrap().tag, a.tag);
        Ok(())
    }

    #[test]
    fn jpeg_preserves_black_white_shadow_detail_and_red_across_video_ranges() -> Result<()> {
        gst::init()?;
        // The same four vertical bars in limited and full range, BT.601
        // and BT.709. Read the decoded JPEG planes, not the negotiated caps.
        for (color, luma, u, v) in [
            ("bt601", [16u8, 235, 33, 81], 90, 240),
            ("bt709", [16, 235, 33, 63], 102, 240),
            ("1:4:16:4", [0, 255, 20, 76], 85, 255),
            ("1:3:5:1", [0, 255, 20, 54], 99, 255),
        ] {
            let mut chart = luma.map(|y| [y; 32]).concat().repeat(32);
            for chroma in [u, v] {
                let mut row = [128; 64];
                row[48..].fill(chroma);
                chart.extend(row.repeat(16));
            }
            let encoder = jpeg_encoder(64);
            let pipe = Pipeline(
                gst::parse::launch(&format!(
                    "appsrc name=chart format=time caps=\"video/x-raw,format=I420,width=128,\
                     height=32,framerate=1/1,pixel-aspect-ratio=1/1,colorimetry={color}\" ! \
                     {encoder} ! jpegdec ! video/x-raw,format=I420 ! fakesink name=frame sync=false"
                ))?
                .downcast::<gst::Pipeline>()
                .unwrap(),
            );
            pipe.0.set_state(gst::State::Paused)?;
            let source = pipe.0.by_name("chart").unwrap();
            let frame = gst::Buffer::from_mut_slice(chart);
            source
                .emit_by_name::<gst::FlowReturn>("push-buffer", &[&frame])
                .into_result()?;
            pipe.0.state(gst::ClockTime::from_seconds(5)).0?;
            let sample = pipe
                .0
                .by_name("frame")
                .unwrap()
                .property::<Option<gst::Sample>>("last-sample")
                .context("No decoded preview")?;
            let pixels = sample.buffer().unwrap().map_readable()?;
            // 64 × 16 I420, Y then half-size U and V. Sample each bar's center.
            let red_u = 64 * 16 + 28;
            let red_v = red_u + 32 * 8;
            let values = [8, 24, 40, 56, red_u, red_v].map(|i| pixels[i]);
            for (actual, expected) in values.into_iter().zip([0, 255, 20, 76, 85, 255]) {
                assert!(actual.abs_diff(expected) <= 4, "{color}: {values:?}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn sample_previews_correct_pixel_aspect_and_pin_files() -> Result<()> {
        gst::init()?;
        let dir = tempfile::tempdir()?;
        let sample = dir.path().join("sample.mp4");
        let fixture = Pipeline(
            gst::parse::launch(
                "videotestsrc num-buffers=8 ! video/x-raw,format=I420,width=352,height=288,pixel-aspect-ratio=12/11,framerate=8/1 ! \
                 x264enc tune=zerolatency speed-preset=ultrafast ! h264parse ! mp4mux ! filesink name=output",
            )?.downcast::<gst::Pipeline>().unwrap(),
        );
        fixture
            .0
            .by_name("output")
            .unwrap()
            .set_property("location", sample.to_str().unwrap());
        fixture.0.set_state(gst::State::Playing)?;
        let msg = fixture
            .0
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(5),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .context("Sample encoding timed out")?;
        assert_eq!(msg.type_(), gst::MessageType::Eos);
        drop(fixture);

        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        for (i, cam) in cfg.camera.iter_mut().take(2).enumerate() {
            cam.codec = "h264".into();
            cam.force_square_pixels = i == 1;
        }
        let previews = Previews::new(
            Arc::new(cfg),
            Some(vec![Some(File::open(&sample)?), Some(File::open(&sample)?)]),
            None,
        );
        fs::rename(&sample, dir.path().join("original.mp4"))?;
        fs::write(&sample, b"replacement")?;
        // The first poll after an authentication backoff can start a fresh
        // decoder. Verify the actual returned frame below without sleeping.
        previews.slots[0].lock().unwrap().state = State::Refused(Instant::now());
        for (camera, width) in [384, 352].into_iter().enumerate() {
            let deadline = Instant::now() + Duration::from_secs(8);
            let jpeg = loop {
                if let Some(frame) = previews.jpeg(camera, Size::Full, None).await? {
                    break frame.jpeg;
                }
                ensure!(Instant::now() < deadline, "No sample JPEG");
                tokio::time::sleep(Duration::from_millis(30)).await;
            };
            assert!(jpeg.starts_with(&[0xff, 0xd8]) && jpeg.ends_with(&[0xff, 0xd9]));
            // jpegenc produces baseline JPEG. Check the SOF0 header's height and width.
            let sof = jpeg
                .windows(9)
                .find(|w| w.starts_with(&[0xff, 0xc0]))
                .context("Missing SOF0")?;
            assert_eq!(u16::from_be_bytes([sof[5], sof[6]]), 288);
            assert_eq!(u16::from_be_bytes([sof[7], sof[8]]), width);
        }
        Ok(())
    }
}
