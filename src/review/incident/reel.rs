//! One software decoder and one bounded encoder. No external processes,
//! source addresses, audio tracks or network-capable demuxers are involved.
use super::super::{write_error, Control, SPACE};
use super::{filename, utc, Camera, Chapter, Progress, Result, Stage, WRITE};
use gst::prelude::*;
use nix::{
    errno::Errno,
    fcntl::{openat, AtFlags, OFlag, AT_FDCWD},
    sys::stat::{fstatat, Mode},
    unistd::{linkat, unlinkat, UnlinkatFlags},
};
use serde::Serialize;
use std::{
    fs::File,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    sync::{atomic::Ordering, Arc, OnceLock},
    thread,
    time::{Duration, Instant},
};

const FILE: &str = "incident.mp4";
const UNAVAILABLE: &str = "The video encoder or caption plugin is unavailable.";
const RENDER: &str = "The video encoder or muxer could not finish the optional review video.";
const MOVIE_WRITE: &str = "The optional review video could not be written.";
const MOVIE_READ: &str = "The optional review video could not be read back for verification.";
const DECODE: &str = "A clip could not be decoded within its recorded time range.";
const WAIT: Duration = Duration::from_secs(15);

#[derive(Serialize)]
pub(super) struct Video {
    pub file: &'static str,
    pub bytes: u64,
    pub sha256: String,
    pub frames: usize,
    pub duration_seconds: f64,
    pub method: &'static str,
    pub chapters: Vec<Cut>,
}

#[derive(Serialize)]
pub(super) struct Cut {
    source: String,
    start_seconds: f64,
    end_seconds: f64,
    first_frame_utc: String,
    last_frame_utc: String,
}

pub(super) struct Presentation {
    pub video: Option<Video>,
    pub unavailable: Option<&'static str>,
}

impl Presentation {
    fn unavailable(reason: &'static str) -> Self {
        Self {
            video: None,
            unavailable: Some(if reason == SPACE {
                "Not enough free space for the optional review video."
            } else {
                reason
            }),
        }
    }
}

fn staged(stage: &Stage, index: usize) -> Result<File> {
    let (name, dev, ino) = stage.created.get(index).ok_or(WRITE)?;
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
    let file = File::from(
        openat(stage.dir.as_ref(), name.as_str(), flags, Mode::empty()).map_err(|_| WRITE)?,
    );
    let meta = file.metadata().map_err(|_| WRITE)?;
    if !meta.is_file()
        || (meta.dev(), meta.ino()) != (*dev, *ino)
        || !stage
            .sealed
            .get(name)
            .and_then(Option::as_ref)
            .is_some_and(|original| kestrel_wall::seal::unchanged(original, &meta))
    {
        return Err(WRITE);
    }
    Ok(file)
}

