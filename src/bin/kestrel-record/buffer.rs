//! Reserve real tmpfs pages ahead of filesink. The kernel keeps them charged
//! while any descriptor is open, including during pre-roll, publication and
//! detached teardown. No hand-off between queues can accidentally free space.
use anyhow::{ensure, Context, Result};
use gst::prelude::*;
use nix::{
    fcntl::{fallocate, FallocateFlags},
    sys::{
        statfs::{fstatfs, statfs, TMPFS_MAGIC},
        statvfs::fstatvfs,
    },
};
use std::{
    collections::HashMap,
    fs::File,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
};

pub(super) const RESERVE: u64 = 256 << 20;
const QUANTUM: u64 = 64 << 10;
const MAX_STEP: u64 = 1 << 20;
// Leave room for a full admission step, not merely a byte above reserve.
pub(super) const READY: u64 = RESERVE + MAX_STEP;
const RESERVATION_FAILED: &str = "kestrel-motion-buffer-failed";
// All inputs and lingering asynchronous sinks share the same admission lock.
// Bound each critical section even for an unusually large encoded frame.
static GROWTH: Mutex<()> = Mutex::new(());

#[derive(Default)]
struct Reservation {
    sent: u64,
    allocated: u64,
}

impl Reservation {
    fn admit(
        &mut self,
        bytes: u64,
        reserve: u64,
        open: impl FnOnce() -> Result<File>,
    ) -> Result<bool> {
        self.admit_with(bytes, reserve, open, |file, offset, len| {
            fallocate(file, FallocateFlags::FALLOC_FL_KEEP_SIZE, offset, len)
        })
    }

    fn admit_with(
        &mut self,
        bytes: u64,
        reserve: u64,
        open: impl FnOnce() -> Result<File>,
        allocate: impl Fn(&File, i64, i64) -> nix::Result<()>,
    ) -> Result<bool> {
        // mp4mux writes sequentially and seeks back to patch headers. Charging
        // even rewrites is conservative and does not alter the logical EOF.
        let end = self
            .sent
            .checked_add(bytes)
            .context("Motion buffer overflow")?;
        if end > self.allocated {
            let file = open()?;
            if self.allocated == 0 {
                ensure!(
                    fstatfs(&file)?.filesystem_type() == TMPFS_MAGIC,
                    "Expected tmpfs"
                );
            }
            let target = end
                .checked_next_multiple_of(QUANTUM)
                .context("Motion buffer overflow")?;
            while self.allocated < target {
                let step = (target - self.allocated).min(MAX_STEP);
                let _guard = GROWTH
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Reservation failed"))?;
                let stat = fstatvfs(&file)?;
                let available = stat.blocks_available().saturating_mul(stat.fragment_size());
                if available.saturating_sub(reserve) < step {
                    return Ok(false);
                }
                match allocate(&file, self.allocated.try_into()?, step.try_into()?) {
                    // Another tmpfs user can win after the free-space probe.
                    Err(nix::errno::Errno::ENOSPC) => return Ok(false),
                    result => result?,
                }
                self.allocated += step;
            }
        }
        self.sent = end;
        Ok(true)
    }
}

fn size(info: &gst::PadProbeInfo<'_>) -> Option<u64> {
    if let Some(buffer) = info.buffer() {
        return Some(buffer.size() as u64);
    }
    info.buffer_list()?
        .iter()
        .try_fold(0u64, |n, b| n.checked_add(b.size() as u64))
}

type Files = Arc<Mutex<HashMap<PathBuf, (File, PathBuf)>>>;

#[derive(Clone, Default)]
pub(super) struct Buffers {
    pub files: Files,
    bus: glib::WeakRef<gst::Bus>,
    failed: Arc<OnceLock<()>>,
    cutoff: Arc<AtomicBool>,
    low_space: Arc<AtomicBool>,
}

impl Buffers {
    pub fn attach(writer: &gst::Element, stem: String) -> Result<Self> {
        Self::install(writer, stem, glib::user_runtime_dir(), RESERVE)
    }

