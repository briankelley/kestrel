//! Keep clip queries, filesystem access and publication checks off GTK and
//! independent of the thumbnail decoder. A slow archive must not block Leave.
use crate::model::{Archive, ArchiveIdentity, Camera, Clip, Event, Overview};
use crate::video::PlaybackFile;
use anyhow::Result;
use std::{
    cell::{OnceCell, RefCell},
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc, oneshot};

pub(super) struct Index {
    pub events: Vec<Event>,
    pub overview: Overview,
    identity: ArchiveIdentity,
    // Reuse the exact directory and database pinned by the scan. Only the
    // reader thread locks this, including when the UI is changing archives.
    archive: Arc<Mutex<Archive>>,
}

impl Index {
    pub fn new(mut archive: Archive) -> Self {
        Self {
            events: std::mem::take(&mut archive.events),
            overview: std::mem::take(&mut archive.overview),
            identity: archive.identity(),
            archive: Arc::new(Mutex::new(archive)),
        }
    }

    pub fn same_archive(&self, other: &Self) -> bool {
        self.identity == other.identity
    }
}

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
pub(super) struct Reader {
    jobs: RefCell<Option<mpsc::Sender<Job>>>,
    pending: RefCell<Option<glib::JoinHandle<()>>>,
    private_slots: OnceCell<Arc<tokio::sync::Semaphore>>,
}

impl Reader {
    fn spawn() -> std::io::Result<mpsc::Sender<Job>> {
        let (jobs, mut work) = mpsc::channel::<Job>(1);
        std::thread::Builder::new()
            .name("playback-reader".into())
            .spawn(move || {
                while let Some(job) = work.blocking_recv() {
                    job();
                }
            })?;
        Ok(jobs)
    }

    // Thread creation can fail transiently. Keep only a live worker so a
    // later selection can recover without closing the viewer.
    fn sender(
        &self,
        start: impl FnOnce() -> std::io::Result<mpsc::Sender<Job>>,
    ) -> Option<mpsc::Sender<Job>> {
        let mut jobs = self.jobs.borrow_mut();
        if jobs.as_ref().is_none_or(mpsc::Sender::is_closed) {
            *jobs = start().ok();
        }
        jobs.clone()
    }

    pub fn cancel(&self) {
        if let Some(task) = self.pending.take() {
            task.abort();
        }
    }

    /// Decoder allocation continues a completed read. Refresh, a new seek
    /// or leaving Review must also cancel this last stage of the request.
    pub fn await_decoder(&self, wait: glib::JoinHandle<()>) {
        self.pending.replace(Some(wait));
    }

