//! Only the visible page submits a preview. The scan thread dispatches
//! bounded workers so one blocked decoder cannot strand subsequent rows.
use super::reader::Index;
use crate::model::{Archive, Camera, Config, DesktopFilter, Event};
use gst::prelude::*;
use gtk::{gdk_pixbuf::Pixbuf, prelude::*};
use nix::{
    fcntl::{openat, OFlag},
    sys::stat::Mode,
};
use std::{
    collections::VecDeque,
    fs::File,
    io::Read,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        mpsc::{self, SyncSender, TrySendError},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::{
    oneshot::{self, error::TryRecvError, Receiver},
    OwnedSemaphorePermit, Semaphore,
};

const WIDTH: i32 = 80;
const HEIGHT: i32 = 45;
const STRIDE: i32 = WIDTH * 3;
const CACHE: usize = 100;
const IMPORT_SIZE: i32 = 56;
const MAX_ENCODED: u64 = 4 << 20;
const MAX_PIXELS: u64 = 4 << 20;

// Sniff only static formats with known header dimensions. Asking a loader
// to scale down does not bound the source raster it may allocate first.
fn image_header(data: &[u8]) -> Option<(&'static str, u32, u32)> {
    let (kind, w, h) = if data.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") {
        (
            "png",
            u32::from_be_bytes(data.get(16..20)?.try_into().ok()?),
            u32::from_be_bytes(data.get(20..24)?.try_into().ok()?),
        )
    } else if data.starts_with(b"RIFF") && data.get(8..12)? == b"WEBP" {
        let (w, h) = webp_size(data)?;
        ("webp", w, h)
    } else {
        let mut cursor = data.strip_prefix(&[0xff, 0xd8])?;
        loop {
            cursor = cursor.strip_prefix(&[0xff])?;
            while cursor.first() == Some(&0xff) {
                cursor = &cursor[1..];
            }
            let marker = *cursor.first()?;
            let len = usize::from(u16::from_be_bytes([*cursor.get(1)?, *cursor.get(2)?]));
            if len < 2 {
                return None;
            }
            let segment = cursor.get(1..=len)?;
            match marker {
                0xc0..=0xc2 if len >= 8 => {
                    break (
                        "jpeg",
                        u32::from(u16::from_be_bytes([segment[5], segment[6]])),
                        u32::from(u16::from_be_bytes([segment[3], segment[4]])),
                    )
                }
                0xe0..=0xef | 0xfe | 0xdb | 0xc4 | 0xdd => cursor = &cursor[1 + len..],
                _ => return None,
            }
        }
    };
    ((1..=8192).contains(&w)
        && (1..=8192).contains(&h)
        && u64::from(w) * u64::from(h) <= MAX_PIXELS)
        .then_some((kind, w, h))
}

// An extended WebP declares a canvas separate from the compressed
// picture. Validate both, and reject animations and additional frames.
fn webp_size(data: &[u8]) -> Option<(u32, u32)> {
    let mut chunks = data.get(12..)?;
    let mut canvas = None;
    let mut picture = None;
    while !chunks.is_empty() {
        let tag = chunks.get(..4)?;
        let size = u32::from_le_bytes(chunks.get(4..8)?.try_into().ok()?) as usize;
        let bytes = chunks.get(8..)?.get(..size)?;
        chunks = chunks.get(8 + size + (size & 1)..)?;
        let dims = match tag {
            b"VP8X" if canvas.is_none() && picture.is_none() && size == 10 && bytes[0] & 2 == 0 => {
                let dim =
                    |i: usize| 1 + u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], 0]);
                canvas = Some((dim(4), dim(7)));
                continue;
            }
            b"VP8 " if bytes.get(3..6)? == [0x9d, 0x01, 0x2a] && size >= 10 => {
                let dim =
                    |i: usize| u32::from(u16::from_le_bytes([bytes[i], bytes[i + 1]]) & 0x3fff);
                (dim(6), dim(8))
            }
            b"VP8L" if bytes.first() == Some(&0x2f) => {
                let packed = u32::from_le_bytes(bytes.get(1..5)?.try_into().ok()?);
                (1 + (packed & 0x3fff), 1 + ((packed >> 14) & 0x3fff))
            }
            b"ALPH" | b"ICCP" | b"EXIF" | b"XMP " => continue,
            _ => return None,
        };
        if picture.replace(dims).is_some() || canvas.is_some_and(|c| c != dims) {
            return None;
        }
    }
    picture
}

pub(super) struct Scan {
    pub archive: Option<Index>,
    pub native: bool,
    pub native_unavailable: bool,
    pub imported: bool,
    pub use_native: bool,
    requests: Option<SyncSender<Request>>,
}

struct Request {
    event: Event,
    reply: oneshot::Sender<Thumbnail>,
    poster: Arc<Mutex<Option<Thumbnail>>>,
    slot: OwnedSemaphorePermit,
    deadline: Instant,
}

struct Delivery {
    reply: Receiver<Thumbnail>,
    poster: Arc<Mutex<Option<Thumbnail>>>,
    deadline: Instant,
}

impl Delivery {
    fn poll(&mut self, now: Instant) -> Result<Thumbnail, TryRecvError> {
        match self.reply.try_recv() {
            Ok(image) => Ok(image),
            Err(TryRecvError::Empty) if now < self.deadline => Err(TryRecvError::Empty),
            // The optional motion seek or decoder teardown may still be
            // blocked. Use the best pixels already copied out of the decoder.
            Err(_) => self
                .poster
                .lock()
                .ok()
                .and_then(|mut image| image.take())
                .ok_or(TryRecvError::Closed),
        }
    }
}

impl Request {
    // The previous worker can still be in a file read after Leave or Refresh.
    // Its permit remains held until teardown, even after the UI deadline.
    // A second permit lets subsequent visible rows make progress.
    fn reserve(event: &Event, gate: &Arc<Semaphore>) -> Option<(Self, Delivery)> {
        let slot = gate.clone().try_acquire_owned().ok()?;
        let (reply, result) = oneshot::channel();
        let first = Arc::new(Mutex::new(None));
        let deadline = Instant::now() + Duration::from_secs(2);
        Some((
            Self {
                event: event.clone(),
                reply,
                slot,
                poster: first.clone(),
                deadline,
            },
            Delivery {
                reply: result,
                poster: first,
                deadline,
            },
        ))
    }
}

