//! Build one local incident from selected camera IDs and a half-open time
//! range. Use the same copy permit, media checks, private staging directory
//! and atomic no-replace publication as a single-camera export.
#[path = "incident/reel.rs"]
mod reel;
#[path = "incident/report.rs"]
mod report;
#[cfg(test)]
#[path = "incident/tests.rs"]
mod tests;

use super::{
    copy_clip, filename, source, utc, Archive, Clip, Config, Control, Permit, Request, Result,
    Stage, BUSY, CANCELLED, DESTINATION, EXISTS, SOURCE, WRITE,
};
use crate::model::{
    ArchiveIdentity, BookmarkSource, Camera, IncidentMetadataLimit, INCIDENT_METADATA_BYTES,
};
use nix::{errno::Errno, fcntl::AtFlags, sys::stat::fstatat};
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, OnceLock,
    },
    thread::{self, JoinHandle},
};

const WINDOW: &str = "Choose a start and end up to 24 hours apart.";
const CAMERAS: &str = "Choose one or more cameras from the current profile.";
const EMPTY: &str = "No available recordings overlap that window on those cameras.";
const MANY: &str =
    "Too many recordings or too much path data. Choose a shorter window or fewer cameras.";
const MAX_ROWS: usize = 100_000;

#[derive(Clone, Copy)]
pub(crate) enum Source {
    Current(ArchiveIdentity),
    Bookmark(BookmarkSource),
}