    /// Only the latest selection or seek may update playback. Closing its
    /// reply also lets the worker skip obsolete jobs queued behind slow I/O.
    #[cfg(test)]
    pub fn request<T: Send + 'static>(
        &self,
        index: &Index,
        read: impl FnOnce(&Archive) -> Result<T> + Send + 'static,
        done: impl FnOnce(Option<T>) + 'static,
    ) {
        self.request_active(index, move |db, _| read(db), done);
    }

    /// A multi-camera lookup may still be holding the pinned archive when
    /// the user returns to the result list. Stop between rows and cameras.
    pub fn request_active<T: Send + 'static>(
        &self,
        index: &Index,
        read: impl FnOnce(&Archive, &dyn Fn() -> bool) -> Result<T> + Send + 'static,
        done: impl FnOnce(Option<T>) + 'static,
    ) {
        self.request_then(index, None, read, |value, _| Ok(value), done);
    }

    /// Timed operations can block in a checksum read or in decoder
    /// teardown. Never put either on the shared queue or hold its mutex.
    /// Keep the slot until teardown actually finishes, even after timeout.
    pub fn request_private<T: Send + 'static>(
        &self,
        index: &Index,
        cfg: &crate::model::Config,
        timeout: std::time::Duration,
        read: impl FnOnce(&Archive, &dyn Fn() -> bool) -> Result<T> + Send + 'static,
        done: impl FnOnce(Option<T>) + 'static,
    ) {
        self.request_private_timed(index, cfg, timeout, read, move |outcome| {
            done(outcome.ok().flatten());
        });
    }

    pub fn request_private_timed<T: Send + 'static>(
        &self,
        index: &Index,
        cfg: &crate::model::Config,
        timeout: std::time::Duration,
        read: impl FnOnce(&Archive, &dyn Fn() -> bool) -> Result<T> + Send + 'static,
        done: impl FnOnce(Result<Option<T>, glib::FutureWithTimeoutError>) + 'static,
    ) {
        self.cancel();
        let identity = index.identity;
        let mut cfg = cfg.clone();
        cfg.username.clear();
        cfg.password.clear();
        cfg.camera.clear();
        let slots = self
            .private_slots
            .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(2)))
            .clone();
        let task = glib::MainContext::ref_thread_default().spawn_local(async move {
            let wait = async move {
                let slot = slots.try_acquire_owned().ok()?;
                let (reply, result) = oneshot::channel();
                let interest = Arc::new(());
                let pending = Arc::downgrade(&interest);
                std::thread::Builder::new()
                    .name("private-archive".into())
                    .spawn(move || {
                        let _slot = slot;
                        let active = || !reply.is_closed();
                        if !active() {
                            return;
                        }
                        let Ok(mut db) = identity.reopen_desktop(&cfg) else {
                            return;
                        };
                        if !active() {
                            return;
                        }
                        let value = db.desktop_read(
                            move || pending.strong_count() == 0,
                            |db| read(db, &active),
                        );
                        if active() {
                            let _ = reply.send(value.ok());
                        }
                    })
                    .ok()?;
                let value = result.await.ok().flatten();
                drop(interest);
                value
            };
            let started = std::time::Instant::now();
            let result = glib::future_with_timeout(timeout, wait).await;
            // A decoder with its own deadline can report failure just
            // before GTK dispatches the timeout source.
            done(match result {
                Ok(None) if started.elapsed() >= timeout => Err(glib::FutureWithTimeoutError),
                other => other,
            });
        });
        self.pending.replace(Some(task));
    }

    /// Verify against the pinned index, then release it before CPU work.
    pub fn request_then<T: Send + 'static, U: Send + 'static>(
        &self,
        index: &Index,
        timeout: Option<std::time::Duration>,
        read: impl FnOnce(&Archive, &dyn Fn() -> bool) -> Result<T> + Send + 'static,
        process: impl FnOnce(T, &dyn Fn() -> bool) -> Result<U> + Send + 'static,
        done: impl FnOnce(Option<U>) + 'static,
    ) {
        self.cancel();
        let archive = index.archive.clone();
        let (reply, result) = oneshot::channel();
        // SQLite needs a 'static progress callback. Its weak reference
        // expires as soon as the waiting task times out or is dismissed.
        let interest = Arc::new(());
        let pending = Arc::downgrade(&interest);
        let job = Box::new(move || {
            let active = || !reply.is_closed();
            if !active() {
                return;
            }
            let value = {
                let Ok(mut db) = archive.lock() else {
                    return;
                };
                if !active() {
                    return;
                }
                db.desktop_read(move || pending.strong_count() == 0, |db| read(db, &active))
                    .ok()
            };
            if active() {
                let result = value.and_then(|value| process(value, &active).ok());
                let _ = reply.send(result);
            }
        });
        let jobs = self.sender(Self::spawn);
        let task = glib::MainContext::ref_thread_default().spawn_local(async move {
            let wait = async move {
                let _interest = interest;
                jobs?.send(job).await.ok()?;
                result.await.ok().flatten()
            };
            let value = match timeout {
                Some(limit) => glib::future_with_timeout(limit, wait).await.ok().flatten(),
                None => wait.await,
            };
            done(value);
        });
        self.pending.replace(Some(task));
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(super) struct Selection {
    pub event: Event,
    pub clips: Vec<Clip>,
    pub index: usize,
    pub offset: f64,
    pub file: Option<PlaybackFile>,
}

impl Selection {
    pub fn window(
        archive: &Archive,
        cam: &Camera,
        event: Event,
        at: f64,
        backwards: bool,
        advancing: bool,
    ) -> Result<Self> {
        let clips = archive.motion_window(cam, &event, at)?;
        let (index, offset) = super::seek_target(
            clips.iter().map(|clip| (clip.start, clip.end)),
            at,
            backwards,
        )
        .ok_or_else(|| anyhow::anyhow!("No clips left in the window"))?;
        let clip = &clips[index];
        anyhow::ensure!(!advancing || clip.end > at, "No later recording available");
        let file = Some(PlaybackFile::inspect(archive.open_clip(clip)?)?);
        Ok(Self {
            event,
            clips,
            index,
            offset,
            file,
        })
    }

    pub fn read(
        archive: &Archive,
        cam: &Camera,
        event: Event,
        footage: bool,
        native: bool,
        refresh: bool,
        matching_time: Option<i64>,
    ) -> Result<Self> {
        let clips = if footage {
            archive.group(cam, &event)
        } else if native {
            // Motion segments already include pre-roll and tail footage.
            archive.motion_window(
                cam,
                &event,
                matching_time.map_or(event.exact_start, |s| s as f64),
            )
        } else {
            archive.clips(
                cam,
                event.start.saturating_sub(5),
                event
                    .end
                    .max(event.start.saturating_add(5))
                    .saturating_add(5),
            )
        }?;
        // Ordinary events include a short lead-in. If the event crosses
        // into a requested day/hour start there or at the first later frame.
        let desired = matching_time.unwrap_or_else(|| {
            if footage {
                event.start
            } else {
                event.start.saturating_sub(3)
            }
        }) as f64;
        let (index, offset) =
            super::seek_target(clips.iter().map(|c| (c.start, c.end)), desired, false)
                .unwrap_or((0, 0.));
        let first = clips.get(index);
        // Ordinary scrubbing can clamp to the last picture. An explicit
        // date/hour match cannot start before its lower bound.
        anyhow::ensure!(
            // During a native refresh this time centers the query, not
            // a filter. A successful empty read means retention won.
            (refresh && native && !footage)
                || matching_time.is_none()
                || first.is_some_and(|clip| clip.end > desired),
            "No recording reaches the requested time"
        );
        // A refresh reconciles against the playhead when the reply arrives.
        let file = first
            .filter(|_| !refresh)
            .and_then(|clip| archive.open_clip(clip).and_then(PlaybackFile::inspect).ok());
        Ok(Self {
            event,
            clips,
            index,
            offset,
            file,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Config;
    use std::{
        fs,
        path::Path,
        rc::Rc,
        sync::mpsc::sync_channel,
        time::{Duration, Instant},
    };

    fn fixture(root: &Path) -> Result<Config> {
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.recordings = Some(root.to_owned());
        cfg.archive_db = Some(root.join("index.db"));
        rusqlite::Connection::open(root.join("index.db"))?.execute_batch(
            "CREATE TABLE event(id,camera,label,start_time,end_time);
             INSERT INTO event VALUES ('a','gate','person',18,20);
             CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES ('gate','first.mp4',10,14),('gate','next.mp4',14,25);",
        )?;
        fs::write(root.join("first.mp4"), b"first")?;
        fs::write(root.join("next.mp4"), b"second")?;
        Ok(cfg)
    }

    #[test]
    fn a_week_of_motion_opens_in_small_windows_without_changing_event_bounds() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = fixture(temp.path())?;
        cfg.store = cfg.recordings.clone();
        let db = rusqlite::Connection::open(temp.path().join("index.db"))?;
        db.execute_batch(
            "DELETE FROM recordings;
          WITH RECURSIVE segment(t) AS (VALUES(0) UNION ALL SELECT t+10 FROM segment WHERE t<604790)
          INSERT INTO recordings SELECT 'gate','first.mp4',t,t+10 FROM segment;
          CREATE TABLE motion_events(camera,start_time,end_time);
          INSERT INTO motion_events VALUES('gate',0,604800);",
        )?;
        let archive = Archive::motion(&cfg)?;
        let event = archive.events[0].clone();
        let cam = &cfg.camera[0];
        let first = Selection::read(&archive, cam, event.clone(), false, true, false, None)?;
        assert_eq!(first.clips.len(), 60);
        assert_eq!(first.event.exact_end, 604800.);
        let next = Selection::window(&archive, cam, event.clone(), 600., false, true)?;
        assert_eq!(next.clips[next.index].start, 600.);
        let late = Selection::window(&archive, cam, event.clone(), 604799.25, false, false)?;
        assert_eq!(late.clips.len(), 60);
        assert_eq!(late.clips[late.index].start, 604790.);
        assert_eq!(late.offset, 9.25);
        assert!(Selection::window(&archive, cam, event.clone(), 604800., false, true).is_err());
        db.execute_batch(
            "WITH RECURSIVE extra(t) AS (VALUES(1) UNION ALL SELECT t+1 FROM extra WHERE t<513)
           INSERT INTO recordings SELECT 'gate','first.mp4',0,10 FROM extra;",
        )?;
        assert!(archive.motion_window(cam, &event, 0.).is_err());
        db.execute("DELETE FROM recordings", [])?;
        let read = |refresh| {
            Selection::read(
                &archive,
                cam,
                event.clone(),
                false,
                true,
                refresh,
                Some(350),
            )
        };
        assert!(read(false).is_err());
        assert!(read(true)?.clips.is_empty());
        Ok(())
    }

    #[test]
    fn selecting_opens_preroll_from_the_scanned_directory_refresh_only_reads_clips() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("archive");
        fs::create_dir(&root)?;
        let cfg = fixture(&root)?;
        let archive = Archive::open(&cfg)?;
        let event = &archive.events[0];
        fs::rename(&root, temp.path().join("previous"))?;
        fs::create_dir(&root)?;
        fixture(&root)?;
        fs::write(root.join("next.mp4"), b"replacement")?;
        let read = |refresh| {
            Selection::read(
                &archive,
                &cfg.camera[0],
                event.clone(),
                false,
                false,
                refresh,
                None,
            )
        };
        let selected = read(false)?;
        assert_eq!(selected.clips.len(), 2);
        assert_eq!((selected.index, selected.offset), (1, 1.));
        assert_eq!(selected.file.unwrap().file().metadata()?.len(), 6);
        let filtered = Selection::read(
            &archive,
            &cfg.camera[0],
            event.clone(),
            false,
            false,
            false,
            Some(20),
        )?;
        assert_eq!((filtered.index, filtered.offset), (1, 6.));
        for at in [25, 26] {
            assert!(Selection::read(
                &archive,
                &cfg.camera[0],
                event.clone(),
                false,
                false,
                false,
                Some(at),
            )
            .is_err());
        }
        let refreshed = read(true)?;
        assert_eq!(refreshed.clips.len(), 2);
        assert!(refreshed.file.is_none());
        let index = Index::new(archive);
        assert!(!index.same_archive(&Index::new(Archive::open(&cfg)?)));
        Ok(())
    }

    #[test]
    fn refresh_supersedes_the_decoder_wait_before_it_can_cancel_the_new_read() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cfg = fixture(temp.path())?;
        let index = Index::new(Archive::open(&cfg)?);
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| -> Result<()> {
            let reader = Rc::new(Reader::default());
            let previous = Rc::downgrade(&reader);
            let (timeout, stale) = oneshot::channel();
            // The old timeout is runnable on GTK's next dispatch. As in
            // Review::blank, it would cancel the new reader if left armed.
            reader.await_decoder(ctx.spawn_local(async move {
                previous.upgrade().unwrap().cancel();
                let _ = timeout.send(());
            }));
            let (send, refresh) = oneshot::channel();
            reader.request(
                &index,
                |_| Ok(42),
                move |result| {
                    let _ = send.send(result);
                },
            );
            assert_eq!(ctx.block_on(refresh)?, Some(42));
            assert!(ctx.block_on(stale).is_err());
            Ok(())
        })?
    }

    #[test]
    fn unsupported_replay_is_distinct_from_a_timeout() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cfg = fixture(temp.path())?;
        let index = Index::new(Archive::open(&cfg)?);
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| -> Result<()> {
            let reader = Reader::default();
            let (tx, rx) = oneshot::channel();
            reader.request_private_timed(
                &index,
                &cfg,
                Duration::from_secs(1),
                |_, _| anyhow::bail!("Unsupported recording"),
                move |result: Result<Option<i32>, _>| {
                    let _ = tx.send(result);
                },
            );
            assert_eq!(ctx.block_on(rx)?, Ok(None));
            Ok(())
        })?
    }

    #[test]
    fn stalled_private_reads_cannot_hold_the_shared_index_or_block_the_next_job() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cfg = fixture(temp.path())?;
        let index = Index::new(Archive::open(&cfg)?);
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| -> Result<()> {
            let reader = Reader::default();
            let (started, running) = sync_channel(1);
            let (release, wait) = sync_channel(1);
            let (tx, rx) = oneshot::channel();
            reader.request_private_timed(
                &index,
                &cfg,
                Duration::from_millis(120),
                move |_, active| {
                    started.send(())?;
                    wait.recv_timeout(Duration::from_secs(3))?;
                    assert!(!active());
                    Ok(0)
                },
                move |result| {
                    let _ = tx.send(result);
                },
            );
            ctx.iteration(false);
            running.recv_timeout(Duration::from_secs(2))?;
            assert!(index.archive.try_lock().is_ok());
            assert_eq!(ctx.block_on(rx)?, Err(glib::FutureWithTimeoutError));
            let (tx, rx) = oneshot::channel();
            reader.request_private(
                &index,
                &cfg,
                Duration::from_secs(1),
                |_, _| Ok(42),
                move |result| {
                    let _ = tx.send(result);
                },
            );
            assert_eq!(ctx.block_on(rx)?, Some(42));
            release.send(())?;
            fs::rename(temp.path().join("index.db"), temp.path().join("old.db"))?;
            fixture(temp.path())?;
            assert!(index.identity.reopen_desktop(&cfg).is_err());
            Ok(())
        })?
    }

    #[test]
    fn reader_retries_after_startup_failure_or_worker_exit() {
        let reader = Reader::default();
        assert!(reader
            .sender(|| Err(std::io::ErrorKind::WouldBlock.into()))
            .is_none());
        let (sender, receiver) = mpsc::channel(1);
        let original = reader.sender(|| Ok(sender)).unwrap();
        let reused = reader.sender(|| panic!("Worker already running")).unwrap();
        assert!(reused.same_channel(&original));
        drop(receiver);
        let recovered = reader.sender(Reader::spawn).unwrap();
        assert!(!recovered.is_closed() && !recovered.same_channel(&original));
    }

    #[test]
    fn a_stalled_decoder_releases_the_index_and_cannot_delay_the_timeout() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let index = Index::new(Archive::open(&fixture(temp.path())?)?);
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| -> Result<()> {
            let reader = Reader::default();
            let (started, running) = sync_channel(1);
            let (release, wait) = sync_channel(1);
            let (finished, observed) = sync_channel(1);
            let (tx, rx) = oneshot::channel();
            reader.request_then(
                &index,
                Some(Duration::from_millis(100)),
                |_, _| Ok(1),
                move |value, active| {
                    started.send(())?;
                    wait.recv_timeout(Duration::from_secs(3))?;
                    finished.send(active())?;
                    Ok(value)
                },
                move |result| {
                    let _ = tx.send(result);
                },
            );
            ctx.iteration(false);
            running.recv_timeout(Duration::from_secs(2))?;
            assert!(index.archive.try_lock().is_ok());
            assert_eq!(ctx.block_on(rx)?, None);
            release.send(())?;
            assert!(!observed.recv_timeout(Duration::from_secs(2))?);
            Ok(())
        })?
    }

    #[test]
    fn blocked_reader_only_delivers_the_latest_request() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let index = Index::new(Archive::open(&fixture(temp.path())?)?);
        let context = glib::MainContext::new();
        context.with_thread_default(|| -> Result<()> {
            let reader = Reader::default();
            let (started, running) = sync_channel(1);
            let (release, wait) = sync_channel(1);
            let (activity, observed) = sync_channel(1);
            let (ran, jobs) = sync_channel(3);
            let replies = Rc::new(RefCell::new(Vec::new()));
            let record = || {
                let replies = replies.clone();
                move |result| replies.borrow_mut().push(result)
            };
            reader.request_active(
                &index,
                move |_, active| {
                    let before = active();
                    started.send(())?;
                    wait.recv_timeout(Duration::from_secs(3))?;
                    activity.send((before, active()))?;
                    Ok(1)
                },
                record(),
            );
            context.iteration(false);
            running.recv_timeout(Duration::from_secs(2))?;
            for i in 2..=4 {
                let ran = ran.clone();
                reader.request(
                    &index,
                    move |_| {
                        ran.send(i)?;
                        Ok(i)
                    },
                    record(),
                );
                context.iteration(false);
                if i == 3 {
                    reader.cancel();
                }
            }
            release.send(())?;
            let deadline = Instant::now() + Duration::from_secs(3);
            while replies.borrow().is_empty() {
                assert!(
                    Instant::now() < deadline,
                    "Reader did not deliver the final request"
                );
                context.iteration(false);
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(replies.take(), [Some(4)]);
            assert_eq!(observed.try_recv()?, (true, false));
            assert_eq!(jobs.try_iter().collect::<Vec<_>>(), [4]);
            Ok(())
        })?
    }
}