// Only immutable pixel storage crosses threads. Imported images can have
// transparency, arbitrary aspect ratios and padding at the end of each row.
#[derive(Clone)]
struct Thumbnail {
    pixels: glib::Bytes,
    alpha: bool,
    width: i32,
    height: i32,
    stride: i32,
}

struct ImportedThumbnails {
    root: PathBuf,
    directory: File,
}

impl ImportedThumbnails {
    fn open(path: &Path) -> Option<Self> {
        let root = path.canonicalize().ok()?;
        let directory = File::options()
            .read(true)
            .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_PATH).bits())
            .open(&root)
            .ok()?;
        Some(Self {
            root: path.to_owned(),
            directory,
        })
    }

    fn load(&self, path: &Path) -> Option<Thumbnail> {
        // Neither a replacement root nor a symlink can supply an image
        // for a row from the previous archive.
        let pinned = self.directory.metadata().ok()?;
        let current = || {
            self.root
                .metadata()
                .is_ok_and(|m| (m.dev(), m.ino()) == (pinned.dev(), pinned.ino()))
        };
        if !current() {
            return None;
        }
        let relative = path.strip_prefix(&self.root).ok()?;
        // An event has exactly two normal components. Resolve each
        // against its pinned parent, without following links or opening
        // devices and pipes for reading.
        use std::path::Component::Normal;
        let mut parts = relative.components();
        let (Some(Normal(camera)), Some(Normal(name)), None) =
            (parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        let flags = OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let dir = openat(
            &self.directory,
            camera,
            flags | OFlag::O_DIRECTORY,
            Mode::empty(),
        )
        .ok()?;
        let file = File::from(openat(&dir, name, flags, Mode::empty()).ok()?);
        let info = file.metadata().ok()?;
        if !info.is_file() || !(1..=MAX_ENCODED).contains(&info.len()) {
            return None;
        }
        let name = format!("/proc/self/fd/{}", file.as_raw_fd());
        let mut data = Vec::with_capacity(info.len() as usize);
        File::open(name)
            .ok()?
            .take(MAX_ENCODED + 1)
            .read_to_end(&mut data)
            .ok()?;
        if data.len() as u64 != info.len()
            || !kestrel_wall::seal::unchanged(&info, &file.metadata().ok()?)
        {
            return None;
        }
        let (kind, w, h) = image_header(&data)?;
        let loader = gtk::gdk_pixbuf::PixbufLoader::with_type(kind).ok()?;
        let result = loader.write(&data);
        loader.close().ok()?;
        result.ok()?;
        let source = loader.pixbuf()?;
        if (source.width(), source.height()) != (w as i32, h as i32) || !current() {
            return None;
        }
        let large = w.max(h) as i32;
        let fit = |n: i32| ((n * IMPORT_SIZE + large / 2) / large).max(1);
        let buf = source.scale_simple(
            fit(source.width()),
            fit(source.height()),
            gtk::gdk_pixbuf::InterpType::Bilinear,
        )?;
        Some(Thumbnail {
            pixels: buf.read_pixel_bytes(),
            alpha: buf.has_alpha(),
            width: buf.width(),
            height: buf.height(),
            stride: buf.rowstride(),
        })
    }
}

impl Thumbnail {
    fn pixbuf(&self) -> Pixbuf {
        Pixbuf::from_bytes(
            &self.pixels,
            gtk::gdk_pixbuf::Colorspace::Rgb,
            self.alpha,
            8,
            self.width,
            self.height,
            self.stride,
        )
    }
}