    fn install(writer: &gst::Element, stem: String, ram: PathBuf, reserve: u64) -> Result<Self> {
        ensure!(
            statfs(&ram)?.filesystem_type() == TMPFS_MAGIC,
            "Motion buffering requires a tmpfs runtime directory"
        );
        let bus = writer
            .parent()
            .and_downcast::<gst::Pipeline>()
            .and_then(|p| p.bus())
            .context("Missing motion pipeline bus")?;
        let buffers = Self {
            bus: bus.downgrade(),
            ..Self::default()
        };
        // async-finalize creates a new filesink per MP4, after muxing.
        let active = buffers.clone();
        writer.connect("sink-added", false, move |args| {
            let probe = args
                .get(1)
                .and_then(|v| v.get::<gst::Element>().ok())
                .and_then(|sink| sink.static_pad("sink"))
                .and_then(|pad| active.watch(&pad, reserve));
            if probe.is_none() {
                active.fail(false);
            }
            None
        });
        // splitmuxsink opens its own descriptor, retaining ours until the
        // matching close message. Never fall back to a path on disk.
        const INVALID: &str = "/dev/null/missing-motion-buffer";
        writer.set_property("location", INVALID);
        let open = buffers.clone();
        writer.connect("format-location", false, move |args| {
            let allocate = || {
                if open.exhausted() {
                    return None;
                }
                let index = args.get(1)?.get::<u32>().ok()?;
                let file = tempfile::tempfile_in(&ram).ok()?;
                let path = format!("/proc/self/fd/{}", file.as_raw_fd());
                let name = PathBuf::from(format!("{stem}-{index:08}.part"));
                open.files
                    .lock()
                    .ok()?
                    .insert(PathBuf::from(&path), (file, name));
                Some(path)
            };
            let location = allocate().unwrap_or_else(|| {
                open.fail(false);
                INVALID.to_owned()
            });
            Some(location.to_value())
        });
        Ok(buffers)
    }