pub(super) fn compile(
    stage: &mut Stage,
    cameras: &[Camera],
    chapters: &[Chapter<'_>],
    state: &Progress,
    reserve: u64,
) -> Result<Presentation> {
    compile_with(stage, state, |stage, file| {
        render(stage, cameras, chapters, state, file, reserve)
    })
}

fn compile_with(
    stage: &mut Stage,
    state: &Progress,
    encode: impl FnOnce(&Stage, &File) -> Result<(usize, f64, Vec<Cut>)>,
) -> Result<Presentation> {
    state.control.check()?;
    // The encoder seeks and writes directly, so there is no trustworthy
    // prefix to check after an interruption. Give it no name to share
    // with another writer. Closing the last descriptor discards a failed attempt.
    let create = || {
        openat(
            stage.dir.as_ref(),
            ".",
            OFlag::O_TMPFILE | OFlag::O_RDWR | OFlag::O_CLOEXEC,
            Mode::S_IRUSR | Mode::S_IWUSR,
        )
    };
    #[cfg(test)]
    let mut create = || {
        if let Some((_, error)) = stage.fail_create.take_if(|(name, _)| *name == FILE) {
            return Err(error);
        }
        create()
    };
    let file = match create() {
        Ok(fd) => File::from(fd),
        Err(Errno::EOPNOTSUPP) => {
            return Ok(Presentation::unavailable(
                "This disk does not support unnamed temporary files for the review video.",
            ));
        }
        Err(error) if write_error(error) == SPACE => return Ok(Presentation::unavailable(SPACE)),
        Err(_) => return Err(WRITE),
    };
    Stage::private(&file, 0o600)?;
    let result = encode(stage, &file).and_then(|rendered| {
        state.control.check()?;
        // A delayed write failure on the optional file can omit that file
        // only. The required reports and originals still have to sync.
        let sync = || {
            #[cfg(test)]
            if let Some(error) = state.sync_movie_error {
                return Err(error.into());
            }
            file.sync_all()
        };
        sync().map_err(|error| {
            if write_error(error) == SPACE {
                SPACE
            } else {
                MOVIE_WRITE
            }
        })?;
        Ok(rendered)
    });
    state.control.check()?;
    let (frames, duration_seconds, cuts) = match result {
        Ok(rendered) => rendered,
        Err(reason @ (DECODE | UNAVAILABLE | SPACE | RENDER | MOVIE_WRITE)) => {
            return Ok(Presentation::unavailable(reason));
        }
        Err(error) => return Err(error),
    };
    let info = file.metadata().map_err(|_| WRITE)?;
    if info.nlink() != 0 || info.len() == 0 {
        return Err(WRITE);
    }
    let readback = || {
        #[cfg(test)]
        if let Some(error) = state.read_movie_error {
            return Err(error.into());
        }
        kestrel_wall::seal::sha256_while(&file, &info, || state.running())
    };
    let digest = readback();
    state.control.check()?;
    if !kestrel_wall::seal::unchanged(&info, &file.metadata().map_err(|_| WRITE)?) {
        return Err(WRITE);
    }
    let Ok(sha256) = digest else {
        return Ok(Presentation::unavailable(MOVIE_READ));
    };
    // linkat never replaces an existing name. Watch the transition to a
    // named file so a concurrent edit cannot inherit the completed seal.
    let changes = Stage::watch(&stage.dir)?;
    let path = format!("/proc/self/fd/{}", file.as_raw_fd());
    match linkat(
        AT_FDCWD,
        path.as_str(),
        stage.dir.as_ref(),
        FILE,
        AtFlags::AT_SYMLINK_FOLLOW,
    ) {
        Ok(()) => {}
        Err(error) if write_error(error) == SPACE => return Ok(Presentation::unavailable(SPACE)),
        Err(_) => return Err(WRITE),
    }
    stage
        .created
        .push((FILE.to_owned(), info.dev(), info.ino()));
    stage.seal(FILE, &file)?;
    let created = changes.read_events().is_ok_and(|events| {
        matches!(events.as_slice(), [event] if event.mask == nix::sys::inotify::AddWatchFlags::IN_CREATE
            && event.name.as_deref() == Some(FILE.as_ref()))
    });
    if !created || !stage.intact(FILE) {
        stage.sealed.remove(FILE);
        return Err(WRITE);
    }
    Ok(Presentation {
        video: Some(Video {
            file: FILE,
            bytes: info.len(),
            frames,
            duration_seconds,
            chapters: cuts,
            sha256,
            method: concat!(
                "Silent H.264 review copy. Clip excerpts ordered by start, ",
                "simultaneous cameras shown in sequence. Captions identify ",
                "the camera and excerpt start in UTC. Gaps skipped. Original files unchanged."
            ),
        }),
        unavailable: None,
    })
}

/// The report may already be partly written when a finished MP4 needs
/// to yield its space. Never unlink a substituted file or an original.
pub(super) fn omit(stage: &mut Stage, index: usize, reason: &'static str) -> Result<Presentation> {
    let names = [FILE, "manifest.json", "index.html"];
    let suffix = stage.created.get(index..).ok_or(WRITE)?;
    if suffix.is_empty()
        || suffix.len() > names.len()
        || !suffix
            .iter()
            .zip(names)
            .all(|((name, _, _), expected)| name == expected)
    {
        return Err(WRITE);
    }
    while stage.created.len() > index {
        let (name, dev, ino) = stage.created.last().ok_or(WRITE)?;
        let stat = fstatat(
            stage.dir.as_ref(),
            name.as_str(),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        )
        .map_err(|_| WRITE)?;
        if (stat.st_dev, stat.st_ino) != (*dev, *ino)
            || stat.st_nlink != 1
            || !(stage.removable(name) || stage.partial_intact(name, *dev, *ino))
        {
            // A failed watch check may have drained the event. A later
            // cleanup must not interpret the empty queue as permission.
            stage.cleanup_only = None;
            return Err(WRITE);
        }
        unlinkat(
            stage.dir.as_ref(),
            name.as_str(),
            UnlinkatFlags::NoRemoveDir,
        )
        .map_err(|_| WRITE)?;
        // A retry may recreate these names. A partial replacement must
        // never inherit the identity from a previously completed report.
        stage.sealed.remove(name);
        stage.partial.remove(name);
        stage.created.pop();
    }
    Ok(Presentation::unavailable(reason))
}

fn renderer_error(message: &gst::MessageRef) -> &'static str {
    // A filesink write can lose a race with another writer after the
    // space probe. Only this known optional output may fail independently.
    // Never relax open, permission, identity or unclassified I/O failures.
    let Some(source) = message.src() else {
        return WRITE;
    };
    match source.name().as_str() {
        "encoder" | "parser" | "muxer" => RENDER,
        "output" => match message.view() {
            gst::MessageView::Error(e) if e.error().matches(gst::ResourceError::NoSpaceLeft) => {
                SPACE
            }
            gst::MessageView::Error(e) if e.error().matches(gst::ResourceError::Write) => {
                MOVIE_WRITE
            }
            _ => WRITE,
        },
        _ => WRITE,
    }
}