impl Scan {
    pub async fn start(
        cfg: &Config,
        footage: bool,
        selected: Option<bool>,
        camera: Option<usize>,
        filter: DesktopFilter,
        gate: Arc<Semaphore>,
    ) -> Option<Self> {
        // A dismissed result can still be inside SQLite. Do not accumulate
        // extra archive threads if the operator switches pages repeatedly.
        let slot =
            glib::future_with_timeout(std::time::Duration::from_millis(750), gate.acquire_owned())
                .await
                .ok()?
                .ok()?;
        let (send, result) = tokio::sync::oneshot::channel();
        let interest = Arc::new(());
        let pending = Arc::downgrade(&interest);
        let mut cfg = cfg.clone();
        cfg.username.clear();
        cfg.password.clear();
        for cam in &mut cfg.camera {
            cam.url.clear();
        }
        let _ = std::thread::Builder::new()
            .name("archive".into())
            .spawn(move || {
                let imported = cfg.archive_db.is_some() && cfg.recordings.is_some();
                let state = if selected == Some(false) && imported {
                    // Choosing Frigate must not touch an offline recording disk.
                    Ok(cfg.store.is_some())
                } else if cfg.store.is_none() {
                    Ok(false)
                } else if footage {
                    cfg.has_recording_index()
                } else {
                    Archive::has_motion_index(&cfg)
                };
                // A failed disk check is evidence of a configured source,
                // never evidence that this store has no motion events.
                let native_unavailable = state.is_err();
                let native = state.unwrap_or(true);
                // A recorder jump explicitly asks for this machine's clips.
                // A missing native mount must not silently switch the source.
                let mut use_native =
                    selected == Some(true) || (native && (selected.is_none() || !imported));
                let mut thumbnails = None;
                let mut open = |native: bool| {
                    if !native && !footage {
                        thumbnails = cfg.thumbnails.as_deref().and_then(ImportedThumbnails::open);
                    }
                    let pending = pending.clone();
                    Archive::desktop_filtered_active(
                        &cfg,
                        native,
                        footage,
                        camera,
                        &filter,
                        move || pending.strong_count() == 0,
                    )
                };
                let mut archive = if use_native && (!native || native_unavailable) {
                    None
                } else {
                    open(use_native).ok()
                };
                // A switch to continuous recording can leave an empty motion
                // index. Prefer existing imported events on first entry only.
                if !footage
                    && !camera
                        .and_then(|i| cfg.camera.get(i))
                        .map_or_else(|| cfg.any_motion(), |cam| cfg.is_motion(&cam.id))
                    && selected.is_none()
                    && use_native
                    && imported
                    && archive.as_ref().is_some_and(|a| a.events.is_empty())
                {
                    if let Ok(previous) = open(false) {
                        if !previous.events.is_empty() {
                            archive = Some(previous);
                            use_native = false;
                        }
                    }
                }
                let identity = archive
                    .as_ref()
                    .filter(|_| use_native)
                    .map(Archive::identity);
                let previews = identity.is_some() || (!use_native && thumbnails.is_some());
                let thumbnails = thumbnails.map(Arc::new);
                let cfg = Arc::new(cfg);
                // Do not queue invisible rows behind the active poster.
                let (requests, jobs) = mpsc::sync_channel::<Request>(0);
                let response = Self {
                    archive: archive.map(Index::new),
                    native,
                    native_unavailable,
                    imported,
                    use_native,
                    requests: previews.then_some(requests),
                };
                // This worker can remain available for visible thumbnails
                // while a new scan opens another index during refresh.
                drop(slot);
                if send.send(response).is_err() || !previews {
                    return;
                }
                while let Ok(job) = jobs.recv() {
                    let cfg = cfg.clone();
                    let thumbnails = thumbnails.clone();
                    let _ = std::thread::Builder::new()
                        .name("poster".into())
                        .spawn(move || {
                            let deadline = job.deadline;
                            let active = || !job.reply.is_closed() && Instant::now() < deadline;
                            if !active() {
                                return;
                            }
                            let thumbnail = if let Some(identity) = identity {
                                let Ok(mut reader) = identity.reopen_desktop(&cfg) else {
                                    return;
                                };
                                let cam = &cfg.camera[job.event.camera];
                                // A valid file identity does not guarantee a decodable
                                // picture. Both candidates share one deadline and slot.

                                reader
                                    .desktop_read(
                                        move || Instant::now() >= deadline,
                                        |reader| {
                                            reader.try_preview(
                                                cam,
                                                &job.event,
                                                active,
                                                |(file, burst)| {
                                                    decode_to_row(
                                                        &file,
                                                        cam,
                                                        burst,
                                                        active,
                                                        deadline,
                                                        Purpose::Row(&job.poster),
                                                    )
                                                },
                                            )
                                        },
                                    )
                                    .ok()
                                    .flatten()
                            } else {
                                thumbnails
                                    .as_ref()
                                    .zip(job.event.thumbnail.as_deref())
                                    .and_then(|(root, path)| root.load(path))
                            };
                            drop(job.slot);
                            if active() {
                                if let Some(thumbnail) = thumbnail {
                                    let _ = job.reply.send(thumbnail);
                                }
                            }
                        });
                }
            });
        // Dropping this future also interrupts an unindexed SQLite sort.
        // The worker retains its permit through any blocked filesystem I/O.
        let response = glib::future_with_timeout(std::time::Duration::from_secs(10), result).await;
        drop(interest);
        response.ok()?.ok()
    }
}

enum Purpose<'a> {
    Bookmark,
    Row(&'a Mutex<Option<Thumbnail>>),
}

/// One bounded software preroll on the private lookup worker. An inconclusive
/// MP4 codec probe still gets the same configured fallback as normal playback.
pub(super) fn first_frame(file: &File, cam: &Camera, active: &dyn Fn() -> bool) -> bool {
    decode_to_row(
        file,
        cam,
        None,
        active,
        Instant::now() + Duration::from_secs(2),
        Purpose::Bookmark,
    )
    .is_some()
}

// Use the verified open descriptor throughout. Only a marked row seeks.
// A single software decoder avoids competing for the wall's NVDEC sessions.
fn decode_to_row(
    file: &File,
    cam: &Camera,
    burst: Option<[u32; 2]>,
    active: impl Fn() -> bool,
    deadline: Instant,
    purpose: Purpose<'_>,
) -> Option<Thumbnail> {
    let working = || active() && Instant::now() < deadline;
    if !working() {
        return None;
    }
    let fallback = match cam.codec.as_str() {
        codec @ ("h264" | "h265") => codec,
        _ => return None,
    };
    let codec = kestrel_wall::mp4::playback_codec(file).unwrap_or(fallback);
    if !working() {
        return None;
    }
    let decoder = match codec {
        "h264" => "h264parse name=parsed ! avdec_h264",
        "h265" => "h265parse name=parsed ! avdec_h265",
        _ => return None,
    };
    let square = if cam.force_square_pixels {
        "capssetter caps=\"video/x-raw,pixel-aspect-ratio=(fraction)1/1\" !"
    } else {
        ""
    };
    let pipeline = gst::parse::launch(&format!(
        "filesrc name=input ! qtdemux name=demux demux.video_0 ! {decoder} max-threads=1 ! {square} \
         videoscale add-borders=true ! video/x-raw,width={WIDTH},height={HEIGHT},pixel-aspect-ratio=1/1 ! \
         videoconvert ! video/x-raw,format=RGB ! fakesink name=frame"
    )).ok()?.downcast::<gst::Pipeline>().ok()?;
    // A bookmark stop can outlive the lookup. Give filesrc the descriptor
    // we can keep with its pipeline, never a copy of its pathname.
    let pin = match purpose {
        Purpose::Bookmark => file.try_clone().ok().map(Arc::new),
        Purpose::Row(_) => None,
    };
    let file = pin.as_deref().unwrap_or(file);
    pipeline
        .by_name("input")?
        .set_property("location", format!("/proc/self/fd/{}", file.as_raw_fd()));
    // Older clips may begin with frames that depend on a missing keyframe.
    kestrel_wall::stream::wait_for_keyframe(&pipeline.by_name("parsed")?).ok()?;
    let frame = pipeline.by_name("frame")?;
    let preroll = || {
        while working() {
            let (result, current, _) = pipeline.state(gst::ClockTime::from_mseconds(20));
            if result.ok()? == gst::StateChangeSuccess::Async {
                continue;
            }
            if current != gst::State::Paused {
                return None;
            }
            return frame.property::<Option<gst::Sample>>("last-sample");
        }
        None
    };
    let seek = |flags, target: gst::ClockTime| {
        if !working() {
            return None;
        }
        pipeline
            .seek_simple(gst::SeekFlags::FLUSH | flags, target)
            .ok()?;
        preroll()
    };
    let rgb = (|| {
        pipeline.set_state(gst::State::Paused).ok()?;
        let first = pixels(&preroll()?)?;
        if let Purpose::Row(poster) = purpose {
            *poster.lock().ok()? = Some(first.clone());
        }
        let motion = burst.and_then(|times| motion_sample(&pipeline, times, seek));
        if !active() {
            return None;
        }
        Some(
            motion
                .as_ref()
                .filter(|_| working())
                .and_then(pixels)
                .unwrap_or(first),
        )
    })();
    // Teardown can outlive the row. Prefer the selected motion picture
    // as soon as it is ready, retaining the first frame for a stalled seek.
    if let (Purpose::Row(poster), Some(chosen)) = (purpose, rgb.as_ref().filter(|_| working())) {
        if let Ok(mut image) = poster.lock() {
            *image = Some(chosen.clone());
        }
    }
    static BOOKMARK_STOP: Semaphore = Semaphore::const_new(1);
    stop_decoder(pipeline, pin, &BOOKMARK_STOP);
    rgb
}