    fn watch(&self, pad: &gst::Pad, reserve: u64) -> Option<gst::PadProbeId> {
        let reservation = Mutex::new(Reservation::default());
        let active = self.clone();
        pad.add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            move |pad, info| {
                if active.exhausted() {
                    return kestrel_wall::stream::DISCARD_PROBE_DATA;
                }
                let admit = || -> Result<bool> {
                    let bytes = size(info).context("Invalid muxed buffer")?;
                    let mut held = reservation
                        .lock()
                        .map_err(|_| anyhow::anyhow!("Reservation failed"))?;
                    held.admit(bytes, reserve, || active.source(pad))
                };
                let result = admit();
                if !matches!(result, Ok(true)) {
                    // Latch the failure. Never allow a later write or publish
                    // a fragment that has had even one buffer refused.
                    active.fail(matches!(result, Ok(false)));
                    kestrel_wall::stream::DISCARD_PROBE_DATA
                } else {
                    gst::PadProbeReturn::Ok
                }
            },
        )
    }

    fn source(&self, pad: &gst::Pad) -> Result<File> {
        let name = pad
            .parent_element()
            .context("Missing motion sink")?
            .property::<Option<String>>("location")
            .context("Missing motion path")?;
        // Release the per-camera map before filesystem work.
        let files = self
            .files
            .lock()
            .map_err(|_| anyhow::anyhow!("Motion buffer failed"))?;
        Ok(files
            .get(Path::new(&name))
            .context("Missing motion file")?
            .0
            .try_clone()?)
    }

    fn exhausted(&self) -> bool {
        self.failed.get().is_some()
    }

    // Serialize simultaneous refusals. Queue a boundary *before* returning
    // DROP to the first failing sink. A completed MP4 whose close message
    // was already on the bus is still safe to select. No close after this
    // boundary can be trusted, including another sink finalizing in parallel.
    fn fail(&self, reserve_refused: bool) {
        self.failed.get_or_init(|| {
            self.low_space.store(reserve_refused, Ordering::Release);
            let marker =
                gst::message::Application::new(gst::Structure::new_empty(RESERVATION_FAILED));
            if self
                .bus
                .upgrade()
                .is_none_or(|bus| bus.post(marker).is_err())
            {
                self.cutoff.store(true, Ordering::Release);
            }
        });
    }

    pub fn accept(&self, message: &gst::MessageRef) -> bool {
        if message.type_() == gst::MessageType::Application
            && message
                .structure()
                .is_some_and(|s| s.name() == RESERVATION_FAILED)
        {
            self.cutoff.store(true, Ordering::Release);
        }
        !self.cut_off()
    }

    #[cfg(test)]
    pub fn simulate_reserve_refusal(&self) {
        self.fail(true);
    }

    pub fn reserve_refused(&self) -> bool {
        self.low_space.load(Ordering::Acquire)
    }

    pub fn cut_off(&self) -> bool {
        self.cutoff.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, os::unix::fs::MetadataExt, time::Duration};

    #[test]
    fn reservations_survive_incremental_writes_and_file_handoffs() -> Result<()> {
        let dir = tempfile::tempdir_in("/dev/shm")?;
        let mut file = tempfile::tempfile_in(dir.path())?;
        let mut reservation = Reservation::default();
        reservation.admit(1, 0, || Ok(file.try_clone()?))?;
        assert_eq!(file.metadata()?.len(), 0);
        assert!(file.metadata()?.blocks() * 512 >= QUANTUM);
        file.write_all(&[1])?;
        // Neither a partial packet nor filling the rest of the already
        // reserved extent may acquire another descriptor or take the lock.
        reservation.admit(QUANTUM - 1, 0, || panic!("already paid"))?;
        file.write_all(&vec![2; QUANTUM as usize - 1])?;
        reservation.admit(1, 0, || Ok(file.try_clone()?))?;
        file.write_all(&[3])?;
        assert_eq!(file.metadata()?.len(), QUANTUM + 1);
        let previous = reservation.allocated;
        assert!(!reservation.admit(QUANTUM, u64::MAX, || Ok(file.try_clone()?))?);
        assert!(reservation
            .admit(QUANTUM, 0, || anyhow::bail!("open failed"))
            .is_err());
        assert_eq!(
            (reservation.sent, reservation.allocated),
            (QUANTUM + 1, previous)
        );
        let held_by_writer = file.try_clone()?;
        drop(file);
        assert!(held_by_writer.metadata()?.blocks() * 512 >= 2 * QUANTUM);
        assert_eq!(held_by_writer.metadata()?.len(), QUANTUM + 1);
        Ok(())
    }

    #[test]
    fn tmpfs_can_fill_between_the_space_check_and_allocation() -> Result<()> {
        let mut claim = Reservation::default();
        let file = tempfile::tempfile_in("/dev/shm")?;
        let mut try_reserve =
            |error| claim.admit_with(1, 0, || Ok(file.try_clone()?), |_, _, _| Err(error));
        assert!(try_reserve(nix::errno::Errno::EIO).is_err());
        assert!(!try_reserve(nix::errno::Errno::ENOSPC)?);
        assert_eq!((claim.sent, claim.allocated), (0, 0));
        assert!(claim.admit(1, 0, || Ok(file))?);
        Ok(())
    }

    #[test]
    fn failed_reservations_preserve_already_queued_closures_only() -> Result<()> {
        gst::init()?;
        let bus = gst::Bus::new();
        let buffers = Buffers {
            bus: bus.downgrade(),
            ..Default::default()
        };
        let close = || {
            gst::message::Element::new(gst::Structure::new_empty("splitmuxsink-fragment-closed"))
        };
        bus.post(close())?;
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| buffers.fail(false));
            }
        });
        bus.post(close())?;
        assert!(buffers.exhausted());
        // No polling until after both notifications and all refusals.
        let previous = bus.pop().unwrap();
        assert_eq!(previous.type_(), gst::MessageType::Element);
        assert!(buffers.accept(&previous));
        assert!(!buffers.cut_off());
        assert!(!buffers.accept(&bus.pop().unwrap()));
        assert!(!buffers.reserve_refused());
        let partial = bus.pop().unwrap();
        assert_eq!(partial.type_(), gst::MessageType::Element);
        assert!(!buffers.accept(&partial));
        assert!(bus.pop().is_none());

        // If there is no ordering guarantee, reject all further messages.
        let unavailable = Buffers::default();
        unavailable.fail(false);
        assert!(!unavailable.accept(&close()));
        Ok(())
    }

    #[test]
    fn splitmux_writes_are_charged_and_denied_before_a_partial_write() -> Result<()> {
        gst::init()?;
        let dir = tempfile::tempdir_in("/dev/shm")?;
        for reserve in [0, u64::MAX] {
            let pipe = gst::parse::launch(
                "videotestsrc num-buffers=8 ! video/x-raw,width=160,height=90,framerate=4/1 ! \
                 x264enc tune=zerolatency speed-preset=ultrafast key-int-max=2 ! h264parse ! \
                 splitmuxsink name=writer async-finalize=true muxer-factory=mp4mux max-size-time=1000000000",
            )?.downcast::<gst::Pipeline>().unwrap();
            let buffers = Buffers::install(
                &pipe.by_name("writer").unwrap(),
                "test".into(),
                dir.path().to_owned(),
                reserve,
            )?;
            pipe.set_state(gst::State::Playing)?;
            let result = pipe.bus().unwrap().timed_pop_filtered(
                gst::ClockTime::from_seconds(4),
                &[
                    gst::MessageType::Eos,
                    gst::MessageType::Error,
                    gst::MessageType::Application,
                ],
            );
            let done = result.context("synthetic mux stalled")?;
            assert_eq!(buffers.accept(&done), reserve == 0);
            assert_eq!(buffers.reserve_refused(), reserve != 0);
            pipe.set_state(gst::State::Null)?;
            let files = buffers.files.lock().unwrap();
            if reserve == 0 {
                assert!(!buffers.exhausted());
                assert_eq!(done.type_(), gst::MessageType::Eos);
                assert_eq!(files.len(), 2);
                for (file, _) in files.values() {
                    assert!(file.metadata()?.blocks() * 512 >= QUANTUM);
                    assert_eq!(
                        kestrel_wall::mp4::duration(file)?,
                        Some(Duration::from_secs(1))
                    );
                }
            } else {
                assert!(buffers.exhausted());
                assert!(!files.is_empty());
                for (file, _) in files.values() {
                    assert_eq!(file.metadata()?.len(), 0);
                }
            }
        }
        Ok(())
    }
}
