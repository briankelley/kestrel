//! Keep clip queries, filesystem access and publication checks off GTK and
//! independent of the thumbnail decoder. A slow archive must not block Leave.
use crate::model::{Archive, ArchiveIdentity, Camera, Clip, Event};
use anyhow::Result;
use std::{
    cell::RefCell,
    fs::File,
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc, oneshot};

pub(super) struct Index {
    pub events: Vec<Event>,
    identity: ArchiveIdentity,
    // Reuse the exact directory and database pinned by the scan. Only the
    // reader thread locks this, including when the UI is changing archives.
    archive: Arc<Mutex<Archive>>,
}

impl Index {
    pub fn new(mut archive: Archive) -> Self {
        Self {
            events: std::mem::take(&mut archive.events),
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

    /// Only the latest selection or seek may update playback. Closing its
    /// reply also lets the worker skip obsolete jobs queued behind slow I/O.
    pub fn request<T: Send + 'static>(
        &self,
        index: &Index,
        read: impl FnOnce(&Archive) -> Result<T> + Send + 'static,
        done: impl FnOnce(Option<T>) + 'static,
    ) {
        self.cancel();
        let archive = index.archive.clone();
        let (reply, result) = oneshot::channel();
        let job = Box::new(move || {
            if !reply.is_closed() {
                if let Ok(db) = archive.lock() {
                    let _ = reply.send(read(&db).ok());
                }
            }
        });
        let jobs = self.sender(Self::spawn);
        let task = glib::MainContext::ref_thread_default().spawn_local(async move {
            let Some(jobs) = jobs else { return done(None) };
            if jobs.send(job).await.is_err() {
                done(None);
            } else {
                done(result.await.ok().flatten());
            }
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
    pub file: Option<File>,
}

impl Selection {
    pub fn read(
        archive: &Archive,
        cam: &Camera,
        event: Event,
        footage: bool,
        native: bool,
        refresh: bool,
    ) -> Result<Self> {
        let clips = if footage {
            archive.group(cam, &event)
        } else if native {
            // Motion segments already include pre-roll and tail footage.
            archive.event_tail(cam, &event, i64::MAX)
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
        let desired = if footage {
            event.start
        } else {
            event.start.saturating_sub(3)
        } as f64;
        let index = clips.iter().position(|c| c.end > desired).unwrap_or(0);
        let first = clips.get(index);
        let offset = first.map_or(0., |clip| (desired - clip.start).max(0.));
        // A refresh reconciles against the playhead when the reply arrives.
        let file = first
            .filter(|_| !refresh)
            .and_then(|clip| archive.open_clip(clip).ok());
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
            )
        };
        let selected = read(false)?;
        assert_eq!(selected.clips.len(), 2);
        assert_eq!((selected.index, selected.offset), (1, 1.));
        assert_eq!(selected.file.unwrap().metadata()?.len(), 6);
        let refreshed = read(true)?;
        assert_eq!(refreshed.clips.len(), 2);
        assert!(refreshed.file.is_none());
        let index = Index::new(archive);
        assert!(!index.same_archive(&Index::new(Archive::open(&cfg)?)));
        Ok(())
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
    fn blocked_reader_only_delivers_the_latest_request() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let index = Index::new(Archive::open(&fixture(temp.path())?)?);
        let context = glib::MainContext::new();
        context.with_thread_default(|| -> Result<()> {
            let reader = Reader::default();
            let (started, running) = sync_channel(1);
            let (release, wait) = sync_channel(1);
            let (ran, jobs) = sync_channel(3);
            let replies = Rc::new(RefCell::new(Vec::new()));
            let record = || {
                let replies = replies.clone();
                move |result| replies.borrow_mut().push(result)
            };
            reader.request(
                &index,
                move |_| {
                    started.send(())?;
                    wait.recv_timeout(Duration::from_secs(3))?;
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
            assert_eq!(jobs.try_iter().collect::<Vec<_>>(), [4]);
            Ok(())
        })?
    }
}
