//! Keep clip queries, filesystem access and publication checks off GTK and
//! independent of the thumbnail decoder. A slow archive must not block Leave.
use crate::model::{Archive, ArchiveIdentity, BookmarkSource, Camera, Clip, Event, Overview};
use crate::video::PlaybackFile;
use anyhow::Result;
use std::{
    cell::{OnceCell, RefCell},
    sync::Arc,
};
use tokio::sync::oneshot;

pub(super) struct Index {
    pub events: Vec<Event>,
    pub overview: Overview,
    pub identity: ArchiveIdentity,
    pub bookmark: Option<BookmarkSource>,
    // Retain the original directory and catalog while private readers
    // reopen and verify their identities, preventing inode reuse.
    _pin: Archive,
}

impl Index {
    pub fn new(mut archive: Archive) -> Self {
        Self {
            events: std::mem::take(&mut archive.events),
            overview: std::mem::take(&mut archive.overview),
            identity: archive.identity(),
            // Native scans build this index on the reader worker. A failed
            // notebook read must not stop playback or grant fresh edits.
            bookmark: archive.bookmark_source().ok(),
            _pin: archive,
        }
    }

    pub fn displayed_time(&self, index: usize) -> Option<i64> {
        let event = self.events.get(index)?;
        Some(
            self.overview
                .seek
                .get(index)
                .copied()
                .flatten()
                .unwrap_or(event.start),
        )
    }

    pub fn same_archive(&self, other: &Self) -> bool {
        self.identity == other.identity
    }
}

#[derive(Default)]
pub(super) struct Reader {
    pending: RefCell<Option<glib::JoinHandle<()>>>,
    private_slots: OnceCell<Arc<tokio::sync::Semaphore>>,
    #[cfg(test)]
    published: RefCell<Option<std::sync::mpsc::SyncSender<bool>>>,
}

impl Reader {
    // A timeout or cancellation can complete the GTK task while its worker
    // still holds the reply waker for the test's private context.
    #[cfg(test)]
    pub(super) fn watch_publication(&self) -> std::sync::mpsc::Receiver<bool> {
        let (signal, sent) = std::sync::mpsc::sync_channel(1);
        self.published.replace(Some(signal));
        sent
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

    /// Each reader has two slots. A dismissed operation can still be
    /// blocked on disk or in decoder teardown, leaving one slot for retry.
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
        self.request_bound(index, cfg, timeout, None, read, done);
    }