struct Pipe(gst::Pipeline);

impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

impl Pipe {
    fn new(spec: &str) -> Result<Self> {
        Ok(Self(
            gst::parse::launch(spec)
                .map_err(|_| UNAVAILABLE)?
                .downcast::<gst::Pipeline>()
                .map_err(|_| UNAVAILABLE)?,
        ))
    }

    fn node(&self, name: &str) -> Result<gst::Element> {
        self.0.by_name(name).ok_or(UNAVAILABLE)
    }

    fn bus(&self) -> Result<gst::Bus> {
        self.0.bus().ok_or(UNAVAILABLE)
    }

    // Start on or before the excerpt. Never invent a frame on a
    // fractional boundary. The sample loop still uses source stream time.
    fn play_excerpt(&self, bus: &gst::Bus, offset: f64, writer: &Encoder<'_>) -> Result<()> {
        if offset >= 1.0 {
            let start = Instant::now();
            self.0.set_state(gst::State::Paused).map_err(|_| DECODE)?;
            loop {
                writer.check()?;
                if start.elapsed() >= WAIT {
                    return Err(DECODE);
                }
                if let Some(event) = bus.timed_pop_filtered(
                    gst::ClockTime::from_mseconds(25),
                    &[
                        gst::MessageType::Error,
                        gst::MessageType::Eos,
                        gst::MessageType::AsyncDone,
                    ],
                ) {
                    if event.type_() != gst::MessageType::AsyncDone {
                        return Err(DECODE);
                    }
                    break;
                }
            }
            let target = gst::ClockTime::try_from_seconds_f64(offset).map_err(|_| DECODE)?;
            // Some imports have no usable seek index. If a seek is
            // rejected the normal sequential decode remains available.
            let _ = self.0.seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT | gst::SeekFlags::SNAP_BEFORE,
                target,
            );
        }
        self.play()
    }

    fn play(&self) -> Result<()> {
        self.0
            .set_state(gst::State::Playing)
            .map(|_| ())
            .map_err(|_| UNAVAILABLE)
    }
}

struct Encoder<'a> {
    pipe: Pipe,
    source: gst::Element,
    bus: gst::Bus,
    failed: Arc<OnceLock<&'static str>>,
    control: &'a Control,
    frames: usize,
}