// One bookmark teardown across the viewer may outlive its private reader.
// Even if the next stop also stalls, one reader remains free for a retry.
// When full or unable to start a thread, keep the original worker charged
// until Null. Row previews always finish under their own existing permit.
fn stop_decoder(pipeline: gst::Pipeline, pin: Option<Arc<File>>, slots: &'static Semaphore) {
    if let Some(file) = &pin {
        if let Ok(permit) = slots.try_acquire() {
            let worker = pipeline.clone();
            let file = file.clone();
            if std::thread::Builder::new()
                .name("bookmark-stop".into())
                .spawn(move || {
                    let _ = worker.set_state(gst::State::Null);
                    drop(worker);
                    drop(file);
                    drop(permit);
                })
                .is_ok()
            {
                return;
            }
        }
    }
    let _ = pipeline.set_state(gst::State::Null);
}

fn pixels(sample: &gst::Sample) -> Option<Thumbnail> {
    let data = sample.buffer()?.map_readable().ok()?;
    (data.len() == (HEIGHT * STRIDE) as usize).then(|| Thumbnail {
        pixels: glib::Bytes::from_owned(data.to_vec()),
        alpha: false,
        width: WIDTH,
        height: HEIGHT,
        stride: STRIDE,
    })
}

fn motion_sample(
    pipeline: &gst::Pipeline,
    [first, end]: [u32; 2],
    seek: impl Fn(gst::SeekFlags, gst::ClockTime) -> Option<gst::Sample>,
) -> Option<gst::Sample> {
    use gst::SeekFlags as Seek;
    if first == 0 {
        return None;
    }
    let target = gst::ClockTime::from_mseconds(first.into());
    let inside = |sample: &gst::Sample| {
        sample
            .segment()
            .and_then(|s| s.downcast_ref::<gst::ClockTime>())
            .and_then(|s| s.to_stream_time(sample.buffer()?.pts()?))
            .is_some_and(|t| (u64::from(first)..=u64::from(end)).contains(&t.mseconds()))
    };
    // A keyframe inside a burst saves decoding the entire preceding GOP.
    if end > first {
        if let Some(key) = seek(Seek::KEY_UNIT | Seek::SNAP_AFTER, target).filter(inside) {
            return Some(key);
        }
    }
    // The detector truncates picture times to milliseconds. A variable-rate
    // decoder can preroll an earlier picture whose nominal duration overlaps
    // that instant. Trust a trimmed seek only if it still lands in the burst.
    if let Some((pad, id)) = crate::video::trim_preroll(pipeline, target) {
        let hit = seek(Seek::ACCURATE, target);
        pad.remove_probe(id);
        if let Some(hit) = hit.filter(inside) {
            return Some(hit);
        }
    }
    seek(Seek::ACCURATE, target).filter(inside)
}

struct Slot {
    row: i32,
    key: usize,
    image: gtk::Image,
}

#[derive(Default)]
pub(super) struct Previews {
    requests: Option<SyncSender<Request>>,
    waiting: Vec<Slot>,
    pending: Option<(Slot, Delivery)>,
    cache: VecDeque<(usize, Pixbuf)>,
}

impl Previews {
    pub fn new(scan: &mut Scan) -> Self {
        Self {
            requests: scan.requests.take(),
            ..Self::default()
        }
    }

    pub fn change_page(&mut self) {
        self.waiting.clear();
        self.pending.take();
    }

    pub fn image(&mut self, row: usize, key: usize, imported: bool) -> Option<gtk::Image> {
        self.requests.as_ref()?;
        let image = crate::widgets::icon("camera", 18);
        if imported {
            image.set_size_request(IMPORT_SIZE, IMPORT_SIZE);
        } else {
            image.set_size_request(WIDTH, HEIGHT);
        }
        if let Some((_, buf)) = self.cache.iter().find(|(index, _)| *index == key) {
            image.set_from_pixbuf(Some(buf));
        } else {
            self.waiting.push(Slot {
                row: row as i32,
                key,
                image: image.clone(),
            });
        }
        Some(image)
    }