    /// Only a proven identity mismatch uses the supplied stale result.
    /// A timeout or failed disk read can succeed on retry.
    pub fn request_bound<T: Send + 'static>(
        &self,
        index: &Index,
        cfg: &crate::model::Config,
        timeout: std::time::Duration,
        stale: Option<T>,
        read: impl FnOnce(&Archive, &dyn Fn() -> bool) -> Result<T> + Send + 'static,
        done: impl FnOnce(Result<Option<T>, glib::FutureWithTimeoutError>) + 'static,
    ) {
        self.cancel();
        let identity = index.identity;
        let mut cfg = cfg.clone();
        cfg.username.clear();
        cfg.password.clear();
        // An imported catalog may equate two distinct profile IDs. Keep
        // every ID so a private reader applies the same scope as the list.
        for camera in &mut cfg.camera {
            camera.name = String::new();
            camera.url = String::new();
        }
        let slots = self
            .private_slots
            .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(2)))
            .clone();
        let deadline = std::time::Instant::now() + timeout;
        #[cfg(test)]
        let published = self.published.take();
        let task = glib::MainContext::ref_thread_default().spawn_local(async move {
            let wait = async move {
                let slot = slots.try_acquire_owned().ok()?;
                let (reply, result) = oneshot::channel();
                let interest = Arc::new(());
                let pending = Arc::downgrade(&interest);
                std::thread::Builder::new()
                    .name("private-archive".into())
                    .spawn(move || {
                        let active = || !reply.is_closed() && std::time::Instant::now() < deadline;
                        if !active() {
                            return;
                        }
                        let value = identity.reopen_desktop(&cfg).and_then(|mut db| {
                            anyhow::ensure!(active(), "Read canceled");
                            db.desktop_read(
                                move || {
                                    pending.strong_count() == 0
                                        || std::time::Instant::now() >= deadline
                                },
                                |db| read(db, &active),
                            )
                        });
                        let value = match value {
                            Ok(value) => Some(value),
                            Err(error)
                                if error.downcast_ref()
                                    == Some(&crate::model::LookupFailure::ArchiveChanged) =>
                            {
                                stale
                            }
                            Err(_) => None,
                        };
                        drop(slot);
                        // GTK may not poll until both the reply and timer
                        // are ready. Stamp completion on the worker.
                        let finished = std::time::Instant::now();
                        let _ = reply.send((finished, value));
                        #[cfg(test)]
                        if let Some(published) = published {
                            let _ = published.send(finished < deadline);
                        }
                    })
                    .ok()?;
                let value = result.await.ok();
                drop(interest);
                value
            };
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            done(match glib::future_with_timeout(remaining, wait).await {
                Ok(Some((finished, value))) if finished < deadline => Ok(value),
                Ok(None) if std::time::Instant::now() < deadline => Ok(None),
                _ => Err(glib::FutureWithTimeoutError),
            });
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

// A catalog match is provisional until the content seal verifies. Preserve
// the preferred clip on success and try only alternatives at that instant.
fn open_at(
    archive: &Archive,
    clips: &[Clip],
    preferred: (usize, f64),
) -> Option<(usize, f64, PlaybackFile)> {
    let (i, offset) = preferred;
    let first = clips.get(i)?;
    if let Ok(file) = archive.open_clip(first).map(PlaybackFile::inspect) {
        return Some((i, offset, file));
    }
    // Translate the actual seek destination, including the first picture
    // after a gap. Keep subsecond precision near epoch-scale timestamps.
    clips.iter().enumerate().find_map(|(j, clip)| {
        let t = (first.start - clip.start) + offset;
        if j == i || !(0.0..clip.end - clip.start).contains(&t) {
            return None;
        }
        archive
            .open_clip(clip)
            .map(PlaybackFile::inspect)
            .ok()
            .map(|file| (j, t, file))
    })
}

// Retention may retire a clip between discovery and this final open.
// Only an unfiltered first visit may advance across a gap. Reuse the
// bounded window so cancellation and the original scan budget still apply.
fn open_initial(archive: &Archive, clips: &[Clip]) -> Option<(usize, f64, PlaybackFile)> {
    clips.iter().enumerate().find_map(|(index, clip)| {
        archive
            .open_clip(clip)
            .map(PlaybackFile::inspect)
            .ok()
            .map(|file| (index, 0., file))
    })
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
        let clips = if advancing && !backwards {
            archive.advancing_motion_window(cam, &event, at)?
        } else {
            archive.motion_window(cam, &event, at)?
        };
        let (index, offset) = super::seek_target(
            clips.iter().map(|clip| (clip.start, clip.end)),
            at,
            backwards,
        )
        .ok_or_else(|| anyhow::anyhow!("No clips left in the window"))?;
        let clip = &clips[index];
        anyhow::ensure!(!advancing || clip.end > at, "No later recording available");
        let (index, offset, file) = open_at(archive, &clips, (index, offset))
            .or_else(|| {
                // Only automatic playback can skip unverified footage.
                // Explicit seeks stay at their selected instant.
                if !advancing {
                    return None;
                }
                clips.iter().enumerate().find_map(|(i, candidate)| {
                    if candidate.start - clip.start <= offset {
                        return None;
                    }
                    archive
                        .open_clip(candidate)
                        .map(PlaybackFile::inspect)
                        .ok()
                        .map(|file| (i, 0., file))
                })
            })
            .ok_or_else(|| anyhow::anyhow!("No verified clip at this time"))?;
        Ok(Self {
            event,
            clips,
            index,
            offset,
            file: Some(file),
        })
    }

    pub fn read(
        archive: &Archive,
        cam: &Camera,
        event: Event,
        footage: bool,
        native: bool,
        refresh: bool,
        matching_time: Option<std::ops::Range<i64>>,
    ) -> Result<Self> {
        let initial = !footage && native && !refresh && matching_time.is_none();
        let mut clips = if footage {
            archive.group(cam, &event)
        } else if initial {
            archive.initial_motion_window(cam, &event)
        } else if native {
            // Motion segments already include pre-roll and tail footage.
            archive.motion_window(
                cam,
                &event,
                matching_time
                    .as_ref()
                    .map_or(event.exact_start, |r| event.exact_start.max(r.start as f64)),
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
        let lead = if footage {
            event.start
        } else {
            event.start.saturating_sub(3)
        };
        let desired = matching_time.as_ref().map_or(lead, |r| lead.max(r.start)) as f64;
        let (mut index, mut offset) =
            super::seek_target(clips.iter().map(|c| (c.start, c.end)), desired, false)
                .unwrap_or((0, 0.));
        // Ordinary scrubbing can clamp across gaps, but an automatic
        // selection must land within the chosen local date and hour.
        if let Some(range) = matching_time.filter(|_| !(refresh && native && !footage)) {
            anyhow::ensure!(
                clips.get(index).is_some_and(|clip| clip.end > desired),
                "No recording reaches the requested time"
            );
            if desired >= range.end as f64 || clips[index].start >= range.end as f64 {
                clips.clear();
            }
        }
        // A refresh reconciles against the playhead when the reply arrives.
        let mut file = None;
        if !refresh {
            let opened = if initial {
                open_initial(archive, &clips)
            } else {
                open_at(archive, &clips, (index, offset))
            };
            if let Some((i, t, opened)) = opened {
                index = i;
                offset = t;
                file = Some(opened);
            }
        }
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
    use std::fs::File;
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
        // A full window retains its playable prefix. It must not change
        // the event bounds or turn an exhausted row budget into cancellation.
        let crowded = Selection::read(&archive, cam, event.clone(), false, true, false, None)?;
        assert_eq!(crowded.clips.len(), 512);
        assert!(crowded.file.is_some());
        assert_eq!(crowded.clips[crowded.index].start, 0.);
        assert_eq!(crowded.event.exact_end, 604800.);
        assert!(Selection::window(&archive, cam, event.clone(), 150., false, false).is_err());
        db.execute("DELETE FROM recordings", [])?;
        let read = |refresh| {
            Selection::read(
                &archive,
                cam,
                event.clone(),
                false,
                true,
                refresh,
                Some(350..360),
            )
        };
        assert!(read(false).is_err());
        assert!(read(true)?.clips.is_empty());
        Ok(())
    }

    #[test]
    fn automatic_advance_crosses_a_gap_beyond_the_next_window() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = fixture(temp.path())?;
        cfg.store = cfg.recordings.clone();
        let db = rusqlite::Connection::open(temp.path().join("index.db"))?;
        db.execute_batch(
            "DELETE FROM recordings;
             INSERT INTO recordings VALUES ('gate','first.mp4',590,600);
             WITH RECURSIVE segment(t) AS (VALUES(600) UNION ALL SELECT t+10 FROM segment WHERE t<990)
             INSERT INTO recordings SELECT 'gate','missing.mp4',t,t+10 FROM segment;
             INSERT INTO recordings VALUES ('gate','next.mp4',1000,1010);
             CREATE TABLE motion_events(camera,start_time,end_time);
             INSERT INTO motion_events VALUES('gate',0,1500);",
        )?;
        let mut archive = Archive::motion(&cfg)?;
        let cam = &cfg.camera[0];
        let event = archive.events[0].clone();
        let advance = |db: &Archive| Selection::window(db, cam, event.clone(), 600., false, true);
        let next = advance(&archive)?;
        assert!(next.file.is_some());
        assert_eq!((next.clips[next.index].start, next.offset), (1000., 0.));
        assert_eq!(next.event.exact_end, 1500.);
        // Explicit seeks and refreshes must still stay within their window.
        assert!(archive
            .motion_window(cam, &event, 600.)?
            .iter()
            .all(|clip| clip.end <= 600.));
        assert!(archive.desktop_read(|| true, advance).is_err());
        db.execute_batch(
            "WITH RECURSIVE extra(t) AS (VALUES(1) UNION ALL SELECT t+1 FROM extra WHERE t<512)
             INSERT INTO recordings SELECT 'gate','missing.mp4',950,960 FROM extra;",
        )?;
        assert!(advance(&archive).is_err());
        Ok(())
    }

    #[test]
    fn initial_motion_playback_can_reach_a_later_window() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = fixture(temp.path())?;
        cfg.store = cfg.recordings.clone();
        let db = rusqlite::Connection::open(temp.path().join("index.db"))?;
        db.execute_batch(
            "DELETE FROM recordings;
             WITH RECURSIVE segment(t) AS (VALUES(100) UNION ALL SELECT t+10 FROM segment WHERE t<690)
             INSERT INTO recordings SELECT 'gate','missing.mp4',t,t+10 FROM segment;
             INSERT INTO recordings VALUES ('gate','first.mp4',700,710);
             CREATE TABLE motion_events(camera,start_time,end_time);
             INSERT INTO motion_events VALUES('gate',100,710);",
        )?;
        let mut archive = Archive::motion(&cfg)?;
        let cam = &cfg.camera[0];
        let event = archive.events[0].clone();
        let open = |db: &Archive, range| {
            Selection::read(db, cam, event.clone(), false, true, false, range)
        };
        let first = open(&archive, None)?;
        assert!(first.file.is_some());
        assert_eq!(first.clips[first.index].start, 700.);
        assert_eq!(
            (first.event.exact_start, first.event.exact_end),
            (100., 710.)
        );
        assert!(open(&archive, Some(100..700)).is_err());
        assert!(archive.motion_window(cam, &event, 100.)?.is_empty());
        assert!(archive.desktop_read(|| true, |db| open(db, None)).is_err());
        db.execute_batch(
            "UPDATE recordings SET start_time=701 WHERE path='first.mp4';
             WITH RECURSIVE many(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM many WHERE i<512)
             INSERT INTO recordings SELECT 'gate','missing.mp4',700,701 FROM many;",
        )?;
        assert!(open(&archive, None)?.file.is_none());
        db.execute("DELETE FROM recordings WHERE start_time=700", [])?;
        assert_eq!(open(&archive, None)?.clips[0].start, 701.);
        Ok(())
    }

    #[test]
    fn initial_open_can_advance_past_a_retirement_after_discovery() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = fixture(temp.path())?;
        cfg.store = cfg.recordings.clone();
        let db = rusqlite::Connection::open(temp.path().join("index.db"))?;
        db.execute_batch(
            "DELETE FROM recordings;
             INSERT INTO recordings VALUES ('gate','first.mp4',700,710), ('gate','next.mp4',710,720);
             CREATE TABLE motion_events(camera,start_time,end_time);
             INSERT INTO motion_events VALUES('gate',100,720);",
        )?;
        let archive = Archive::motion(&cfg)?;
        let clips = archive.initial_motion_window(&cfg.camera[0], &archive.events[0])?;
        assert_eq!(clips.len(), 2);
        db.execute("DELETE FROM recordings WHERE start_time=700", [])?;
        assert!(open_at(&archive, &clips, (0, 0.)).is_none());
        let transition = |cut| {
            super::super::open_transition(
                (0, 0.),
                cut,
                clips.iter().map(|clip| (clip.start, clip.end)),
                |i| Ok(archive.open_clip(&clips[i]).ok()),
            )
        };
        assert!(transition(None).is_err());
        let super::super::Transition::Open(index, offset, file) = transition(Some(700.))? else {
            anyhow::bail!("A playable segment remains in the loaded window");
        };
        assert_eq!((index, offset), (1, 0.));
        assert_eq!(std::io::read_to_string(file)?, "second");
        let (index, offset, file) = open_initial(&archive, &clips).unwrap();
        assert_eq!((index, offset), (1, 0.));
        assert_eq!(std::io::read_to_string(file.file())?, "second");
        Ok(())
    }

    #[test]
    fn imported_selection_does_not_escape_the_filtered_hour() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cfg = fixture(temp.path())?;
        let db = rusqlite::Connection::open(temp.path().join("index.db"))?;
        db.execute_batch(
            "UPDATE event SET start_time=3590,end_time=7200;
            DELETE FROM recordings;
            INSERT INTO recordings VALUES ('gate','next.mp4',7200,7210);",
        )?;
        let archive = Archive::open(&cfg)?;
        let read = || {
            Selection::read(
                &archive,
                &cfg.camera[0],
                archive.events[0].clone(),
                false,
                false,
                false,
                Some(3600..7200),
            )
        };
        let absent = read()?;
        assert!(absent.clips.is_empty() && absent.file.is_none());
        db.execute_batch("INSERT INTO recordings VALUES ('gate','first.mp4',7199.75,7200.5);")?;
        let later = read()?;
        assert_eq!(later.clips[later.index].start, 7199.75);
        assert_eq!(later.offset, 0.);
        assert!(later.file.is_some());
        Ok(())
    }

    #[test]
    fn a_failed_content_seal_can_only_fall_back_to_a_verified_overlap() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let temp = tempfile::tempdir()?;
        let mut cfg = fixture(temp.path())?;
        cfg.store = Some(temp.path().to_owned());
        let db = rusqlite::Connection::open(temp.path().join("index.db"))?;
        db.execute_batch("DELETE FROM recordings;
            CREATE TABLE motion_clips(path PRIMARY KEY,camera,start_time,end_time,bytes,inode,modified,state);")?;
        for (name, start, end) in [("first.mp4", 10, 30), ("next.mp4", 19, 25)] {
            let path = temp.path().join(name);
            let info = path.metadata()?;
            let stamp = kestrel_wall::seal::create(&File::open(&path)?, &info)?;
            db.execute(
                "INSERT INTO motion_clips VALUES(?1,'gate',?2,?3,?4,?5,?6,1)",
                (name, start, end, info.len(), info.ino(), stamp),
            )?;
            if start == 10 {
                fs::write(&path, b"wrong")?;
                File::open(&path)?.set_modified(info.modified()?)?;
            }
        }
        db.execute_batch(
            "INSERT INTO recordings SELECT camera,path,start_time,end_time FROM motion_clips;",
        )?;
        let archive = Archive::motion(&cfg)?;
        let event = &archive.events[0];
        let read = |at| {
            Selection::read(
                &archive,
                &cfg.camera[0],
                event.clone(),
                false,
                true,
                false,
                Some(at..30),
            )
        };
        let verified = read(20)?;
        assert_eq!((verified.index, verified.offset), (1, 1.));
        assert!(verified.file.is_some());
        assert!(read(18)?.file.is_none());
        assert!(read(25)?.file.is_none());
        let first = archive.initial_motion_window(&cfg.camera[0], event)?;
        assert_eq!(first[0].start, 19.);
        let initial = open_at(&archive, &verified.clips, (1, 0.)).unwrap();
        assert_eq!((initial.0, initial.1), (1, 0.));
        let window = |at, advancing| {
            Selection::window(
                &archive,
                &cfg.camera[0],
                event.clone(),
                at,
                false,
                advancing,
            )
        };
        assert!(window(18., false).is_err());
        let next = window(18., true)?;
        assert_eq!((next.index, next.offset), (1, 0.));
        let overlap = window(20., true)?;
        assert_eq!((overlap.index, overlap.offset), (1, 1.));
        assert!(window(25., true).is_err());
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
            Some(20..25),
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
                Some(at..30),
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
    fn private_import_camera_scope_preserves_only_unambiguous_aliases() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = fixture(temp.path())?;
        rusqlite::Connection::open(temp.path().join("index.db"))?.execute_batch(
            "DROP TABLE recordings;
             CREATE TABLE recordings(camera TEXT COLLATE NOCASE,path,start_time,end_time);
             INSERT INTO recordings VALUES ('GATE','first.mp4',10,14);",
        )?;
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| -> Result<()> {
            let reader = Reader::default();
            for expected in [1, 0] {
                let index = Index::new(Archive::open(&cfg)?);
                let cam = cfg.camera[0].clone();
                let (tx, rx) = oneshot::channel();
                reader.request_private(
                    &index,
                    &cfg,
                    Duration::from_secs(2),
                    move |db, active| {
                        // Count SQL candidates independently of file availability.
                        let mut rows = 0;
                        db.visit_recordings_bounded(
                            &cam,
                            10.0..14.,
                            active,
                            |_| {
                                rows += 1;
                                true
                            },
                            |_| {},
                        )?;
                        Ok(rows)
                    },
                    move |result| {
                        let _ = tx.send(result);
                    },
                );
                assert_eq!(ctx.block_on(rx)?, Some(expected));
                cfg.camera[1].id = "GATE".into();
            }
            Ok(())
        })?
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
            reader.request_private(
                &index,
                &cfg,
                Duration::from_secs(2),
                |_, _| Ok(42),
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
    fn a_busy_gtk_poll_respects_the_work_completion_deadline() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cfg = fixture(temp.path())?;
        let index = Index::new(Archive::open(&cfg)?);
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| -> Result<()> {
            for late in [false, true] {
                let reader = Reader::default();
                let (tx, rx) = oneshot::channel();
                let (begin, begun) = sync_channel(1);
                let (release, waiting) = sync_channel(1);
                let sent = reader.watch_publication();
                reader.request_private_timed(
                    &index,
                    &cfg,
                    Duration::from_millis(250),
                    move |_, _| {
                        begin.send(())?;
                        waiting.recv_timeout(Duration::from_secs(2))?;
                        Ok(42)
                    },
                    move |result| {
                        let _ = tx.send(result);
                    },
                );
                ctx.iteration(false);
                begun.recv_timeout(Duration::from_secs(2))?;
                if !late {
                    release.send(())?;
                }
                // No GTK poll until both the worker and the timer are ready.
                std::thread::sleep(Duration::from_millis(275));
                if late {
                    release.send(())?;
                }
                assert_eq!(sent.recv_timeout(Duration::from_secs(2))?, !late);
                let result = ctx.block_on(rx)?;
                if late {
                    assert!(result.is_err())
                } else {
                    assert_eq!(result?, Some(42));
                }
            }
            Ok(())
        })?
    }

    #[test]
    fn filtered_time_falls_back_to_the_actual_row_start() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cfg = fixture(temp.path())?;
        let mut index = Index::new(Archive::open(&cfg)?);
        index.events[0].start = 86398;
        index.overview.seek = vec![Some(86400)];
        assert_eq!(index.displayed_time(0), Some(86400));
        index.overview.seek.clear();
        assert_eq!(index.displayed_time(0), Some(86398));
        assert_eq!(index.displayed_time(1), None);
        Ok(())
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
            let sent = reader.watch_publication();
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
            assert!(index.identity.reopen_desktop(&cfg).is_ok());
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
            sent.recv_timeout(Duration::from_secs(2))?;
            Ok(())
        })?
    }

    #[test]
    fn a_finished_request_releases_its_slot_before_notification() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cfg = fixture(temp.path())?;
        let index = Index::new(Archive::open(&cfg)?);
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| -> Result<()> {
            let reader = Reader::default();
            let gate = Arc::new(tokio::sync::Semaphore::new(1));
            reader.private_slots.set(gate.clone()).unwrap();
            let (send, result) = oneshot::channel();
            reader.request_private(
                &index,
                &cfg,
                Duration::from_secs(2),
                |_, _| Ok(42),
                move |value| {
                    let _ = send.send((value, gate.available_permits()));
                },
            );
            assert_eq!(ctx.block_on(result)?, (Some(42), 1));
            Ok(())
        })?
    }

    #[test]
    fn a_stalled_decoder_releases_the_index_and_cannot_delay_the_timeout() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cfg = fixture(temp.path())?;
        let index = Index::new(Archive::open(&cfg)?);
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| -> Result<()> {
            let reader = Reader::default();
            let (started, running) = sync_channel(1);
            let (release, wait) = sync_channel(1);
            let (finished, observed) = sync_channel(1);
            let (tx, rx) = oneshot::channel();
            let sent = reader.watch_publication();
            reader.request_private(
                &index,
                &cfg,
                Duration::from_millis(100),
                move |_, active| {
                    started.send(())?;
                    wait.recv_timeout(Duration::from_secs(3))?;
                    finished.send(active())?;
                    Ok(1)
                },
                move |result| {
                    let _ = tx.send(result);
                },
            );
            ctx.iteration(false);
            running.recv_timeout(Duration::from_secs(2))?;
            assert!(index.identity.reopen_desktop(&cfg).is_ok());
            assert_eq!(ctx.block_on(rx)?, None);
            release.send(())?;
            assert!(!observed.recv_timeout(Duration::from_secs(2))?);
            sent.recv_timeout(Duration::from_secs(2))?;
            Ok(())
        })?
    }

    #[test]
    fn blocked_reader_only_delivers_the_latest_request() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cfg = fixture(temp.path())?;
        let index = Index::new(Archive::open(&cfg)?);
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
            let sent = reader.watch_publication();
            reader.request_private(
                &index,
                &cfg,
                Duration::from_secs(2),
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
                reader.request_private(
                    &index,
                    &cfg,
                    Duration::from_secs(2),
                    move |_, _| {
                        ran.send(i)?;
                        Ok(i)
                    },
                    record(),
                );
                // Supersede queued requests before the next GTK dispatch.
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
            assert_eq!(
                observed.recv_timeout(Duration::from_secs(2))?,
                (true, false)
            );
            assert_eq!(jobs.try_iter().collect::<Vec<_>>(), [4]);
            sent.recv_timeout(Duration::from_secs(2))?;
            Ok(())
        })?
    }
}