impl Source {
    fn native(self) -> bool {
        match self {
            Self::Current(identity) => identity.is_native(),
            Self::Bookmark(_) => true,
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) enum Status {
    Scanning,
    Copying { copied: u64, total: u64 },
    Compiling { done: usize, total: usize },
    Complete(super::Bundle),
    SavedUnsynced(super::Bundle),
    SavedUnlocated { synced: bool },
    CleanupFailed(Option<PathBuf>),
    Cancelled,
    Failed(&'static str),
}

#[derive(Default)]
struct Progress {
    #[cfg(test)]
    sync_movie_error: Option<Errno>,
    #[cfg(test)]
    read_movie_error: Option<Errno>,
    control: Arc<Control>,
    bytes: AtomicU64,
    clips: AtomicUsize,
    done: AtomicUsize,
    outcome: OnceLock<Status>,
}

impl Progress {
    fn running(&self) -> bool {
        self.control.check().is_ok()
    }

    fn progress(&self) -> Status {
        let clips = self.clips.load(Ordering::Relaxed);
        let bytes = self.bytes.load(Ordering::Relaxed);
        if clips != 0 {
            Status::Compiling {
                done: self.done.load(Ordering::Relaxed),
                total: clips,
            }
        } else if bytes != 0 {
            Status::Copying {
                copied: self.control.copied.load(Ordering::Relaxed),
                total: bytes,
            }
        } else {
            Status::Scanning
        }
    }
}

pub(crate) struct Job {
    progress: Arc<Progress>,
    worker: JoinHandle<()>,
}

impl Job {
    pub(crate) fn start(
        cfg: &Config,
        config_path: &Path,
        source: Source,
        cameras: Vec<usize>,
        window: Range<f64>,
        destination: PathBuf,
    ) -> Result<Self> {
        let spec = Spec::new(cfg, config_path, source, cameras, window, destination)?;
        Self::spawn(move |state| spec.save(state))
    }

    fn spawn(work: impl FnOnce(&Progress) -> Result<Status> + Send + 'static) -> Result<Self> {
        if BUSY.swap(true, Ordering::Acquire) {
            return Err("A copy is already in progress.");
        }
        let permit = Permit;
        let progress = Arc::new(Progress::default());
        let state = progress.clone();
        let worker = thread::Builder::new()
            .name("save-incident".into())
            .spawn(move || {
                let _permit = permit;
                let outcome = match work(&state) {
                    Ok(status) => status,
                    Err(CANCELLED) => Status::Cancelled,
                    Err(error) => Status::Failed(error),
                };
                let _ = state.outcome.set(outcome);
            })
            .map_err(|_| "Could not start the incident export.")?;
        Ok(Self { progress, worker })
    }

    pub(crate) fn running(&self) -> bool {
        !self.worker.is_finished()
    }

    #[cfg(test)]
    pub(crate) fn delayed(result: Status) -> Result<(Self, std::sync::mpsc::Sender<()>)> {
        let (release, wait) = std::sync::mpsc::channel();
        let job = Self::spawn(move |_| {
            wait.recv_timeout(std::time::Duration::from_secs(5))
                .map_err(|_| "test timeout")?;
            Ok(result)
        })?;
        Ok((job, release))
    }

    pub(crate) fn cancel(&self) {
        self.progress
            .control
            .cancelled
            .store(true, Ordering::Relaxed);
    }

    pub(crate) fn status(&self) -> Status {
        if !self.running() {
            self.progress
                .outcome
                .get()
                .cloned()
                .unwrap_or(Status::Failed("Incident export stopped unexpectedly."))
        } else {
            self.progress.progress()
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct Spec {
    // Preserve all camera IDs for resolving imported catalog ownership.
    // Only selected cameras can contribute to coverage, labels and output.
    config: Config,
    selected: Vec<Camera>,
    config_path: PathBuf,
    source: Source,
    window: Range<f64>,
    destination: PathBuf,
    #[cfg(test)]
    fail_create: Option<(&'static str, Errno)>,
}

// Whole clips stay intact. The optional presentation range skips shared
// footage in the same camera's overlaps, never footage from another camera.
struct Part {
    camera: usize,
    clip: Clip,
    play: Option<Range<f64>>,
    digest: String,
}

struct Selection {
    parts: Vec<Part>,
    coverage: Vec<Vec<Range<f64>>>,
}

impl Spec {
    fn new(
        cfg: &Config,
        path: &Path,
        source: Source,
        mut cameras: Vec<usize>,
        window: Range<f64>,
        destination: PathBuf,
    ) -> Result<Self> {
        if !window.start.is_finite()
            || !window.end.is_finite()
            || window.start >= window.end
            || window.end - window.start > 86_400.
            || utc(window.start).is_err()
            || utc(window.end).is_err()
        {
            return Err(WINDOW);
        }
        if cameras.is_empty() || cameras.len() > cfg.camera.len() {
            return Err(CAMERAS);
        }
        cameras.sort_unstable();
        if cameras.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(CAMERAS);
        }
        let profile: Vec<_> = cfg
            .camera
            .iter()
            .map(|c| Camera {
                id: c.id.clone(),
                codec: c.codec.clone(),
                force_square_pixels: c.force_square_pixels,
                name: String::new(),
                url: String::new(),
            })
            .collect();
        let mut selected = Vec::with_capacity(cameras.len());
        for index in cameras {
            let c = profile.get(index).ok_or(CAMERAS)?;
            // Only IDs and decoding hints enter the worker. The desktop and
            // HTML use the same restricted identifier alphabet.
            if c.id.is_empty()
                || c.id.len() > 128
                || !c
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                return Err(CAMERAS);
            }
            selected.push(c.clone());
        }
        let config = Config {
            camera: profile,
            username: String::new(),
            password: String::new(),
            recording: Default::default(),
            ..cfg.clone()
        };
        Ok(Self {
            config,
            selected,
            config_path: path.to_owned(),
            source,
            window,
            destination,
            #[cfg(test)]
            fail_create: None,
        })
    }

    fn archive(&self) -> Result<Archive> {
        // Bind the first read as well as later rechecks, even if the user
        // edited the range or switched cameras in the folder chooser.
        let expected = match self.source {
            Source::Current(identity) => {
                return identity.reopen_desktop(&self.config).map_err(|_| SOURCE)
            }
            Source::Bookmark(expected) => expected,
        };
        let archive = Archive::motion_reader(&self.config).map_err(|_| SOURCE)?;
        if archive.bookmark_source().map_err(|_| SOURCE)? != expected {
            return Err(crate::review::STALE_BOOKMARK);
        }
        Ok(archive)
    }

    fn scan(&self, archive: &mut Archive, state: &Progress) -> Result<Selection> {
        let mut parts: Vec<Part> = vec![];
        let mut coverage = vec![Vec::<Range<f64>>::new(); self.selected.len()];
        // Count even unusable rows so a malformed import cannot exhaust the
        // worker with coincident entries. Never silently truncate a result.
        let mut rows = 0;
        let mut remaining = Some(INCIDENT_METADATA_BYTES);
        let control = state.control.clone();
        let mut seen = HashMap::new();
        let mut conflict = false;
        let scanned = archive.desktop_read(
            move || control.check().is_err(),
            |archive| {
                for (index, camera) in self.selected.iter().enumerate() {
                    state.control.check().map_err(anyhow::Error::msg)?;
                    let spans = &mut coverage[index];
                    archive.visit_recordings_bounded(
                        camera,
                        self.window.clone(),
                        || state.running(),
                        |bytes| {
                            rows += 1;
                            remaining = remaining.and_then(|left| left.checked_sub(bytes));
                            rows <= MAX_ROWS && remaining.is_some()
                        },
                        |clip| {
                            // The row already counted against MAX_ROWS. It
                            // contributes no playable interval or original.
                            if clip.metadata().len() == 0 {
                                return;
                            }
                            let identity = (clip.metadata().dev(), clip.metadata().ino());
                            let previous = seen.entry(identity).or_insert(parts.len());
                            if let Some(part) = parts.get(*previous) {
                                // An identical repeated row only needs one copy.
                                // Conflicting labels for the same file are ambiguous.
                                if part.camera != index || !part.clip.same_export_source(&clip) {
                                    conflict = true;
                                }
                                return;
                            }
                            let begin = clip.start.max(self.window.start);
                            let end = clip.end.min(self.window.end);
                            let play = match spans.last_mut() {
                                Some(last) if begin <= last.end => {
                                    let through = last.end;
                                    last.end = last.end.max(end);
                                    (through < end).then_some(through..end)
                                }
                                _ => {
                                    spans.push(begin..end);
                                    Some(begin..end)
                                }
                            };
                            parts.push(Part {
                                camera: index,
                                clip,
                                play,
                                digest: String::new(),
                            });
                        },
                    )?;
                }
                Ok(())
            },
        );
        state.control.check()?;
        scanned.map_err(|error| {
            if error.is::<IncidentMetadataLimit>() {
                MANY
            } else {
                SOURCE
            }
        })?;
        if conflict {
            return Err(
                "The archive assigns one file to different cameras or times. Check the index.",
            );
        }
        if parts.is_empty() {
            return Err(EMPTY);
        }
        parts.sort_by(|a, b| {
            a.clip
                .start
                .total_cmp(&b.clip.start)
                .then(a.camera.cmp(&b.camera))
        });
        Ok(Selection { parts, coverage })
    }

    fn verify(&self, archive: &Archive, selection: &Selection, state: &Progress) -> Result<()> {
        // Recheck camera/time membership even for legacy continuous files
        // without a motion journal, then use the normal identity barrier.
        let mut reader = self.archive()?;
        if !archive.same_archive(&reader) {
            return Err(SOURCE);
        }
        let checked = self
            .scan(&mut reader, state)
            .map_err(|e| if e == EMPTY { SOURCE } else { e })?;
        let available: HashSet<_> = checked.parts.iter().map(Part::key).collect();
        if selection
            .parts
            .iter()
            .any(|p| !available.contains(&p.key()))
        {
            return Err(SOURCE);
        }
        Ok(())
    }

    fn save(&self, state: &Progress) -> Result<Status> {
        let control = &state.control;
        control.check()?;
        let mut archive = self.archive()?;
        let mut selection = self.scan(&mut archive, state)?;
        let mut request = Request::new(
            &self.config,
            &self.config_path,
            self.source.native(),
            self.config
                .camera
                .iter()
                .position(|c| c.id == self.selected[0].id)
                .ok_or(CAMERAS)?,
            selection
                .parts
                .iter()
                .map(|part| part.clip.clone())
                .collect(),
            self.destination.clone(),
        )?;
        // Ordinary single-camera copies omit the camera list. Incident
        // publication must resolve ownership with the same full set as scan.
        request.config.camera.clone_from(&self.config.camera);
        let parent = request.parent()?;
        let folder = format!(
            "Kestrel-incident-{}",
            utc(self.window.start)?.replace(':', "-")
        );
        match fstatat(&parent, folder.as_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(_) => return Err(EXISTS),
            Err(Errno::ENOENT) => (),
            Err(_) => return Err(DESTINATION),
        }
        request.prepare_export(&mut archive, control)?;
        // With a configured recorder the floor applies even on another
        // disk. Recheck available space on the open file for each write.
        let reserve = request.reserve(&parent)?;
        // Only the manifest and HTML report are required beyond the
        // originals. The optional movie checks its own writes.
        control.space(&parent, request.total, request.clips.len() + 2, reserve)?;
        control.check()?;
        let mut stage = match Stage::new(parent) {
            Ok(stage) => stage,
            Err(super::Status::CleanupFailed(location)) => {
                return Ok(Status::CleanupFailed(location))
            }
            Err(super::Status::Failed(reason)) => return Err(reason),
            Err(_) => return Err(WRITE),
        };
        #[cfg(test)]
        {
            stage.fail_create = self.fail_create;
        }
        let outcome = (|| {
            state.bytes.store(request.total, Ordering::Relaxed);
            let mut buffer = vec![0u8; 256 << 10];
            for (i, part) in selection.parts.iter_mut().enumerate() {
                control.check()?;
                let remaining = request.total - control.copied.load(Ordering::Relaxed);
                control.space(&stage.dir, remaining, request.clips.len() - i, reserve)?;
                let mut original = source(&archive, &part.clip, control)?;
                let name = filename(i);
                let mut output = stage.create(&name)?;
                let bytes = part.clip.metadata().len();
                part.digest = copy_clip(
                    &mut original,
                    &mut output,
                    &mut buffer,
                    bytes,
                    control,
                    reserve,
                )?;
                stage.seal_media(&name, &output.file, bytes, &part.digest, control)?;
            }
            let chapters = selection.chapters();
            state.clips.store(chapters.len(), Ordering::Relaxed);
            let originals = stage.created.len();
            let mut video = reel::compile(&mut stage, &self.selected, &chapters, state, reserve)?;
            state.done.store(chapters.len(), Ordering::Relaxed);
            let published = loop {
                control.check()?;
                let result = report::write(&mut stage, self, &selection, &video, control, reserve)
                    .and_then(|()| {
                        stage.dir.sync_all().map_err(super::write_error)?;
                        self.verify(&archive, &selection, state)?;
                        let bookmark = match self.source {
                            Source::Current(_) => None,
                            Source::Bookmark(expected) => Some(expected),
                        };
                        request.publish(control, &archive, &mut stage, &folder, bookmark)
                    });
                match result {
                    Err(super::SPACE) if video.video.is_some() => {
                        // Required reports take priority over the movie.
                        // Remove only the files we staged after the originals,
                        // rebuild both reports, then repeat every final check.
                        control.check()?;
                        video = reel::omit(&mut stage, originals, super::SPACE)?;
                    }
                    other => break other?,
                }
            };
            match published {
                super::Status::Complete(path) => Ok(Status::Complete(path)),
                super::Status::SavedUnsynced(path) => Ok(Status::SavedUnsynced(path)),
                super::Status::SavedUnlocated { synced } => Ok(Status::SavedUnlocated { synced }),
                _ => Err(WRITE),
            }
        })();
        if outcome.is_err() && !stage.cleanup() {
            return Ok(Status::CleanupFailed(stage.location()));
        }
        outcome
    }
}

impl Part {
    fn key(&self) -> (usize, u64, u64, u64, u64) {
        let info = self.clip.metadata();
        // Match SQLite membership, including the two encodings of zero.
        let bits = |t: f64| if t == 0. { 0 } else { t.to_bits() };
        (
            self.camera,
            info.dev(),
            info.ino(),
            bits(self.clip.start),
            bits(self.clip.end),
        )
    }
}

struct Chapter<'a> {
    index: usize,
    part: &'a Part,
    span: &'a Range<f64>,
}

impl Selection {
    fn chapters(&self) -> Vec<Chapter<'_>> {
        let mut chapters = self
            .parts
            .iter()
            .enumerate()
            .filter_map(|(index, part)| {
                part.play.as_ref().map(|span| Chapter { index, part, span })
            })
            .collect::<Vec<_>>();
        chapters.sort_by(|a, b| {
            a.span
                .start
                .total_cmp(&b.span.start)
                .then(a.part.camera.cmp(&b.part.camera))
        });
        chapters
    }
}