impl<'a> Encoder<'a> {
    fn new(file: &File, control: &'a Arc<Control>, reserve: u64) -> Result<Self> {
        let pipe = Pipe::new(
            "appsrc name=frames format=time caps=\"video/x-raw,format=I420,width=960,height=540,framerate=10/1,pixel-aspect-ratio=1/1\" ! \
             x264enc name=encoder tune=zerolatency speed-preset=veryfast threads=2 bitrate=2000 key-int-max=30 ! \
             h264parse name=parser ! mp4mux name=muxer trak-timescale=10000 ! filesink name=output sync=false buffer-mode=unbuffered")?;
        let source = pipe.node("frames")?;
        let sink = pipe.node("output")?;
        sink.set_property("location", format!("/proc/self/fd/{}", file.as_raw_fd()));
        let checked_file = file.try_clone().map_err(|_| WRITE)?;
        let failed = Arc::new(OnceLock::new());
        let refusal = failed.clone();
        let guard = control.clone();
        sink.static_pad("sink")
            .ok_or(UNAVAILABLE)?
            .add_probe(
                gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
                move |_, info| {
                    if refusal.get().is_some() {
                        return kestrel_wall::stream::DISCARD_PROBE_DATA;
                    }
                    let admit = || {
                        guard.check()?;
                        let bytes = if let Some(buffer) = info.buffer() {
                            buffer.size() as u64
                        } else {
                            info.buffer_list()
                                .ok_or(WRITE)?
                                .iter()
                                .try_fold(0u64, |n, b| n.checked_add(b.size() as u64))
                                .ok_or(SPACE)?
                        };
                        guard.space(&checked_file, bytes, 1, reserve)
                    };
                    if let Err(error) = admit() {
                        let _ = refusal.set(error);
                        kestrel_wall::stream::DISCARD_PROBE_DATA
                    } else {
                        gst::PadProbeReturn::Ok
                    }
                },
            )
            .ok_or(UNAVAILABLE)?;
        let bus = pipe.bus()?;
        pipe.play()?;
        Ok(Self {
            pipe,
            source,
            bus,
            failed,
            control,
            frames: 0,
        })
    }

    fn check(&self) -> Result<()> {
        self.control.check()?;
        if let Some(error) = self.failed.get() {
            return Err(*error);
        }
        if let Some(message) = self.bus.pop_filtered(&[gst::MessageType::Error]) {
            return Err(renderer_error(&message));
        }
        Ok(())
    }

    fn push(&mut self, mut frame: gst::Buffer, at: f64, duration: f64) -> Result<()> {
        let wait = Instant::now();
        self.check()?;
        while self.source.property::<u64>("current-level-buffers") >= 3 {
            self.check()?;
            if wait.elapsed() > WAIT {
                return Err(UNAVAILABLE);
            }
            thread::sleep(Duration::from_millis(5));
        }
        let buffer = frame.make_mut();
        buffer.set_pts(gst::ClockTime::from_nseconds((at * 1e9).round() as u64));
        buffer.set_dts(gst::ClockTime::NONE);
        buffer.set_duration(gst::ClockTime::from_nseconds(
            (duration * 1e9).round().max(1.) as u64,
        ));
        buffer.set_offset(self.frames as u64);
        buffer.set_offset_end(self.frames as u64 + 1);
        self.source
            .emit_by_name::<gst::FlowReturn>("push-buffer", &[&frame])
            .into_result()
            .map_err(|_| UNAVAILABLE)?;
        self.frames += 1;
        Ok(())
    }

    fn finish(self) -> Result<()> {
        self.check()?;
        self.source
            .emit_by_name::<gst::FlowReturn>("end-of-stream", &[])
            .into_result()
            .map_err(|_| UNAVAILABLE)?;
        let wait = Instant::now();
        loop {
            self.control.check()?;
            if let Some(error) = self.failed.get() {
                return Err(*error);
            }
            if wait.elapsed() > WAIT {
                return Err(UNAVAILABLE);
            }
            if let Some(message) = self.bus.timed_pop_filtered(
                gst::ClockTime::from_mseconds(25),
                &[gst::MessageType::Error, gst::MessageType::Eos],
            ) {
                if message.type_() != gst::MessageType::Eos {
                    return Err(renderer_error(&message));
                }
                break;
            }
        }
        self.pipe.0.set_state(gst::State::Null).map_err(|_| WRITE)?;
        if let Some(error) = self.failed.get() {
            return Err(*error);
        }
        Ok(())
    }
}