    /// Keep the fast timer active only while visible previews need work.
    pub fn tick(
        &mut self,
        list: &gtk::ListBox,
        scroll: &gtk::Adjustment,
        events: &[Event],
        gate: &Arc<Semaphore>,
    ) -> bool {
        let Some(queue) = &self.requests else {
            return false;
        };
        let top = scroll.value();
        let bottom = top + scroll.page_size();
        let visible = |slot: &Slot| {
            list.row_at_index(slot.row).is_some_and(|row| {
                let bounds = row.allocation();
                (bounds.y() as f64) < bottom && (bounds.y() + bounds.height()) as f64 > top
            })
        };
        if let Some((slot, mut delivery)) = self.pending.take() {
            match delivery.poll(Instant::now()) {
                Ok(thumbnail) => {
                    let buf = thumbnail.pixbuf();
                    slot.image.set_from_pixbuf(Some(&buf));
                    if self.cache.len() == CACHE {
                        self.cache.pop_front();
                    }
                    self.cache.push_back((slot.key, buf));
                }
                Err(TryRecvError::Empty) if visible(&slot) => {
                    self.pending = Some((slot, delivery));
                    return true;
                }
                // Dropping the receiver cancels an off-screen seek. Keep
                // the slot so scrolling back can request the poster again.
                Err(TryRecvError::Empty) => self.waiting.push(slot),
                Err(TryRecvError::Closed) => {}
            }
        }
        let Some(index) = self.waiting.iter().position(visible) else {
            return false;
        };
        let slot = &self.waiting[index];
        let Some((request, result)) = Request::reserve(&events[slot.key], gate) else {
            // The regular health tick retries. Do not fast-poll a slow disk.
            return false;
        };
        match queue.try_send(request) {
            Ok(()) => self.pending = Some((self.waiting.remove(index), result)),
            Err(TrySendError::Full(_)) => {}
            Err(TrySendError::Disconnected(_)) => {
                self.waiting.clear();
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use anyhow::{ensure, Result};
    use std::{fs, os::unix::fs::symlink, path::Path};

    fn receive(delivery: Delivery) -> Result<Thumbnail, oneshot::error::RecvError> {
        glib::MainContext::new()
            .block_on(glib::future_with_timeout(
                Duration::from_secs(5),
                delivery.reply,
            ))
            .expect("Thumbnail timeout")
    }

    fn wait_for_scan(
        cfg: &Config,
        footage: bool,
        selected: Option<bool>,
        camera: Option<usize>,
    ) -> Result<Scan> {
        let gate = Arc::new(Semaphore::new(1));
        let scan = Scan::start(
            cfg,
            footage,
            selected,
            camera,
            DesktopFilter::default(),
            gate,
        );
        glib::MainContext::new()
            .block_on(glib::future_with_timeout(Duration::from_secs(5), scan))?
            .ok_or_else(|| anyhow::anyhow!("Scan did not finish"))
    }

    #[test]
    fn dismissing_a_queued_scan_does_not_block_the_next_visit() -> Result<()> {
        let gate = Arc::new(Semaphore::new(1));
        let busy = gate.clone().try_acquire_owned()?;
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        glib::MainContext::new().block_on(async {
            let queued = Scan::start(
                &cfg,
                false,
                None,
                None,
                DesktopFilter::default(),
                gate.clone(),
            );
            assert!(glib::future_with_timeout(Duration::from_millis(10), queued)
                .await
                .is_err());
            let retry = Scan::start(
                &cfg,
                false,
                None,
                None,
                DesktopFilter::default(),
                gate.clone(),
            );
            ensure!(glib::future_with_timeout(Duration::from_secs(3), retry)
                .await?
                .is_none());
            ensure!(gate.available_permits() == 0);
            drop(busy);
            let next = Scan::start(
                &cfg,
                false,
                None,
                None,
                DesktopFilter::default(),
                gate.clone(),
            );
            let result = glib::future_with_timeout(Duration::from_secs(5), next).await?;
            ensure!(result.is_some() && gate.available_permits() == 1);
            Ok(())
        })
    }

    #[test]
    fn event_images_require_a_real_camera_directory_and_regular_file() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("thumbs");
        let camera = root.join("gate");
        fs::create_dir_all(&camera)?;
        let outside = temp.path().join("image.webp");
        let source = Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, true, 8, 112, 56).unwrap();
        source.fill(0x112233aa);
        source.savev(&outside, "png", &[])?;
        let reader = ImportedThumbnails::open(&root).unwrap();
        let path = camera.join("image.webp");
        symlink(&outside, &path)?;
        assert!(reader.load(&path).is_none());
        assert!(reader.load(&root.join("../image.webp")).is_none());
        symlink(temp.path(), root.join("other"))?;
        assert!(reader.load(&root.join("other/image.webp")).is_none());
        fs::remove_file(&path)?;
        nix::unistd::mkfifo(&path, Mode::S_IRWXU)?;
        assert!(reader.load(&path).is_none());
        fs::remove_file(&path)?;
        fs::copy(&outside, &path)?;
        let picture = reader.load(&path).unwrap().pixbuf();
        assert_eq!(
            (picture.width(), picture.height(), picture.has_alpha()),
            (56, 28, true)
        );
        Ok(())
    }

    #[test]
    fn thumbnail_roots_cannot_block_a_scan_on_a_pipe() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("previews");
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU)?;
        let (finished, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = finished.send(ImportedThumbnails::open(&path).is_none());
        });
        ensure!(result.recv_timeout(Duration::from_secs(2))?);
        Ok(())
    }

    #[test]
    fn oversized_rasters_and_disagreeing_webp_headers_are_rejected_before_decode() -> Result<()> {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend(4096u32.to_be_bytes());
        png.extend(4096u32.to_be_bytes());
        assert_eq!(image_header(&png), None);
        let source = Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, false, 8, 112, 56).unwrap();
        source.fill(0x405060ff);
        assert_eq!(
            image_header(&source.save_to_bufferv("jpeg", &[])?),
            Some(("jpeg", 112, 56))
        );
        let mut webp=b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0\x0f\0\0\x0f\0\0VP8 \x0a\0\0\0\0\0\0\x9d\x01\x2a\x10\0\x10\0".to_vec();
        assert_eq!(image_header(&webp), Some(("webp", 16, 16)));
        webp[44] = 17;
        assert_eq!(image_header(&webp), None);
        Ok(())
    }

    #[test]
    fn imported_thumbnail_checks_encoded_length_and_scan_directory() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("thumbs");
        fs::create_dir(&root)?;
        let file = root.join("gate/thumb.webp");
        fs::create_dir(root.join("gate"))?;
        let pinned = ImportedThumbnails::open(&root).unwrap();
        let source = Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, false, 8, 16, 16).unwrap();
        source.fill(0xff0000ff);
        source.savev(&file, "png", &[])?;
        assert!(pinned.load(&file).is_some());
        let normal = fs::metadata(&file)?.len();
        let descriptor = File::options().write(true).open(&file)?;
        descriptor.set_len((4 << 20) + 1)?;
        assert!(pinned.load(&file).is_none());
        descriptor.set_len(normal)?;
        fs::rename(&root, temp.path().join("old"))?;
        fs::create_dir(&root)?;
        fs::create_dir(root.join("gate"))?;
        source.fill(0xffff00ff);
        source.savev(&file, "png", &[])?;
        assert!(pinned.load(&file).is_none());
        let fresh = ImportedThumbnails::open(&root)
            .unwrap()
            .load(&file)
            .unwrap();
        assert_eq!(&fresh.pixels[..3], &[255, 255, 0]);
        Ok(())
    }

    #[test]
    fn imported_thumbnails_are_loaded_on_demand_with_alpha_and_aspect() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.recordings = Some(temp.path().to_owned());
        cfg.thumbnails = cfg.recordings.clone();
        cfg.archive_db = Some(temp.path().join("import.db"));
        rusqlite::Connection::open(temp.path().join("import.db"))?.execute_batch(
            "CREATE TABLE event(id,camera,label,start_time,end_time);
             INSERT INTO event VALUES ('abc','gate','person',10,20),('def','garage','car',30,40);",
        )?;
        fs::create_dir(temp.path().join("gate"))?;
        let path = temp.path().join("gate/abc.webp");
        fs::write(&path, [])?;
        let scan = wait_for_scan(&cfg, false, None, Some(0))?;
        let event = scan.archive.unwrap().events.remove(0);
        let queue = scan.requests.unwrap();
        let gate = Arc::new(Semaphore::new(1));
        let (in_flight, dismissed) = Request::reserve(&event, &gate).unwrap();
        drop(dismissed);
        assert!(in_flight.reply.is_closed());
        assert!(Request::reserve(&event, &gate).is_none());
        drop(in_flight);
        let request = || {
            let (job, result) = Request::reserve(&event, &gate).unwrap();
            queue.send(job).unwrap();
            receive(result)
        };
        assert!(request().is_err());
        // Save a PNG by content so the test only depends on the default loader.
        let source = Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, true, 8, 112, 56).unwrap();
        source.fill(0xff000080);
        source.savev(&path, "png", &[])?;
        let buf = request()?.pixbuf();
        assert_eq!((buf.width(), buf.height()), (IMPORT_SIZE, IMPORT_SIZE / 2));
        assert!(buf.has_alpha());
        assert_eq!(&buf.read_pixel_bytes()[..4], &[255, 0, 0, 128]);
        let other = temp.path().join("other.png");
        fs::rename(&path, &other)?;
        std::os::unix::fs::symlink(other, &path)?;
        assert!(request().is_err());
        Ok(())
    }

    #[test]
    fn recorder_jump_never_falls_back_to_a_different_archive() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(temp.path().join("missing"));
        cfg.recordings = Some(temp.path().to_owned());
        cfg.archive_db = Some(temp.path().join("import.db"));
        rusqlite::Connection::open(temp.path().join("import.db"))?.execute_batch(
            "CREATE TABLE event(id,camera,label,start_time,end_time);
             INSERT INTO event VALUES ('abc','gate','person',10,20);
             CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES ('gate','abc.mp4',10,20);",
        )?;
        for footage in [false, true] {
            let request = |selected| wait_for_scan(&cfg, footage, selected, Some(0));
            let explicit = request(Some(true))?;
            assert!(explicit.use_native && !explicit.native && explicit.imported);
            assert!(explicit.archive.is_none() && explicit.requests.is_none());
            let initial = request(None)?;
            assert!(!initial.use_native && initial.archive.unwrap().events.len() == 1);
        }
        Ok(())
    }

    #[test]
    fn continuous_mode_initially_prefers_imports_to_an_empty_motion_index() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        cfg.recordings = Some(temp.path().to_owned());
        let imported = temp.path().join("import.db");
        cfg.archive_db = Some(imported.clone());
        rusqlite::Connection::open(imported)?.execute_batch(
            "CREATE TABLE event(id,camera,label,start_time,end_time);
             INSERT INTO event VALUES ('abc','gate','person',10,20)",
        )?;
        let db = rusqlite::Connection::open(temp.path().join("index.db"))?;
        db.execute_batch("CREATE TABLE motion_events(camera,start_time,end_time)")?;
        let scan = |cfg: &Config, selected| wait_for_scan(cfg, false, selected, None);
        let initial = scan(&cfg, None)?;
        assert!(initial.native && initial.imported && !initial.use_native);
        assert_eq!(initial.archive.unwrap().events[0].label, "person");
        assert!(scan(&cfg, Some(true))?.use_native);
        cfg.motion_only = true;
        assert!(scan(&cfg, None)?.use_native);
        cfg.motion_only = false;
        db.execute_batch("INSERT INTO motion_events VALUES ('gate',100,110)")?;
        assert!(scan(&cfg, None)?.use_native);
        assert!(!scan(&cfg, Some(false))?.use_native);
        db.execute_batch("UPDATE motion_events SET camera='garage'")?;
        let mut policy = cfg.recording_default();
        policy.mode = kestrel_wall::model::RecordingMode::Motion;
        cfg.recording.insert("garage".to_owned(), policy);
        assert!(scan(&cfg, None)?.use_native);
        assert!(wait_for_scan(&cfg, false, None, Some(1))?.use_native);
        let scoped = wait_for_scan(&cfg, false, None, Some(0))?;
        assert!(!scoped.use_native);
        assert_eq!(scoped.archive.unwrap().events[0].label, "person");
        cfg.store_uuid = Some("00000000-0000-0000-0000-000000000000".into());
        let movies = wait_for_scan(&cfg, true, None, None)?;
        assert!(movies.native && movies.native_unavailable && movies.use_native && movies.imported);
        assert!(movies.archive.is_none());
        let failed = scan(&cfg, None)?;
        assert!(failed.native_unavailable && failed.use_native && failed.imported);
        assert!(failed.archive.is_none());
        let explicit = scan(&cfg, Some(false))?;
        assert!(explicit.native && !explicit.native_unavailable && !explicit.use_native);
        assert_eq!(explicit.archive.unwrap().events[0].label, "person");
        Ok(())
    }

    const WHITE: &str = "videotestsrc num-buffers=8 pattern=white";

    pub(in crate::review) fn fixture(
        path: &Path,
        codec: &str,
        mid_group: bool,
        source: &str,
    ) -> Result<()> {
        let encoder = if codec == "h265" {
            "x265enc option-string=pools=none:frame-threads=1"
        } else {
            "x264enc threads=1"
        };
        let pipeline = gst::parse::launch(&format!(
            "{source} ! video/x-raw,format=I420,width=160,height=120 ! \
             {encoder} key-int-max=5 tune=zerolatency speed-preset=ultrafast ! \
             {codec}parse name=parsed ! mp4mux ! filesink name=file"
        ))?
        .downcast::<gst::Pipeline>()
        .unwrap();
        if mid_group {
            // Reproduce an older recording that started between keyframes.
            use std::sync::atomic::{AtomicBool, Ordering};
            let first = AtomicBool::new(true);
            pipeline
                .by_name("parsed")
                .unwrap()
                .static_pad("src")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                    if first.swap(false, Ordering::Relaxed) {
                        kestrel_wall::stream::DISCARD_PROBE_DATA
                    } else {
                        gst::PadProbeReturn::Remove
                    }
                })
                .unwrap();
        }
        pipeline
            .by_name("file")
            .unwrap()
            .set_property("location", path.to_str().unwrap());
        pipeline.set_state(gst::State::Playing)?;
        let result = pipeline.bus().unwrap().timed_pop_filtered(
            gst::ClockTime::from_seconds(6),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        );
        pipeline.set_state(gst::State::Null)?;
        ensure!(result.is_some_and(|msg| msg.type_() == gst::MessageType::Eos));
        Ok(())
    }

    fn decode(
        file: &File,
        cam: &Camera,
        burst: Option<[u32; 2]>,
        active: impl Fn() -> bool,
        deadline: Instant,
    ) -> Option<Thumbnail> {
        decode_to_row(
            file,
            cam,
            burst,
            active,
            deadline,
            Purpose::Row(&Mutex::new(None)),
        )
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(2)
    }

    #[test]
    fn two_stalled_bookmark_stops_leave_a_private_reader_for_retry() -> Result<()> {
        use crate::review::reader::Reader;
        static STOP: Semaphore = Semaphore::const_new(1);
        gst::init()?;
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        rusqlite::Connection::open(temp.path().join("index.db"))?.execute_batch(
            "CREATE TABLE motion_events(camera,start_time,end_time);
             INSERT INTO motion_events VALUES('gate',0,1);",
        )?;
        let index = Index::new(Archive::motion(&cfg)?);
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| -> Result<()> {
            let reader = Reader::default();
            let mut stalled = Vec::new();
            let mut results = vec![];
            for _ in 0..2 {
                let pipeline =
                    gst::parse::launch("videotestsrc num-buffers=1 ! fakesink name=out")?
                        .downcast::<gst::Pipeline>()
                        .unwrap();
                let (entered, blocked) = mpsc::channel();
                let (release, wait) = mpsc::channel();
                let wait = Mutex::new(wait);
                pipeline
                    .by_name("out")
                    .unwrap()
                    .static_pad("sink")
                    .unwrap()
                    .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                        let _ = entered.send(());
                        let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(8));
                        gst::PadProbeReturn::Remove
                    })
                    .unwrap();
                pipeline.set_state(gst::State::Playing)?;
                blocked.recv_timeout(Duration::from_secs(2))?;
                let pin = Arc::new(tempfile::tempfile()?);
                stalled.push((release, Arc::downgrade(&pin), reader.watch_publication()));
                let (tx, rx) = oneshot::channel();
                reader.request_private_timed(
                    &index,
                    &cfg,
                    Duration::from_millis(500),
                    move |_, _| {
                        stop_decoder(pipeline, Some(pin), &STOP);
                        Ok(())
                    },
                    move |result| {
                        let _ = tx.send(result);
                    },
                );
                // Only one stop can leave the lookup pool. The second
                // retains one reader permit even after its deadline.
                results.push(ctx.block_on(rx)?);
            }
            let (tx, rx) = oneshot::channel();
            reader.request_private(
                &index,
                &cfg,
                Duration::from_secs(2),
                |_, _| Ok(42),
                move |value| {
                    let _ = tx.send(value);
                },
            );
            assert_eq!(ctx.block_on(rx)?, Some(42));
            assert_eq!(results, [Ok(Some(())), Err(glib::FutureWithTimeoutError)]);
            assert_eq!(STOP.available_permits(), 0);
            for (release, pin, sent) in stalled {
                assert!(pin.upgrade().is_some());
                release.send(())?;
                let until = deadline();
                while pin.upgrade().is_some() {
                    assert!(Instant::now() < until);
                    std::thread::sleep(Duration::from_millis(1));
                }
                // The pin can drop before the timed-out reader sends its reply.
                sent.recv_timeout(Duration::from_secs(2))?;
            }
            Ok(())
        })?
    }

    #[test]
    fn a_stalled_poster_delivers_the_first_frame_at_the_row_deadline() -> Result<()> {
        gst::init()?;
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        let cam = &cfg.camera[0];
        let path = temp.path().join("poster.mp4");
        fixture(&path, &cam.codec, false, WHITE)?;
        rusqlite::Connection::open(temp.path().join("index.db"))?.execute_batch(
            "CREATE TABLE motion_events(camera,start_time,end_time);
             INSERT INTO motion_events VALUES('gate',0,1);",
        )?;
        let event = Archive::motion(&cfg)?.events.remove(0);
        let gate = Arc::new(Semaphore::new(1));
        let (job, mut row) = Request::reserve(&event, &gate).unwrap();
        let before = row.deadline - Duration::from_millis(1);
        let decoded = decode_to_row(
            &File::open(path)?,
            cam,
            Some([80, 120]),
            || true,
            job.deadline,
            Purpose::Row(&job.poster),
        );
        assert!(decoded.is_some());
        // Keep the sender and decoder slot occupied, as if teardown stalled.
        assert!(matches!(row.poll(before), Err(TryRecvError::Empty)));
        let image = row.poll(row.deadline)?;
        assert!(image.pixels[(HEIGHT / 2 * STRIDE + STRIDE / 2) as usize] > 220);
        drop(row);
        assert!(job.reply.is_closed());
        assert!(Request::reserve(&event, &gate).is_none());
        drop(job);
        let (_, mut empty) = Request::reserve(&event, &gate).unwrap();
        assert!(matches!(
            empty.poll(empty.deadline),
            Err(TryRecvError::Closed)
        ));
        Ok(())
    }

    #[test]
    fn preview_skips_undecodable_leading_delta_frames() -> Result<()> {
        gst::init()?;
        let temp = tempfile::tempdir()?;
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        for cam in &cfg.camera {
            let path = temp.path().join(format!("{}.mp4", cam.id));
            fixture(&path, &cam.codec, true, WHITE)?;
            let rgb = decode(&File::open(path)?, cam, None, || true, deadline())
                .expect("missing keyframe preview")
                .pixels;
            let center = (HEIGHT / 2 * STRIDE + STRIDE / 2) as usize;
            assert!(rgb[center] > 220, "{} preview rendered gray", cam.codec);
        }
        Ok(())
    }

    #[test]
    fn previews_follow_the_clip_after_a_profile_codec_change() -> Result<()> {
        gst::init()?;
        let temp = tempfile::tempdir()?;
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        for cam in &cfg.camera {
            let path = temp.path().join(format!("{}.mp4", cam.id));
            let codec = if cam.codec == "h264" { "h265" } else { "h264" };
            fixture(&path, codec, false, WHITE)?;
            let input = File::open(path)?;
            let rgb = decode(&input, cam, None, || true, deadline())
                .expect("Missing preview after codec change")
                .pixels;
            assert!(rgb[(HEIGHT / 2 * STRIDE + STRIDE / 2) as usize] > 220);
        }
        Ok(())
    }

    #[test]
    fn native_previews_decode_both_codecs_without_writing_images() -> Result<()> {
        gst::init()?;
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        cfg.camera[0].force_square_pixels = true;
        let index = rusqlite::Connection::open(temp.path().join("index.db"))?;
        index.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
             CREATE VIEW motion_events AS SELECT camera,MIN(start_time) AS start_time,
             MAX(end_time) AS end_time FROM recordings GROUP BY camera;",
        )?;
        fs::write(temp.path().join("damaged.mp4"), b"truncated")?;
        for cam in &cfg.camera {
            let name = format!("{}.mp4", cam.id);
            fixture(&temp.path().join(&name), &cam.codec, false, WHITE)?;
            index.execute(
                "INSERT INTO recordings VALUES (?1,'damaged.mp4',100,110),(?1,?2,110,120)",
                (&cam.id, name),
            )?;
        }
        drop(index);
        let scan = wait_for_scan(&cfg, false, None, None)?;
        assert!(scan.use_native);
        let archive = scan.archive.unwrap();
        let worker = scan.requests.unwrap();
        assert_eq!(archive.events.len(), 2);
        let gate = Arc::new(Semaphore::new(2));
        // Hold a canceled worker through the entire test to simulate a
        // stalled file read or decoder teardown. The next row can finish.
        let (held, canceled) = Request::reserve(&archive.events[0], &gate).unwrap();
        drop(canceled);
        assert!(held.reply.is_closed());
        assert_eq!(gate.available_permits(), 1);
        for mut event in archive.events {
            // A continuous group prefers the damaged first clip. Fallback
            // should recover the same picture as unmarked motion.
            for label in ["motion", "footage"] {
                event.label = label.into();
                let (job, result) = Request::reserve(&event, &gate).unwrap();
                worker.send(job).unwrap();
                let rgb = receive(result)?.pixels;
                assert_eq!(rgb.len(), (HEIGHT * STRIDE) as usize);
                // The 4:3 source is fully visible with black bars beside it.
                let center = (HEIGHT / 2 * STRIDE) as usize;
                assert!(rgb[center] < 16);
                assert!(rgb[center + STRIDE as usize / 2] > 220);
                assert!(rgb[center + STRIDE as usize - 1] < 16);
            }
        }
        assert_eq!(fs::read_dir(temp.path())?.count(), 4);
        Ok(())
    }

    #[test]
    fn an_untrimmed_seek_outside_the_burst_is_not_a_motion_poster() -> Result<()> {
        gst::init()?;
        let pipe = gst::Pipeline::new();
        let seek = |_, _| {
            let mut buf = gst::Buffer::new();
            buf.get_mut()
                .unwrap()
                .set_pts(gst::ClockTime::from_mseconds(108));
            let segment = gst::FormattedSegment::<gst::ClockTime>::new();
            Some(
                gst::Sample::builder()
                    .buffer(&buf)
                    .segment(&segment)
                    .build(),
            )
        };
        assert!(motion_sample(&pipe, [110, 120], seek).is_none());
        assert!(motion_sample(&pipe, [108, 108], seek).is_some());
        Ok(())
    }

    #[test]
    fn marked_posters_skip_dark_preroll_without_jumping_past_a_short_hit() -> Result<()> {
        gst::init()?;
        let temp = tempfile::tempdir()?;
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        let source = "concat name=c \
            videotestsrc num-buffers=8 pattern=black ! video/x-raw,framerate=5/1 ! c. \
            videotestsrc num-buffers=2 pattern=red ! video/x-raw,framerate=5/1 ! c. \
            videotestsrc num-buffers=8 pattern=green ! video/x-raw,framerate=5/1 ! c. c.";
        for cam in &cfg.camera {
            let path = temp.path().join(format!("{}.mp4", cam.id));
            fixture(&path, &cam.codec, false, source)?;
            let file = File::open(path)?;
            let center = |burst| {
                let image = decode(&file, cam, burst, || true, deadline()).expect("missing poster");
                let i = (HEIGHT / 2 * STRIDE + STRIDE / 2) as usize;
                (image.pixels[i], image.pixels[i + 1])
            };
            let (red, green) = center(None);
            assert!(red < 16 && green < 16);
            for burst in [[1600, 1600], [1600, 1800]] {
                let (red, green) = center(Some(burst));
                assert!(
                    red > 220 && green < 16,
                    "{} {burst:?} {red} {green}",
                    cam.codec
                );
            }
            let pending = Mutex::new(None);
            let _ = decode_to_row(
                &file,
                cam,
                Some([1600, 1800]),
                || true,
                deadline(),
                Purpose::Row(&pending),
            );
            // Read the fallback independently of the worker reply, as if
            // the final transition to Null still held the worker.
            let image = pending.into_inner().unwrap().unwrap();
            let i = (HEIGHT / 2 * STRIDE + STRIDE / 2) as usize;
            assert!(image.pixels[i] > 220 && image.pixels[i + 1] < 16);
            let (red, green) = center(Some([2200, 3200]));
            assert!(red < 16 && green > 220);
            assert!(decode(&file, cam, Some([1600, 1800]), || false, deadline()).is_none());
        }
        Ok(())
    }
}