fn render(
    stage: &Stage,
    cameras: &[Camera],
    chapters: &[Chapter<'_>],
    state: &Progress,
    output: &File,
    reserve: u64,
) -> Result<(usize, f64, Vec<Cut>)> {
    gst::init().map_err(|_| UNAVAILABLE)?;
    let mut writer = Encoder::new(output, &state.control, reserve)?;
    let mut cuts = Vec::with_capacity(chapters.len());
    let mut elapsed = 0.;
    for (index, chapter) in chapters.iter().enumerate() {
        writer.check()?;
        let camera = &cameras[chapter.part.camera];
        let input = staged(stage, chapter.index)?;
        let cut = excerpt(&mut writer, &input, camera, chapter, elapsed)?;
        elapsed = cut.end_seconds;
        cuts.push(cut);
        state.done.store(index + 1, Ordering::Relaxed);
    }
    let frames = writer.frames;
    writer.finish()?;
    Ok((frames, elapsed, cuts))
}

fn excerpt(
    writer: &mut Encoder<'_>,
    input: &File,
    camera: &Camera,
    chapter: &Chapter<'_>,
    start: f64,
) -> Result<Cut> {
    // A single camera can change format inside an incident. Inspect the
    // independently verified original at each chapter boundary.
    let actual = kestrel_wall::mp4::video_codec(input).map_err(|_| DECODE)?;
    let codec = match actual.unwrap_or(&camera.codec) {
        "h264" => "h264",
        "h265" => "h265",
        _ => return Err(DECODE),
    };
    let square = if camera.force_square_pixels {
        "capssetter caps=\"video/x-raw,pixel-aspect-ratio=(fraction)1/1\" ! "
    } else {
        ""
    };
    let pipe = Pipe::new(&format!(
        "filesrc name=input ! qtdemux name=m m.video_0 ! {codec}parse ! video/x-{codec},width=[1,4096],height=[1,4096] ! \
         avdec_{codec} max-threads=2 ! {square}videoconvertscale add-borders=true ! \
         video/x-raw,format=I420,width=960,height=540,pixel-aspect-ratio=1/1 ! \
         textoverlay name=caption font-desc=\"Sans Bold 11\" valignment=top halignment=left shaded-background=true ! \
         appsink name=decoded sync=false max-buffers=2 enable-last-sample=false"))?;
    pipe.node("input")?
        .set_property("location", format!("/proc/self/fd/{}", input.as_raw_fd()));
    let when = utc(chapter.span.start)?;
    pipe.node("caption")?.set_property(
        "text",
        format!(
            "{}    •    From {} UTC",
            camera.id,
            when[..23].replace('T', " ")
        ),
    );
    let output = pipe.node("decoded")?;
    let bus = pipe.bus()?;
    let clip = &chapter.part.clip;
    pipe.play_excerpt(&bus, chapter.span.start - clip.start, writer)?;
    let mut last_received = Instant::now();
    let mut first = None;
    let mut previous = None;
    let mut pending: Option<(gst::Buffer, f64)> = None;
    let mut last_offset = None;
    loop {
        writer.check()?;
        let sample =
            output.emit_by_name::<Option<gst::Sample>>("try-pull-sample", &[&25_000_000u64]);
        if bus.pop_filtered(&[gst::MessageType::Error]).is_some() {
            return Err(DECODE);
        }
        let Some(sample) = sample else {
            if output.property::<bool>("eos") {
                break;
            }
            if last_received.elapsed() > WAIT {
                return Err(DECODE);
            }
            continue;
        };
        last_received = Instant::now();
        let buffer = sample.buffer().ok_or(DECODE)?;
        if buffer
            .flags()
            .intersects(gst::BufferFlags::CORRUPTED | gst::BufferFlags::GAP)
        {
            return Err(DECODE);
        }
        let offset = sample
            .segment()
            .and_then(|s| s.downcast_ref::<gst::ClockTime>())
            .and_then(|s| s.to_stream_time(buffer.pts()?))
            .ok_or(DECODE)?
            .nseconds() as f64
            / 1e9;
        if last_offset.is_some_and(|value| offset < value) {
            return Err(DECODE);
        }
        last_offset = Some(offset);
        let at = clip.start + offset;
        if at >= chapter.span.end {
            break;
        }
        #[cfg(test)]
        if at < chapter.span.start {
            writer.control.lead_frames.fetch_add(1, Ordering::Relaxed);
        }
        if at < chapter.span.start || previous.is_some_and(|t| at - t < 0.099_99) {
            continue;
        }
        let origin = *first.get_or_insert(at);
        let position = start + (at - origin);
        if let Some((prior, pts)) = pending.take() {
            writer.push(prior, pts, position - pts)?;
        }
        pending = Some((buffer.to_owned(), position));
        previous = Some(at);
    }
    let (final_frame, pts) = pending.ok_or(DECODE)?;
    let last = previous.ok_or(DECODE)?;
    // x264 supplies one nominal output period for the last frame even
    // when the original stream was slower. End each chapter on that same
    // presentation clock. Never duplicate an image or include a later one.
    let tail = 0.1;
    writer.push(final_frame, pts, tail)?;
    Ok(Cut {
        source: filename(chapter.index),
        start_seconds: start,
        end_seconds: pts + tail,
        first_frame_utc: utc(first.ok_or(DECODE)?)?,
        last_frame_utc: utc(last)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn rendering_never_claims_another_writers_movie() -> anyhow::Result<()> {
        use std::io::Write;
        let root = tempfile::tempdir()?;
        for failed in [true, false] {
            let mut stage = Stage::new(File::open(root.path())?).unwrap();
            let path = stage.location().unwrap().join(FILE);
            let result = compile_with(&mut stage, &Progress::default(), |_, mut output| {
                output.write_all(b"render").unwrap();
                fs::write(&path, b"edited").unwrap();
                if failed {
                    Err(SPACE)
                } else {
                    Ok((1, 0.1, Vec::new()))
                }
            });
            assert_eq!(fs::read(&path)?, b"edited");
            if failed {
                assert!(result.unwrap().video.is_none());
            } else {
                assert!(matches!(result, Err(WRITE)));
            }
            assert!(!stage.cleanup());
            assert_eq!(fs::read(path)?, b"edited");
        }
        Ok(())
    }

    #[test]
    fn unavailable_movie_storage_leaves_the_originals_alone() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        for error in [Errno::EOPNOTSUPP, Errno::ENOSPC, Errno::EACCES] {
            let mut stage = Stage::new(File::open(root.path())?).unwrap();
            let original = stage.create("000001.mp4").unwrap();
            original.file.set_len(7)?;
            stage.seal("000001.mp4", &original.file).unwrap();
            stage.fail_create = Some((FILE, error));
            let result = compile_with(&mut stage, &Progress::default(), |_, _| Err(WRITE));
            if error == Errno::EACCES {
                assert!(matches!(result, Err(WRITE)));
            } else {
                let reason = result.unwrap().unavailable.unwrap();
                assert!(reason.contains(if error == Errno::ENOSPC {
                    "space"
                } else {
                    "unnamed"
                }));
            }
            assert!(stage.intact("000001.mp4"));
            assert_eq!(stage.created.len(), 1);
            assert!(stage.cleanup());
        }
        Ok(())
    }

    #[test]
    fn unnamed_movie_is_linked_only_after_encoder_readback() -> anyhow::Result<()> {
        use sha2::{Digest, Sha256};
        gst::init()?;
        let root = tempfile::tempdir()?;
        let mut stage = Stage::new(File::open(root.path())?).unwrap();
        let path = stage.location().unwrap().join(FILE);
        let state = Progress::default();
        let result = compile_with(&mut stage, &state, |_, file| {
            let mut writer = Encoder::new(file, &state.control, 0)?;
            let frame = gst::Buffer::from_slice(vec![128u8; 960 * 540 * 3 / 2]);
            writer.push(frame, 0., 0.1)?;
            writer.finish()?;
            assert!(!path.exists());
            Ok((1, 0.1, Vec::new()))
        })
        .unwrap();
        let video = result.video.unwrap();
        let media = fs::read(&path)?;
        assert_eq!(video.bytes, media.len() as u64);
        assert_eq!(video.sha256, format!("{:x}", Sha256::digest(media)));
        assert!(stage.intact(FILE));
        assert!(stage.cleanup());
        Ok(())
    }

    #[test]
    fn runtime_errors_from_the_muxer_can_omit_only_the_optional_movie() -> anyhow::Result<()> {
        gst::init()?;
        let root = tempfile::tempdir()?;
        let mut stage = Stage::new(File::open(root.path())?).unwrap();
        let original = stage.create("000001.mp4").unwrap();
        original.file.set_len(7)?;
        stage.seal("000001.mp4", &original.file).unwrap();
        let movie = stage.create(FILE).unwrap();
        let control = Arc::new(Control::default());
        let writer = Encoder::new(&movie.file, &control, 0).unwrap();
        for (element, error) in [
            ("encoder", RENDER),
            ("muxer", RENDER),
            ("parser", RENDER),
            ("output", WRITE),
        ] {
            let source = writer.pipe.node(element).unwrap();
            let problem = gst::message::Error::builder(
                gst::StreamError::Encode,
                "synthetic renderer failure",
            )
            .src(&source)
            .build();
            writer.bus.post(problem)?;
            assert_eq!(writer.check(), Err(error));
        }
        let sink = writer.pipe.node("output").unwrap();
        for (kind, error) in [
            (gst::ResourceError::NoSpaceLeft, SPACE),
            (gst::ResourceError::Write, MOVIE_WRITE),
            (gst::ResourceError::OpenWrite, WRITE),
            (gst::ResourceError::NotAuthorized, WRITE),
        ] {
            writer.bus.post(
                gst::message::Error::builder(kind, "synthetic filesink error")
                    .src(&sink)
                    .build(),
            )?;
            assert_eq!(writer.check(), Err(error));
        }
        drop(writer);
        let missing = omit(&mut stage, 1, RENDER).unwrap();
        assert!(missing.video.is_none());
        assert_eq!(missing.unavailable, Some(RENDER));
        assert_eq!(stage.created.len(), 1);
        assert_eq!(original.file.metadata()?.len(), 7);
        assert!(!stage.location().unwrap().join(FILE).exists());
        assert!(stage.cleanup());
        Ok(())
    }

    #[test]
    fn retry_rechecks_seals_and_forgets_only_removed_files() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        for edited in [false, true] {
            let mut stage = Stage::new(File::open(root.path())?).unwrap();
            for name in ["000001.mp4", FILE, "manifest.json", "index.html"] {
                let file = stage.create(name).unwrap();
                file.file.set_len(10)?;
                stage.seal(name, &file.file).unwrap();
            }
            let path = stage.location().unwrap().join(FILE);
            if edited {
                fs::write(&path, b"changed")?;
                assert!(matches!(staged(&stage, 1), Err(WRITE)));
                assert!(matches!(omit(&mut stage, 1, SPACE), Err(WRITE)));
                assert!(!stage.cleanup());
                assert_eq!(fs::read(&path)?, b"changed");
            } else {
                omit(&mut stage, 1, SPACE).unwrap();
                assert_eq!(stage.sealed.len(), 1);
                assert!(stage.intact("000001.mp4"));
                // Cancellation halfway through a retry leaves a fresh,
                // unsealed report. The old report cannot own this name.
                stage.create("manifest.json").unwrap();
                assert!(stage.cleanup());
            }
        }
        Ok(())
    }

    #[test]
    fn retry_preserves_an_edited_partial_report() -> anyhow::Result<()> {
        use std::io::Write;
        let root = tempfile::tempdir()?;
        for edited in [true, false] {
            let mut stage = Stage::new(File::open(root.path())?).unwrap();
            stage.create(FILE).unwrap();
            let mut report = stage.create("manifest.json").unwrap();
            report.write_all(b"prefix")?;
            drop(report);
            let path = stage.location().unwrap().join("manifest.json");
            if edited {
                fs::write(&path, b"edited")?;
                assert!(matches!(omit(&mut stage, 0, SPACE), Err(WRITE)));
                assert!(!stage.cleanup());
                assert_eq!(fs::read(path)?, b"edited");
            } else {
                omit(&mut stage, 0, SPACE).unwrap();
                assert!(!path.exists());
                assert!(stage.cleanup());
            }
        }
        Ok(())
    }

    #[test]
    fn retry_does_not_delete_a_replaced_movie() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let mut stage = Stage::new(File::open(root.path())?).unwrap();
        stage.create("000001.mp4").unwrap();
        let movie = stage.create(FILE).unwrap();
        let path = stage.location().unwrap().join(FILE);
        fs::remove_file(&path)?;
        fs::write(&path, b"someone else's file")?;
        assert!(matches!(omit(&mut stage, 1, SPACE), Err(WRITE)));
        assert_eq!(fs::read(&path)?, b"someone else's file");
        drop(movie);
        Ok(())
    }
}
