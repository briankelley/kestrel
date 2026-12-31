//! The copy worker owns a fixed local selection. Original clips are copied
//! verbatim. A still request decodes one picture from a verified recording.
#[path = "incident.rs"]
pub(crate) mod incident;
mod still;
use crate::model::{Archive, BookmarkSource, Clip, Config};
use kestrel_wall::RECORDING_RESERVE_BYTES;
use nix::{
    errno::Errno,
    fcntl::{
        openat, openat2, renameat2, AtFlags, OFlag, OpenHow, RenameFlags, ResolveFlag, AT_FDCWD,
    },
    sys::{
        inotify::{AddWatchFlags as Watch, InitFlags, Inotify},
        stat::{fstatat, mkdirat, Mode},
        statvfs::fstatvfs,
    },
    unistd::{unlinkat, Uid, UnlinkatFlags},
};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Write},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, OnceLock,
    },
    thread::{self, JoinHandle},
};
use still::Still;
use tokio::sync::Semaphore;

type Result<T> = std::result::Result<T, &'static str>;
const CANCELLED: &str = "Copy cancelled";
const SOURCE: &str = "The recording changed or expired. Refresh the archive and try again.";
const DESTINATION: &str = "Choose a writable local folder without symbolic links.";
const STORAGE_CHANGED: &str = "Recording storage changed. Reopen the viewer before saving a copy.";
const PRIVATE: &str = "Choose a folder outside the recording and configuration folders.";
const WRITE: &str = "Could not save the copy. Check the destination and available space.";
const SPACE: &str = "There is not enough free space for this copy.";
const INVALID: &str = "Choose an available recording to copy.";
const EXISTS: &str = "A copy already exists. Choose another folder.";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Status {
    Copying { copied: u64, total: u64 },
    Complete(Bundle),
    SavedUnsynced(Bundle),
    SavedUnlocated { synced: bool },
    CleanupFailed(Option<PathBuf>),
    Cancelled,
    Failed(&'static str),
}

// Retain the published directory, not just its name. Keeping the file
// open prevents inode reuse until the completion message is dismissed.
#[derive(Debug, Clone)]
pub(crate) struct Bundle {
    path: PathBuf,
    pin: Arc<File>,
}

impl PartialEq for Bundle {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path && Arc::ptr_eq(&self.pin, &other.pin)
    }
}
impl Eq for Bundle {}

impl std::ops::Deref for Bundle {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.path
    }
}

// A filesystem call can outlive the dialog and its timeout. Keep the
// permit on the worker, including after its receiver has been dropped.
static LOCATION_CHECKS: Semaphore = Semaphore::const_new(4);

impl Bundle {
    pub(super) async fn verify_location(&self, slow: impl FnOnce()) -> Result<()> {
        let check = self.clone();
        Self::check_location(
            &LOCATION_CHECKS,
            std::time::Duration::from_secs(4),
            move || check.verified(),
            slow,
        )
        .await
    }

    async fn check_location(
        slots: &'static Semaphore,
        timeout: std::time::Duration,
        verify: impl FnOnce() -> bool + Send + 'static,
        slow: impl FnOnce(),
    ) -> Result<()> {
        use std::time::Instant;
        const TIMEOUT: &str = "Folder check timed out. Try checking the location again.";
        let deadline = Instant::now() + timeout;
        let slot = slots
            .try_acquire()
            .map_err(|_| "Other folder checks are still running. Try again later.")?;
        let task = gtk::gio::spawn_blocking(move || {
            let _slot = slot;
            (verify(), Instant::now())
        });
        match glib::future_with_timeout(timeout, task).await {
            // GTK can see both futures ready when it resumes processing.
            Ok(Ok((_, completed))) if completed >= deadline => Err(TIMEOUT),
            Ok(Ok((true, _))) => Ok(()),
            Ok(_) => Err("Could not verify the saved folder. Check the destination."),
            Err(_) => {
                // The receiver is gone. A late result cannot reach the
                // controller or keep Show location disabled for a new copy.
                slow();
                Err(TIMEOUT)
            }
        }
    }

    fn verified(&self) -> bool {
        open_folder(&self.path).is_ok_and(|folder| same(&folder, &self.pin))
    }
    #[cfg(test)]
    pub(super) fn pinned_fixture(path: PathBuf) -> Self {
        Self {
            pin: Arc::new(open_folder(&path).unwrap()),
            path,
        }
    }

    #[cfg(test)]
    pub(super) fn fixture(path: PathBuf) -> Self {
        Self {
            path,
            pin: Arc::new(tempfile::tempfile().unwrap()),
        }
    }
}

#[derive(Default)]
struct Control {
    cancelled: Arc<AtomicBool>,
    copied: AtomicU64,
    result: OnceLock<Status>,
    #[cfg(test)]
    lead_frames: AtomicU64,
    #[cfg(test)]
    cleanup_budget: Option<std::time::Duration>,
    #[cfg(test)]
    available: Option<fn(&Control, &File, usize) -> u64>,
}

impl Control {
    fn source_error(&self) -> &'static str {
        self.check().err().unwrap_or(SOURCE)
    }

    fn check(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Relaxed) {
            Err(CANCELLED)
        } else {
            Ok(())
        }
    }
}

// A detached worker still owns its slot until all staging cleanup finishes.
static BUSY: AtomicBool = AtomicBool::new(false);
struct Permit;
impl Drop for Permit {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}

pub(super) struct Selection {
    pub clips: Vec<Clip>,
    // Offset within the sole selected clip and whether it was frame-stepped.
    pub frame: Option<(f64, bool)>,
}

pub(super) struct Job {
    pub still: bool,
    total: u64,
    control: Arc<Control>,
    worker: JoinHandle<()>,
}

impl Job {
    pub(super) fn start(
        cfg: &Config,
        config_path: &Path,
        native: bool,
        camera: usize,
        selection: Selection,
        destination: PathBuf,
    ) -> Result<Self> {
        let mut request = Request::new(
            cfg,
            config_path,
            native,
            camera,
            selection.clips,
            destination,
        )?;
        if let Some((offset, exact)) = selection.frame {
            request.select_frame(&cfg.camera[camera], offset, exact)?;
        }
        Self::launch(request, Control::default())
    }

    fn launch(request: Request, control: Control) -> Result<Self> {
        if BUSY.swap(true, Ordering::Acquire) {
            return Err("A copy is already in progress.");
        }
        let permit = Permit;
        let total = request.total;
        let still = request.still.is_some();
        let control = Arc::new(control);
        let worker_control = control.clone();
        let worker = thread::Builder::new()
            .name("save-copy".into())
            .spawn(move || {
                let _permit = permit;
                let status = match request.save(&worker_control) {
                    Ok(status) => status,
                    Err(CANCELLED) => Status::Cancelled,
                    Err(message) => Status::Failed(message),
                };
                let _ = worker_control.result.set(status);
            })
            .map_err(|_| "Could not start the copy.")?;
        Ok(Self {
            still,
            total,
            control,
            worker,
        })
    }

    pub(super) fn status(&self) -> Status {
        if self.worker.is_finished() {
            self.control
                .result
                .get()
                .cloned()
                .unwrap_or(Status::Failed("The copy stopped unexpectedly."))
        } else {
            Status::Copying {
                copied: self.control.copied.load(Ordering::Relaxed),
                total: self.total,
            }
        }
    }

    pub(super) fn cancel(&self) {
        self.control.cancelled.store(true, Ordering::Relaxed);
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Clone)]
struct Request {
    still: Option<Still>,
    config: Config,
    config_path: PathBuf,
    native: bool,
    id: String,
    clips: Vec<Clip>,
    destination: PathBuf,
    total: u64,
}

fn camera_slug(id: &str) -> String {
    if id.len() <= 64 {
        return id.to_owned();
    }
    // Valid IDs cannot contain a dot. A shortened name cannot collide with a literal ID.
    format!("{}.{:x}", &id[..32], Sha256::digest(id.as_bytes()))
}

impl Request {
    fn new(
        cfg: &Config,
        config_path: &Path,
        native: bool,
        camera: usize,
        clips: Vec<Clip>,
        destination: PathBuf,
    ) -> Result<Self> {
        let id = &cfg.camera.get(camera).ok_or(INVALID)?.id;
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            || clips.is_empty()
            || clips.len() > 999_999
            || clips.windows(2).any(|pair| pair[0].start > pair[1].start)
        {
            return Err(INVALID);
        }
        let total = clips.iter().try_fold(0_u64, |sum, clip| {
            let bytes = clip.metadata().len();
            if bytes == 0
                || !clip.start.is_finite()
                || !clip.end.is_finite()
                || clip.start >= clip.end
            {
                return Err(INVALID);
            }
            sum.checked_add(bytes).ok_or(INVALID)
        })?;

        // Construct the reader's config explicitly so that logins and camera
        // URLs are never copied into the thread's input.
        let config = Config {
            camera: Vec::new(),
            username: String::new(),
            password: String::new(),
            allow_insecure_rtsp: false,
            archive_db: cfg.archive_db.clone(),
            store: cfg.store.clone(),
            store_uuid: cfg.store_uuid.clone(),
            store_identity: cfg.store_identity.clone(),
            motion_only: cfg.motion_only,
            retention_hours: None,
            recording: Default::default(),
            thumbnails: cfg.thumbnails.clone(),
            recordings: cfg.recordings.clone(),
        };
        Ok(Self {
            still: None,
            config,
            config_path: config_path.to_owned(),
            native,
            id: id.clone(),
            clips,
            destination,
            total,
        })
    }

    fn select_frame(
        &mut self,
        camera: &crate::model::Camera,
        offset: f64,
        exact: bool,
    ) -> Result<()> {
        let [clip] = self.clips.as_slice() else {
            return Err(INVALID);
        };
        if offset >= clip.end - clip.start {
            return Err(INVALID);
        }
        self.still = Some(Still::new(camera, offset, exact)?);
        self.total = still::MAX_BYTES;
        Ok(())
    }

    fn archive(&self, control: &Control) -> Result<Archive> {
        if self.native {
            Archive::motion_reader(&self.config)
        } else {
            Archive::imported_reader(&self.config)
        }
        .map_err(|_| control.source_error())
    }

    fn prepare_export(&self, archive: &mut Archive, control: &Control) -> Result<()> {
        let canceled = control.cancelled.clone();
        archive
            .prepare_export(&self.clips, move || canceled.load(Ordering::Relaxed))
            .map_err(|_| control.source_error())
    }

    fn parent(&self) -> Result<File> {
        self.checked_parent(&self.destination)
    }

    fn checked_parent(&self, path: &Path) -> Result<File> {
        if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
            return Err(DESTINATION);
        }
        // Recording setup may have selected a new store since launch.
        // A new folder has no recorder marker yet. Do not use the old
        // exclusions or space reserve until the viewer reloads the profile.
        let current = kestrel_wall::accounts::load_resolved(&self.config_path)
            .map_err(|_| STORAGE_CHANGED)?;
        for (saved, running) in [
            (&current.store, &self.config.store),
            (&current.recordings, &self.config.recordings),
            (&current.thumbnails, &self.config.thumbnails),
        ] {
            if saved.is_some() && saved != running {
                return Err(STORAGE_CHANGED);
            }
        }
        let dir = open_folder(path)?;
        let destination = VolumePath::read(&dir)?;
        destination.check_recorders(&dir, path)?;
        let protected = |root: &Path, tree: bool| -> Result<bool> {
            if root == path || (tree && path.starts_with(root)) {
                return Ok(true);
            }
            let root = match root.canonicalize() {
                Ok(real) => real,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(_) => return Err(PRIVATE),
            };
            // A protected tree can include a mount on another device.
            if tree && path.starts_with(&root) {
                return Ok(true);
            }
            let folder = open_folder(&root).map_err(|_| PRIVATE)?;
            Ok(same(&dir, &folder) || (tree && destination.under(&VolumePath::read(&folder)?)))
        };
        let config = self.config_path.canonicalize().map_err(|_| PRIVATE)?;
        let parent = config.parent().ok_or(PRIVATE)?;
        // A loose cameras.toml need not prevent saving in a sibling folder.
        // Keep dedicated configuration trees and private sidecars off limits.
        let dedicated = parent.file_name().is_some_and(|name| {
            [".config", "config", "kestrel", ".kestrel", ".secrets"]
                .iter()
                .any(|&n| name == n)
        });
        if protected(parent, dedicated)?
            || protected(&glib::user_config_dir(), true)?
            || protected(&glib::home_dir().join(".secrets"), true)?
        {
            return Err(PRIVATE);
        }
        let zone = kestrel_wall::zones::settings_path(&config, "camera");
        if protected(zone.parent().ok_or(PRIVATE)?, true)? {
            return Err(PRIVATE);
        }
        for suffix in [".web-access", ".web-keys"] {
            let mut sidecar = config.as_os_str().to_owned();
            sidecar.push(suffix);
            let sidecar = Path::new(&sidecar);
            // The web tools use literal suffixes. An overlong component
            // cannot be an existing directory on this filesystem.
            if sidecar
                .symlink_metadata()
                .is_err_and(|e| e.raw_os_error() == Some(nix::libc::ENAMETOOLONG))
            {
                continue;
            }
            if protected(sidecar, true)? {
                return Err(PRIVATE);
            }
        }
        let cfg = &self.config;
        for root in [&cfg.store, &cfg.recordings, &cfg.thumbnails]
            .into_iter()
            .flatten()
        {
            if protected(root, true)? {
                return Err(PRIVATE);
            }
        }
        let info = dir.metadata().map_err(|_| DESTINATION)?;
        // Other accounts must not be able to rename a stage in a public folder.
        if !trusted_parent(info.uid(), info.mode()) {
            return Err("Choose a folder you own where other users cannot rename files.");
        }
        Ok(dir)
    }

    fn reserve(&self, destination: &File) -> Result<u64> {
        // A status snapshot cannot lease a separate volume. The recorder
        // can restart on this disk while any source read or sync is stalled.
        let path = std::fs::read_link(format!("/proc/self/fd/{}", destination.as_raw_fd()))
            .map_err(|_| DESTINATION)?;
        VolumePath::read(destination)?.check_recorders(destination, &path)?;
        Ok(if self.config.store.is_some() {
            RECORDING_RESERVE_BYTES
        } else {
            0
        })
    }

    fn save(&self, control: &Control) -> Result<Status> {
        control.check()?;
        let mut archive = self.archive(control)?;
        self.prepare_export(&mut archive, control)?;
        let parent = self.parent()?;
        let start = self.clips[0].start;
        let (first, suffix) = match self.still {
            Some(frame) => (still::timestamp(start + frame.offset)?, "-frame"),
            None => (utc(start)?, ""),
        };
        let slug = camera_slug(&self.id);
        let folder = format!("Kestrel-{slug}-{}{suffix}", first.replace(':', "-"));
        // Avoid recopying a long selection when the name is taken. Atomic
        // no-replace rename below is authoritative if another writer races us.
        match fstatat(&parent, folder.as_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(_) => return Err(EXISTS),
            Err(Errno::ENOENT) => (),
            Err(_) => return Err(DESTINATION),
        }
        let reserve = self.reserve(&parent)?;
        // JPEG size is known only after decoding. Reserve staging headroom
        // now, then check the actual image before writing any of its bytes.
        let bytes = if self.still.is_some() { 0 } else { self.total };
        control.space(&parent, bytes, self.clips.len(), reserve)?;
        let mut stage = match Stage::new(parent) {
            Ok(stage) => stage,
            Err(Status::Failed(reason)) => return Err(reason),
            Err(status) => return Ok(status),
        };
        let outcome = self.write_bundle(control, &archive, &mut stage, reserve, &folder);
        if outcome.is_err() && !stage.cleanup() {
            return Ok(Status::CleanupFailed(stage.location()));
        }
        outcome
    }

    fn write_bundle(
        &self,
        control: &Control,
        archive: &Archive,
        stage: &mut Stage,
        reserve: u64,
        folder: &str,
    ) -> Result<Status> {
        if let Some(still) = self.still {
            let clip = &self.clips[0];
            still.write(
                &source(archive, clip, control)?,
                control,
                stage,
                &self.id,
                clip.start,
                reserve,
            )?;
        } else {
            self.write_clips(control, archive, stage, reserve)?;
        }
        stage.dir.sync_all().map_err(|_| WRITE)?;
        self.publish(control, archive, stage, folder, None)
    }

    fn write_clips(
        &self,
        control: &Control,
        archive: &Archive,
        stage: &mut Stage,
        reserve: u64,
    ) -> Result<()> {
        let mut index = stage.create("index.txt")?;
        if reserve != 0 {
            control.space(&index.file, self.total, self.clips.len(), reserve)?;
        }
        writeln!(
            index,
            "Kestrel original recordings\nCamera ID  {}\nClips  {}\nAll times in UTC",
            self.id,
            self.clips.len()
        )
        .map_err(|_| WRITE)?;
        let mut buffer = vec![0_u8; 256 * 1024];
        let mut through = self.clips[0].start;
        for (n, clip) in self.clips.iter().enumerate() {
            control.check()?;
            if n != 0 {
                let remaining = self.total - control.copied.load(Ordering::Relaxed);
                control.space(stage.dir.as_ref(), remaining, self.clips.len() - n, reserve)?;
            }
            let name = filename(n);
            let mut input = source(archive, clip, control)?;
            let mut output = stage.create(&name)?;
            let bytes = clip.metadata().len();
            let digest = copy_clip(
                &mut input,
                &mut output,
                &mut buffer,
                bytes,
                control,
                reserve,
            )?;
            stage.seal_media(&name, &output.file, bytes, &digest, control)?;
            if reserve != 0 {
                control.space(
                    &index.file,
                    self.total - control.copied.load(Ordering::Relaxed),
                    self.clips.len() - n,
                    reserve,
                )?;
            }
            if clip.start > through {
                writeln!(
                    index,
                    "\nGap  {} to {}  ({:.9} seconds)",
                    utc(through)?,
                    utc(clip.start)?,
                    clip.start - through
                )
                .map_err(|_| WRITE)?;
            } else if clip.start < through {
                writeln!(
                    index,
                    "\nOverlap  {} to {}",
                    utc(clip.start)?,
                    utc(through.min(clip.end))?
                )
                .map_err(|_| WRITE)?;
            }
            through = through.max(clip.end);
            writeln!(
                index,
                "\n{name}\nStart  {}\nEnd    {}\nBytes  {bytes}\nSHA-256  {digest}",
                utc(clip.start)?,
                utc(clip.end)?
            )
            .map_err(|_| WRITE)?;
        }
        index.finish_index(stage, control)
    }

    fn publish(
        &self,
        control: &Control,
        archive: &Archive,
        stage: &mut Stage,
        folder: &str,
        bookmark: Option<BookmarkSource>,
    ) -> Result<Status> {
        // Retention can retire an earlier file while we copy a later one.
        // Check every identity and journal row again before making the bundle visible.
        control.check()?;
        let mut current = self.archive(control)?;
        self.prepare_export(&mut current, control)?;
        if !archive.same_archive(&current) {
            return Err(control.source_error());
        }
        for clip in &self.clips {
            control.check()?;
            source(&current, clip, control)?;
        }
        if !same(&self.parent()?, &stage.parent) || !stage.in_place() {
            return Err(DESTINATION);
        }
        control.check()?;
        control.space(stage.dir.as_ref(), 0, 0, self.reserve(&stage.dir)?)?;
        // The probe can block while retention or an imported catalog
        // retires a source. Recheck membership and file identity after it
        // without hashing the entire selection for a third time.
        control.check()?;
        let mut latest = self.archive(control)?;
        self.prepare_export(&mut latest, control)?;
        if !archive.same_archive(&latest) {
            return Err(control.source_error());
        }
        latest
            .recheck_export(&self.clips, || control.check().is_ok())
            .map_err(|_| control.source_error())?;
        // A rename during the space probe preserves the pinned directory
        // identity but may have moved it into a protected tree.
        let path = std::fs::read_link(format!("/proc/self/fd/{}", stage.parent.as_raw_fd()))
            .map_err(|_| DESTINATION)?;
        if !same(&self.checked_parent(&path)?, &stage.parent) {
            return Err(DESTINATION);
        }
        stage.publish(folder, control, || {
            // A restart can rotate the generation without replacing the
            // catalog. Check it after the source and destination checks.
            if let Some(expected) = bookmark {
                if latest
                    .bookmark_source()
                    .map_err(|_| control.source_error())?
                    != expected
                {
                    return Err(crate::review::STALE_BOOKMARK);
                }
            }
            Ok(())
        })?;
        let synced = stage.parent.sync_all().is_ok();
        // A parent directory can move during the space probe or sync.
        // Follow the descriptor that owns the published contents.
        let bundle = stage.location().map(|path| Bundle {
            path,
            pin: stage.dir.clone(),
        });
        Ok(match bundle {
            Some(bundle) if synced => Status::Complete(bundle),
            Some(bundle) => Status::SavedUnsynced(bundle),
            None => Status::SavedUnlocated { synced },
        })
    }
}

// A cancellation can bypass seal_media after any successful short write.
// Keep an independent receipt for just those bytes, including the index.
#[derive(Default)]
struct Prefix {
    hash: Sha256,
    bytes: u64,
}

impl Prefix {
    fn digest(&self) -> String {
        format!("{:x}", self.hash.clone().finalize())
    }
}

struct StageFile {
    file: File,
    prefix: std::rc::Rc<std::cell::RefCell<Prefix>>,
}

impl StageFile {
    fn finish_index(self, stage: &mut Stage, control: &Control) -> Result<()> {
        self.file.sync_all().map_err(|_| WRITE)?;
        let prefix = self.prefix.borrow();
        stage.seal_media(
            "index.txt",
            &self.file,
            prefix.bytes,
            &prefix.digest(),
            control,
        )
    }
}

impl Write for StageFile {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let n = self.file.write(bytes)?;
        let mut prefix = self.prefix.borrow_mut();
        prefix.hash.update(&bytes[..n]);
        prefix.bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

fn source(archive: &Archive, clip: &Clip, control: &Control) -> Result<File> {
    // Reopening a sealed clip can hash the entire file, including during
    // the last publication check. Let Cancel interrupt that work too.
    let file = archive
        .open_clip_active(clip, || control.check().is_ok())
        .map_err(|_| control.source_error())?;
    let now = file.metadata().map_err(|_| control.source_error())?;
    let was = clip.metadata();
    if (now.ctime(), now.ctime_nsec()) != (was.ctime(), was.ctime_nsec()) {
        return Err(control.source_error());
    }
    Ok(file)
}

fn copy_clip(
    input: &mut File,
    output: &mut StageFile,
    buffer: &mut [u8],
    mut left: u64,
    control: &Control,
    reserve: u64,
) -> Result<String> {
    while left != 0 {
        control.check()?;
        let n = left.min(buffer.len() as u64) as usize;
        input
            .read_exact(&mut buffer[..n])
            .map_err(|_| control.source_error())?;
        // A source read can stall while other writers consume space. Check
        // immediately before each bounded write to a shared recording disk.
        if reserve != 0 {
            control.space(&output.file, left, 1, reserve)?;
        }
        control.check()?;
        output.write_all(&buffer[..n]).map_err(|_| WRITE)?;
        control.copied.fetch_add(n as u64, Ordering::Relaxed);
        left -= n as u64;
    }
    if input.read(&mut [0]).map_err(|_| control.source_error())? != 0 {
        return Err(control.source_error());
    }
    control.check()?;
    output.file.sync_all().map_err(|_| WRITE)?;
    Ok(output.prefix.borrow().digest())
}

fn utc(seconds: f64) -> Result<String> {
    let nanos = (seconds.fract().abs() * 1e9).round() as i64;
    let nanos = if seconds < 0.0 { -nanos } else { nanos };
    let secs = (seconds as i64)
        .checked_add(nanos.div_euclid(1_000_000_000))
        .ok_or(INVALID)?;
    let time = glib::DateTime::from_unix_utc(secs)
        .and_then(|d| d.format("%Y-%m-%dT%H:%M:%S"))
        .map_err(|_| INVALID)?;
    Ok(format!("{time}.{:09}Z", nanos.rem_euclid(1_000_000_000)))
}

fn filename(index: usize) -> String {
    format!("{:06}.mp4", index + 1)
}

impl Control {
    fn space(&self, dir: &File, bytes: u64, files: usize, reserve: u64) -> Result<()> {
        let stats = fstatvfs(dir).map_err(|_| DESTINATION)?;
        let available = stats
            .blocks_available()
            .saturating_mul(stats.fragment_size());
        #[cfg(test)]
        let available = self
            .available
            .map_or(available, |read| read(self, dir, files));
        // Allow for the index, the last partial block of each file and some
        // headroom. Each actual write must still handle capacity failures.
        let overhead = (16 << 20) + files as u64 * (stats.fragment_size() + 512);
        if bytes
            .checked_add(overhead)
            .and_then(|n| n.checked_add(reserve))
            .is_none_or(|n| n > available)
        {
            return Err(SPACE);
        }
        Ok(())
    }
}

// A successful space probe cannot reserve an inode, disk blocks or quota.
// Only capacity errors can be retried by omitting an optional incident movie.
fn write_error(error: impl Into<std::io::Error>) -> &'static str {
    match error.into().kind() {
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => SPACE,
        _ => WRITE,
    }
}

fn open_folder(path: &Path) -> Result<File> {
    let how = OpenHow::new()
        .flags(OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC)
        .resolve(ResolveFlag::RESOLVE_NO_SYMLINKS);
    Ok(File::from(
        openat2(AT_FDCWD, path, how).map_err(|_| DESTINATION)?,
    ))
}

// A bind mount can name the root or any subtree of a protected folder.
// Resolve the pinned descriptor in the filesystem's own coordinates, using
// its actual mount ID (a path-prefix lookup cannot distinguish overmounts).
struct VolumePath {
    device: Vec<u8>,
    path: PathBuf,
}

impl VolumePath {
    fn read(dir: &File) -> Result<Self> {
        let fd = dir.as_raw_fd();
        let info =
            std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).map_err(|_| PRIVATE)?;
        let id = info
            .lines()
            .find_map(|line| line.strip_prefix("mnt_id:"))
            .ok_or(PRIVATE)?
            .trim();
        let path = std::fs::read_link(format!("/proc/self/fd/{fd}")).map_err(|_| PRIVATE)?;
        let mounts = std::fs::read("/proc/self/mountinfo").map_err(|_| PRIVATE)?;
        Self::resolve(&mounts, id.as_bytes(), &path)
    }

    fn decode(mut field: &[u8]) -> Result<PathBuf> {
        use std::os::unix::ffi::OsStringExt;

        let mut out = Vec::with_capacity(field.len());
        while let Some((&byte, rest)) = field.split_first() {
            if byte == b'\\' {
                let digits = rest.get(..3).ok_or(PRIVATE)?;
                let value = match digits {
                    b"040" => b' ',
                    b"011" => b'\t',
                    b"012" => b'\n',
                    b"134" => b'\\',
                    _ => return Err(PRIVATE),
                };
                out.push(value);
                field = &rest[3..];
            } else {
                out.push(byte);
                field = rest;
            }
        }
        Ok(PathBuf::from(std::ffi::OsString::from_vec(out)))
    }

    // Saving a different store for next launch does not move the active
    // writer. All supported recorder versions create recorder.lock directly
    // in the store. Protect marked trees even when that writer is offline.
    // Never take either recorder lock, which could interfere with startup.
    fn check_recorders(&self, dir: &File, path: &Path) -> Result<()> {
        let check = |location: &Path| -> Result<()> {
            for parent in location.ancestors() {
                match parent.join("recorder.lock").symlink_metadata() {
                    Ok(marker) if marker.is_file() && marker.uid() == Uid::effective().as_raw() => {
                        return Err(PRIVATE)
                    }
                    Ok(_) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(_) => return Err(PRIVATE),
                }
            }
            Ok(())
        };
        check(path)?;
        // A bind mount can conceal the root marker above a selected
        // subtree. Inspect other visible names for this same directory.
        let mounts = std::fs::read("/proc/self/mountinfo").map_err(|_| PRIVATE)?;
        for line in mounts.split(|b| *b == b'\n') {
            let mut fields = line.split(|b| *b == b' ');
            if fields.nth(2) != Some(self.device.as_slice()) {
                continue;
            }
            let root = Self::decode(fields.next().ok_or(PRIVATE)?)?;
            let Ok(suffix) = self.path.strip_prefix(root) else {
                continue;
            };
            let other = Self::decode(fields.next().ok_or(PRIVATE)?)?.join(suffix);
            if other != path && open_folder(&other).is_ok_and(|folder| same(dir, &folder)) {
                check(&other)?;
            }
        }
        Ok(())
    }

    fn resolve(mounts: &[u8], id: &[u8], path: &Path) -> Result<Self> {
        for line in mounts.split(|b| *b == b'\n') {
            let mut fields = line.split(|b| *b == b' ');
            if fields.next() != Some(id) {
                continue;
            }
            let device = fields.nth(1).ok_or(PRIVATE)?.to_vec();
            let root = Self::decode(fields.next().ok_or(PRIVATE)?)?;
            let mount = Self::decode(fields.next().ok_or(PRIVATE)?)?;
            let relative = path.strip_prefix(mount).map_err(|_| PRIVATE)?;
            return Ok(Self {
                device,
                path: root.join(relative),
            });
        }
        Err(PRIVATE)
    }

    fn under(&self, tree: &Self) -> bool {
        self.device == tree.device && self.path.starts_with(&tree.path)
    }
}

fn trusted_parent(owner: u32, mode: u32) -> bool {
    // Sticky directories prevent other writers from moving our entries,
    // except for the directory owner. Trust only root and this account.
    (owner == Uid::effective().as_raw() || owner == 0) && (mode & 0o022 == 0 || mode & 0o1000 != 0)
}

fn same(left: &File, right: &File) -> bool {
    matches!((left.metadata(), right.metadata()), (Ok(a), Ok(b)) if (a.dev(),a.ino()) == (b.dev(), b.ino()))
}

// Hold both directory descriptors through publication. All generated names
// have a single component. Never remove a replacement directory recursively.
struct Stage {
    parent: File,
    name: String,
    dir: Arc<File>,
    created: Vec<(String, u64, u64)>,
    #[cfg(test)]
    fail_create: Option<(&'static str, Errno)>,
    partial: std::collections::HashMap<String, std::rc::Rc<std::cell::RefCell<Prefix>>>,
    sealed: std::collections::HashMap<String, Option<std::fs::Metadata>>,
    // Completing a cancelled readback can authorize cleanup only.
    cleanup_only: Option<(String, std::fs::Metadata, Inotify)>,
    finished: bool,
}

impl Stage {
    fn open(parent: &File, name: &str) -> Result<File> {
        let flags = OFlag::O_DIRECTORY | OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        Ok(File::from(
            openat(parent, name, flags, Mode::empty()).map_err(|_| DESTINATION)?,
        ))
    }

    fn new(parent: File) -> std::result::Result<Self, Status> {
        Self::create_directory(parent, Self::open)
    }

    fn create_directory(
        parent: File,
        open: impl FnOnce(&File, &str) -> Result<File>,
    ) -> std::result::Result<Self, Status> {
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|_| Status::Failed(WRITE))?;
        let name = format!(".kestrel-{:032x}.partial", u128::from_be_bytes(random));
        mkdirat(&parent, name.as_str(), Mode::S_IRWXU).map_err(|_| Status::Failed(DESTINATION))?;
        let identity = || {
            let info = fstatat(&parent, name.as_str(), AtFlags::AT_SYMLINK_NOFOLLOW).ok()?;
            Some((info.st_dev, info.st_ino))
        };
        let created = identity().ok_or(Status::CleanupFailed(None))?;
        let setup = open(&parent, &name).and_then(|dir| {
            let info = dir.metadata().map_err(|_| DESTINATION)?;
            if (info.dev(), info.ino()) != created {
                return Err(DESTINATION);
            }
            Self::private(&dir, 0o700)?;
            Ok(dir)
        });
        let dir = match setup {
            Ok(dir) => dir,
            Err(error) => {
                if identity() == Some(created)
                    && unlinkat(&parent, name.as_str(), UnlinkatFlags::RemoveDir).is_ok()
                {
                    return Err(Status::Failed(error));
                }
                let path = std::fs::read_link(format!("/proc/self/fd/{}", parent.as_raw_fd()))
                    .ok()
                    .map(|base| base.join(&name))
                    .filter(|p| {
                        p.symlink_metadata()
                            .is_ok_and(|m| m.is_dir() && (m.dev(), m.ino()) == created)
                    });
                return Err(Status::CleanupFailed(path));
            }
        };
        Ok(Self {
            parent,
            name,
            dir: Arc::new(dir),
            created: Vec::new(),
            #[cfg(test)]
            fail_create: None,
            partial: Default::default(),
            sealed: Default::default(),
            cleanup_only: None,
            finished: false,
        })
    }

    fn private(file: &File, mode: u32) -> Result<()> {
        let info = file.metadata().map_err(|_| DESTINATION)?;
        if info.uid() != Uid::effective().as_raw() || info.mode() & 0o777 != mode {
            return Err("Choose a folder on a disk that supports private file permissions.");
        }
        Ok(())
    }

    fn create(&mut self, name: &str) -> Result<StageFile> {
        let flags =
            OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
        let create = || {
            openat(
                self.dir.as_ref(),
                name,
                flags,
                Mode::S_IRUSR | Mode::S_IWUSR,
            )
        };
        #[cfg(test)]
        let mut create = || {
            if let Some((_, error)) = self.fail_create.take_if(|(file, _)| *file == name) {
                return Err(error);
            }
            create()
        };
        let fd = create().map_err(write_error)?;
        let file = File::from(fd);
        let info = file.metadata().map_err(|_| WRITE)?;
        self.created.push((name.to_owned(), info.dev(), info.ino()));
        Self::private(&file, 0o600)?;
        let prefix = std::rc::Rc::default();
        self.partial
            .insert(name.to_owned(), std::rc::Rc::clone(&prefix));
        Ok(StageFile { file, prefix })
    }

    fn seal(&mut self, name: &str, file: &File) -> Result<()> {
        self.partial.remove(name);
        let info = file.metadata().map_err(|_| WRITE)?;
        if info.len() == 0 || !info.is_file() || info.nlink() != 1 {
            return Err(WRITE);
        }
        self.sealed.insert(name.to_owned(), Some(info));
        Ok(())
    }

    fn seal_media(
        &mut self,
        name: &str,
        file: &File,
        bytes: u64,
        digest: &str,
        control: &Control,
    ) -> Result<()> {
        // A failed content check disputes ownership even if the inode
        // still matches. Neither publication nor cleanup may claim it.
        self.partial.remove(name);
        self.sealed.insert(name.to_owned(), None);
        let info = file.metadata().map_err(|_| WRITE)?;
        if !info.is_file() || info.nlink() != 1 || info.len() != bytes {
            return Err(WRITE);
        }
        // Never restart a checksum for cleanup. After cancellation give the
        // current pass at most one second more, checked between bounded
        // reads and after the final read (a filesystem call can stall).
        let budget = std::time::Duration::from_secs(1);
        #[cfg(test)]
        let budget = control.cleanup_budget.unwrap_or(budget);
        let cancelled = std::cell::OnceCell::new();
        let within_budget = || {
            if control.check().is_ok() {
                return true;
            }
            // Keep observing the file until unlink. Same-tick edits after
            // this pass must not inherit its permission to clean up.
            let (start, changes) =
                cancelled.get_or_init(|| (std::time::Instant::now(), Self::watch(file)));
            changes.is_ok() && start.elapsed() < budget
        };
        let hash = kestrel_wall::seal::sha256_while(file, &info, within_budget)
            .map_err(|_| control.check().err().unwrap_or(WRITE))?;
        if !within_budget() || hash != digest {
            return Err(control.check().err().unwrap_or(WRITE));
        }
        if let Some((_, changes)) = cancelled.into_inner() {
            self.cleanup_only = Some((name.to_owned(), info, changes?));
            return Err(CANCELLED);
        }
        self.sealed.insert(name.to_owned(), Some(info));
        control.check()
    }

    fn unchanged(&self, name: &str, original: &std::fs::Metadata) -> bool {
        let path = PathBuf::from(format!("/proc/self/fd/{}", self.dir.as_raw_fd())).join(name);
        std::fs::symlink_metadata(path).is_ok_and(|info| {
            info.is_file() && info.nlink() == 1 && kestrel_wall::seal::unchanged(original, &info)
        })
    }

    fn intact(&self, name: &str) -> bool {
        self.sealed
            .get(name)
            .and_then(Option::as_ref)
            .is_some_and(|original| self.unchanged(name, original))
    }

    fn removable(&self, name: &str) -> bool {
        if self.intact(name) {
            return true;
        }
        self.cleanup_only
            .as_ref()
            .is_some_and(|(file, identity, changes)| {
                file == name
                    && self.unchanged(name, identity)
                    && matches!(changes.read_events(), Err(Errno::EAGAIN))
            })
    }

    fn in_place(&self) -> bool {
        Self::open(&self.parent, &self.name).is_ok_and(|d| same(&d, &self.dir))
    }

    // A same-size write within one filesystem clock tick can leave the
    // same timestamps. Observe writes via the pinned file or directory.
    fn watch(file: &File) -> Result<Inotify> {
        let watch =
            Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK).map_err(|_| WRITE)?;
        let path = format!("/proc/self/fd/{}", file.as_raw_fd());
        watch
            .add_watch(
                path.as_str(),
                Watch::IN_MODIFY
                    | Watch::IN_ATTRIB
                    | Watch::IN_MOVE
                    | Watch::IN_CREATE
                    | Watch::IN_DELETE
                    | Watch::IN_DELETE_SELF
                    | Watch::IN_MOVE_SELF,
            )
            .map_err(|_| WRITE)?;
        Ok(watch)
    }

    fn check_entries(&self, control: &Control) -> Result<()> {
        for (name, _, _) in &self.created {
            control.check()?;
            if !self.intact(name) {
                return Err(WRITE);
            }
        }
        // Renaming the directory publishes every entry. A process running
        // as this user might have left another file in the private stage.
        let dir = format!("/proc/self/fd/{}", self.dir.as_raw_fd());
        let mut entries = std::fs::read_dir(dir).map_err(|_| WRITE)?;
        for _ in &self.created {
            control.check()?;
            let name = entries.next().ok_or(WRITE)?.map_err(|_| WRITE)?.file_name();
            if !self.sealed.contains_key(name.to_str().ok_or(WRITE)?) {
                return Err(WRITE);
            }
        }
        if entries.next().is_some() {
            return Err(WRITE);
        }
        Ok(())
    }

    fn publish(
        &mut self,
        folder: &str,
        control: &Control,
        verify: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if !self.in_place() {
            return Err(DESTINATION);
        }
        let changes = Self::watch(&self.dir)?;
        // Reading the bookmark generation can block. Both an extra entry
        // and an edit to an existing file leave the directory inode intact.
        let checked = self
            .check_entries(control)
            .and_then(|()| control.check())
            .and_then(|()| verify())
            .and_then(|()| self.check_entries(control));
        let in_place = self.in_place();
        // Check even after failure. A write or a lost notification stream
        // disputes ownership for cleanup as well as publication.
        if !matches!(changes.read_events(), Err(Errno::EAGAIN)) {
            for seal in self.sealed.values_mut() {
                *seal = None;
            }
            return Err(WRITE);
        }
        checked?;
        if !in_place {
            return Err(WRITE);
        }
        // A slow final space or identity check can outlive a cancellation.
        control.check()?;
        renameat2(
            &self.parent,
            self.name.as_str(),
            &self.parent,
            folder,
            RenameFlags::RENAME_NOREPLACE,
        )
        .map_err(|error| match error {
            Errno::EEXIST => EXISTS,
            other => write_error(other),
        })?;
        self.finished = true;
        Ok(())
    }

    // Resolve only the already-open directory. Never offer the user a path
    // that now identifies a different directory with the same name.
    fn location(&self) -> Option<PathBuf> {
        let path = std::fs::read_link(format!("/proc/self/fd/{}", self.dir.as_raw_fd())).ok()?;
        let current = std::fs::symlink_metadata(&path).ok()?;
        let pinned = self.dir.metadata().ok()?;
        (current.is_dir() && (current.dev(), current.ino()) == (pinned.dev(), pinned.ino()))
            .then_some(path)
    }

    fn partial_intact(&self, name: &str, dev: u64, ino: u64) -> bool {
        let Some(prefix) = self.partial.get(name) else {
            return false;
        };
        let prefix = prefix.borrow();
        let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
        let Ok(fd) = openat(self.dir.as_ref(), name, flags, Mode::empty()) else {
            return false;
        };
        let file = File::from(fd);
        let Ok(info) = file.metadata() else {
            return false;
        };
        if !info.is_file()
            || info.nlink() != 1
            || (info.dev(), info.ino(), info.len()) != (dev, ino, prefix.bytes)
        {
            return false;
        }
        if prefix.bytes != 0
            && !kestrel_wall::seal::sha256_while(&file, &info, || true)
                .is_ok_and(|hash| hash == prefix.digest())
        {
            return false;
        }
        let path = PathBuf::from(format!("/proc/self/fd/{}", self.dir.as_raw_fd())).join(name);
        path.symlink_metadata()
            .is_ok_and(|now| kestrel_wall::seal::unchanged(&info, &now))
    }

    fn cleanup(&mut self) -> bool {
        if std::mem::replace(&mut self.finished, true) {
            return true;
        }
        // Work under the pinned descriptor, even if the directory was
        // renamed. Never delete a file someone substituted in our stage.
        let mut clean = true;
        for (name, dev, ino) in &self.created {
            match fstatat(
                self.dir.as_ref(),
                name.as_str(),
                AtFlags::AT_SYMLINK_NOFOLLOW,
            ) {
                Ok(stat)
                    if (stat.st_dev, stat.st_ino) == (*dev, *ino)
                        && (self.removable(name) || self.partial_intact(name, *dev, *ino)) =>
                {
                    clean &= unlinkat(self.dir.as_ref(), name.as_str(), UnlinkatFlags::NoRemoveDir)
                        .is_ok();
                }
                Err(Errno::ENOENT) => (),
                _ => clean = false,
            }
        }
        clean
            && self.in_place()
            && unlinkat(&self.parent, self.name.as_str(), UnlinkatFlags::RemoveDir).is_ok()
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        // Best effort during unwinding. Normal failure paths observe the
        // result of cleanup and report incomplete footage to the viewer.
        self.cleanup();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::{
        fs,
        os::unix::fs::symlink,
        time::{Duration, Instant},
    };

    fn ample() -> Control {
        // Exercise the real reserve and overhead arithmetic without
        // requiring 10 GiB of free space on a test runner.
        Control {
            available: Some(|_, _, _| 64 << 30),
            ..Control::default()
        }
    }

    struct Fixture {
        temp: tempfile::TempDir,
        config: Config,
        path: PathBuf,
        destination: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let media = temp.path().join("archive");
            let destination = temp.path().join("copies");
            fs::create_dir(&media).unwrap();
            fs::create_dir(&destination).unwrap();
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&destination, fs::Permissions::from_mode(0o700)).unwrap();
            let path = temp.path().join("demo.toml");
            fs::write(
                &path,
                r#"
                username="private-user"
                password="private-password"
                [[camera]]
                id="gate-1"
                name="Private label"
                url="rtsp://127.0.0.1/private"
                codec="h265"
            "#,
            )
            .unwrap();
            let mut config = Config::load(&path).unwrap();
            config.archive_db = Some(media.join("index.db"));
            config.store = Some(media.clone());
            config.recordings = Some(media.clone());
            let db = Connection::open(media.join("index.db")).unwrap();
            db.execute_batch(
                "CREATE TABLE recordings(camera,path,start_time,end_time);
                 CREATE TABLE motion_clips(camera,path,start_time,end_time,state,bytes,inode,modified);"
            ).unwrap();
            for (name, start, end, data) in [
                ("private-1.mp4", 1.25, 3.5, "abc"),
                ("private-2.mp4", 4.0, 9.25, "defgh"),
            ] {
                let file = media.join(name);
                fs::write(&file, data).unwrap();
                let info = file.metadata().unwrap();
                let stamp = format!("{}-{}", info.mtime(), info.mtime_nsec());
                db.execute(
                    "INSERT INTO recordings VALUES ('gate-1', ?1, ?2, ?3)",
                    (name, start, end),
                )
                .unwrap();
                db.execute(
                    "INSERT INTO motion_clips VALUES ('gate-1', ?1, ?2, ?3, 1, ?4, ?5, ?6)",
                    (name, start, end, info.len(), info.ino(), stamp),
                )
                .unwrap();
            }
            Self {
                temp,
                config,
                path,
                destination,
            }
        }

        fn request(&self, native: bool) -> Request {
            let archive = if native {
                Archive::motion_reader(&self.config)
            } else {
                Archive::imported_reader(&self.config)
            }
            .unwrap();
            let clips = archive.clips(&self.config.camera[0], 0, 20).unwrap();
            assert_eq!(clips.len(), 2);
            Request::new(
                &self.config,
                &self.path,
                native,
                0,
                clips,
                self.destination.clone(),
            )
            .unwrap()
        }

        fn empty(&self) -> bool {
            fs::read_dir(&self.destination).unwrap().next().is_none()
        }
    }

    fn jpeg_fixture(fps: u32) -> (Fixture, PathBuf, Vec<u8>) {
        use gst::prelude::*;
        gst::init().unwrap();
        let f = Fixture::new();
        let source = f.config.store.as_ref().unwrap().join("private-1.mp4");
        let pipe = gst::parse::launch(&format!(
            "videotestsrc num-buffers=10 pattern=blink ! \
             video/x-raw,width=160,height=90,framerate={fps}/1,format=I420 ! \
             x265enc option-string=pools=none:frame-threads=1 tune=zerolatency speed-preset=ultrafast ! \
             h265parse ! mp4mux ! filesink name=output",
        )).unwrap().downcast::<gst::Pipeline>().unwrap();
        pipe.by_name("output")
            .unwrap()
            .set_property("location", source.to_str().unwrap());
        pipe.set_state(gst::State::Playing).unwrap();
        let done = pipe.bus().unwrap().timed_pop_filtered(
            gst::ClockTime::from_seconds(5),
            &[gst::MessageType::Error, gst::MessageType::Eos],
        );
        pipe.set_state(gst::State::Null).unwrap();
        assert!(done.is_some_and(|m| m.type_() == gst::MessageType::Eos));
        let original = fs::read(&source).unwrap();
        let m = source.metadata().unwrap();
        Connection::open(f.config.archive_db.as_ref().unwrap())
            .unwrap()
            .execute(
                "UPDATE motion_clips SET bytes=?,inode=?,modified=? WHERE path='private-1.mp4'",
                (
                    m.len(),
                    m.ino(),
                    format!("{}-{}", m.mtime(), m.mtime_nsec()),
                ),
            )
            .unwrap();

        (f, source, original)
    }

    #[test]
    fn still_saves_the_original_slow_frame_covering_the_playhead() {
        let (f, _, _) = jpeg_fixture(1);
        let mut request = f.request(true);
        request.clips.truncate(1);
        for start in [0., 1.] {
            request
                .select_frame(&f.config.camera[0], start + 0.75, false)
                .unwrap();
            let Status::Complete(path) = request.save(&ample()).unwrap() else {
                panic!()
            };
            let index = fs::read_to_string(path.join("index.txt")).unwrap();
            assert!(index.contains(&format!(
                "Time  {}",
                still::timestamp(1.25 + start).unwrap()
            )));
            assert!(path.join("frame.jpg").is_file());
        }
    }

    #[test]
    fn a_clipped_pts_cannot_make_a_finished_picture_acceptable() {
        let (f, _, _) = jpeg_fixture(5);
        let mut request = f.request(true);
        request.clips.truncate(1);
        // The index extends to 2.25 s, but the last frame ends at 2.0 s.
        for offset in [2., 2.1] {
            request
                .select_frame(&f.config.camera[0], offset, false)
                .unwrap();
            assert_eq!(request.save(&ample()), Err(still::DECODE));
            assert!(f.empty());
        }
    }

    #[test]
    fn still_export_uses_original_pts_in_large_imports() {
        let (f, source, _) = jpeg_fixture(5);
        // Sparse padding in a valid free box, without a half-gigabyte fixture.
        let mut input = File::options().append(true).open(&source).unwrap();
        input.write_all(&(512u32 << 20).to_be_bytes()).unwrap();
        input.write_all(b"free").unwrap();
        input
            .set_len(input.metadata().unwrap().len() - 8 + (512 << 20))
            .unwrap();
        let mut request = f.request(false);
        request.clips.truncate(1);
        request
            .select_frame(&f.config.camera[0], 1.09, false)
            .unwrap();
        let Status::Complete(path) = request.save(&ample()).unwrap() else {
            panic!()
        };
        let index = fs::read_to_string(path.join("index.txt")).unwrap();
        assert!(index.contains(&still::timestamp(1.25 + 1.).unwrap()));
        assert!(!index.contains(&still::timestamp(1.25 + 1.09).unwrap()));
    }

    #[test]
    fn one_verified_jpeg_uses_the_frame_clock_and_preserves_its_source() {
        let (f, source, original) = jpeg_fixture(5);
        let mut request = f.request(true);
        let camera = &f.config.camera[0];
        assert_eq!(request.select_frame(camera, 0.2, true), Err(INVALID));
        request.clips.truncate(1);
        for offset in [f64::NAN, 2.25, -0.2] {
            assert_eq!(request.select_frame(camera, offset, false), Err(INVALID));
        }
        let mut colors = Vec::new();
        for offset in [0.6, 0.8] {
            request.select_frame(camera, offset, true).unwrap();
            let mut limited = ample();
            limited.available = Some(|_, _, _| RECORDING_RESERVE_BYTES + (24 << 20));
            let Status::Complete(path) = request.save(&limited).unwrap() else {
                panic!()
            };
            assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o700);
            let jpeg = path.join("frame.jpg");
            assert_eq!(jpeg.metadata().unwrap().mode() & 0o777, 0o600);
            let digest = format!("{:x}", Sha256::digest(fs::read(&jpeg).unwrap()));
            let index = fs::read_to_string(path.join("index.txt")).unwrap();
            assert!(
                index.contains(&digest)
                    && index.contains(&still::timestamp(1.25 + offset).unwrap())
            );
            assert!(!index.contains("private"));
            let image = gtk::gdk_pixbuf::Pixbuf::from_file(jpeg).unwrap();
            assert_eq!((image.width(), image.height()), (160, 90));
            colors.push(image.read_pixel_bytes()[0]);
            assert_eq!(request.save(&ample()), Err(EXISTS));
            assert_eq!(fs::read(&source).unwrap(), original);
        }
        request.select_frame(camera, 0.75, false).unwrap();
        let Status::Complete(path) = request.save(&ample()).unwrap() else {
            panic!()
        };
        let report = fs::read_to_string(path.join("index.txt")).unwrap();
        // At 5 fps the frame at 0.6 is still on screen at 0.75.
        assert!(
            report.contains(&still::timestamp(1.25 + 0.6).unwrap()),
            "{report}"
        );
        assert_eq!(
            gtk::gdk_pixbuf::Pixbuf::from_file(path.join("frame.jpg"))
                .unwrap()
                .read_pixel_bytes()[0],
            colors[0]
        );
        assert!(colors[0].abs_diff(colors[1]) > 200);
        assert_eq!(
            still::timestamp(1_800_000_000.56).unwrap(),
            "2027-01-15T08:00:00.560Z"
        );
    }

    #[test]
    fn invalid_or_retired_frame_never_publishes_a_partial_folder() {
        gst::init().unwrap();
        let f = Fixture::new();
        let mut request = f.request(true);
        request.clips.truncate(1);
        request
            .select_frame(&f.config.camera[0], 0.25, false)
            .unwrap();
        assert_eq!(request.save(&ample()), Err(still::DECODE));
        assert!(f.empty());
        fs::remove_file(f.config.store.as_ref().unwrap().join("private-1.mp4")).unwrap();
        assert_eq!(request.save(&ample()), Err(SOURCE));
        assert!(f.empty());
    }

    #[test]
    fn original_clips_and_private_utc_index_publish_together() {
        let fixture = Fixture::new();
        let request = fixture.request(true);
        assert!(request.config.camera.is_empty());
        assert!(request.config.username.is_empty() && request.config.password.is_empty());
        let control = ample();
        let Status::Complete(path) = request.save(&control).unwrap() else {
            panic!()
        };
        assert_eq!(
            path.path,
            fixture
                .destination
                .join("Kestrel-gate-1-1970-01-01T00-00-01.250000000Z")
        );
        assert_eq!(control.copied.load(Ordering::Relaxed), 8);
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o700);
        for name in ["index.txt", "000001.mp4", "000002.mp4"] {
            assert_eq!(path.join(name).metadata().unwrap().mode() & 0o777, 0o600);
        }
        assert_eq!(fs::read(path.join("000001.mp4")).unwrap(), b"abc");
        assert_eq!(fs::read(path.join("000002.mp4")).unwrap(), b"defgh");
        let index = fs::read_to_string(path.join("index.txt")).unwrap();
        assert!(index.contains("1970-01-01T00:00:01.250000000Z"));
        assert!(
            index.contains("Gap  1970-01-01T00:00:03.500000000Z to 1970-01-01T00:00:04.000000000Z")
        );
        assert!(index
            .contains("SHA-256  ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"));
        assert!(index.find("000001.mp4").unwrap() < index.find("000002.mp4").unwrap());
        assert!(!index.to_lowercase().contains("private") && !index.contains("rtsp"));
        assert!(!index.contains(fixture.temp.path().to_str().unwrap()));

        // Never replace an existing bundle, even when its name exactly matches.
        fs::write(path.join("000001.mp4"), b"preserved").unwrap();
        let duplicate = ample();
        assert_eq!(request.save(&duplicate), Err(EXISTS));
        assert_eq!(duplicate.copied.load(Ordering::Relaxed), 0);
        assert_eq!(fs::read(path.join("000001.mp4")).unwrap(), b"preserved");
        assert_eq!(fs::read_dir(fixture.destination).unwrap().count(), 1);
    }

    #[test]
    fn withdrawn_or_replaced_second_clip_discards_the_whole_copy() {
        for native in [true, false] {
            let fixture = Fixture::new();
            let request = fixture.request(native);
            let db = Connection::open(fixture.config.archive_db.as_ref().unwrap()).unwrap();
            db.execute_batch(if native {
                "UPDATE motion_clips SET state=2 WHERE path='private-2.mp4'"
            } else {
                "DELETE FROM recordings WHERE path='private-2.mp4'"
            })
            .unwrap();
            let control = ample();
            assert_eq!(request.save(&control), Err(SOURCE));
            assert_eq!(control.copied.load(Ordering::Relaxed), 3);
            assert!(fixture.empty());
        }
        let fixture = Fixture::new();
        let request = fixture.request(false);
        let path = &request.clips[1].path;
        let other = path.with_extension("new");
        fs::write(&other, "12345").unwrap();
        fs::rename(other, path).unwrap();
        assert_eq!(request.save(&ample()), Err(SOURCE));
        assert!(fixture.empty());
    }

    #[test]
    fn no_copy_inside_recordings_config_or_linked_directories() {
        let fixture = Fixture::new();
        let mut request = fixture.request(false);
        let root = fixture.temp.path();
        for relative in [
            "archive/nested",
            "demo.toml.motion-zones",
            "demo.toml.web-access",
        ] {
            request.destination = root.join(relative);
            fs::create_dir_all(&request.destination).unwrap();
            assert_eq!(request.save(&ample()), Err(PRIVATE));
        }
        let linked = root.join("alias");
        symlink(root, &linked).unwrap();
        request.destination = linked.join("copies");
        assert_eq!(request.save(&ample()), Err(DESTINATION));
        request.destination = root.join("config/nested");
        fs::create_dir_all(&request.destination).unwrap();
        request.config_path = root.join("config/cameras.toml");
        fs::copy(fixture.path, &request.config_path).unwrap();
        assert_eq!(request.save(&ample()), Err(PRIVATE));
        assert_eq!(fs::read_dir(request.destination).unwrap().count(), 0);
    }

    #[test]
    fn cancellation_and_insufficient_space_leave_no_bundle() {
        let fixture = Fixture::new();
        let mut request = fixture.request(true);
        let control = ample();
        control.cancelled.store(true, Ordering::Relaxed);
        assert_eq!(request.save(&control), Err(CANCELLED));
        request.total = u64::MAX;
        assert_eq!(request.save(&ample()), Err(SPACE));
        assert_eq!(
            ample().space(&request.parent().unwrap(), 1, 1, u64::MAX),
            Err(SPACE)
        );
        assert!(fixture.empty());
    }

    #[test]
    fn publication_withdrawn_during_final_probe_discards_the_copy() {
        for native in [false, true] {
            let fixture = Fixture::new();
            let request = fixture.request(native);
            let mut control = ample();
            control.available = Some(|_, dir, files| {
                if files == 0 {
                    let stage =
                        fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd())).unwrap();
                    let db = Connection::open(
                        stage.parent().unwrap().with_file_name("archive/index.db"),
                    )
                    .unwrap();
                    db.execute_batch("DELETE FROM recordings; UPDATE motion_clips SET state=2;")
                        .unwrap();
                }
                64 << 30
            });
            assert_eq!(request.save(&control), Err(SOURCE));
            assert_eq!(control.copied.load(Ordering::Relaxed), 8);
            assert!(fixture.empty());
        }
    }

    #[test]
    fn unverified_configured_mount_does_not_waive_reserve() {
        let fixture = Fixture::new();
        let mut request = fixture.request(false);
        let parent = request.parent().unwrap();
        request.config.store = Some(PathBuf::from("/proc"));
        request.config.store_uuid = Some("00000000-0000-0000-0000-000000000000".into());
        assert_eq!(request.reserve(&parent), Ok(RECORDING_RESERVE_BYTES));
    }

    #[test]
    fn cancellation_during_the_final_space_probe_does_not_publish() {
        let fixture = Fixture::new();
        let request = fixture.request(true);
        let mut control = ample();
        control.available = Some(|control, _, files| {
            if files == 0 {
                control.cancelled.store(true, Ordering::Relaxed);
            }
            64 << 30
        });
        assert_eq!(request.save(&control), Err(CANCELLED));
        assert_eq!(control.copied.load(Ordering::Relaxed), 8);
        assert!(fixture.empty());
    }

    #[test]
    fn blocked_cleanup_returns_a_verified_directory_and_preserves_other_files() {
        let fixture = Fixture::new();
        let mut control = ample();
        control.available = Some(|control, dir, files| {
            if files == 0 {
                let path = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
                fs::rename(path.join("000001.mp4"), path.join("moved")).unwrap();
                fs::write(path.join("000001.mp4"), b"someone else's file").unwrap();
                control.cancelled.store(true, Ordering::Relaxed);
            }
            64 << 30
        });
        let result = fixture.request(true).save(&control).unwrap();
        let Status::CleanupFailed(Some(path)) = result else {
            panic!("{result:?}")
        };
        assert_eq!(
            path.parent().unwrap(),
            fixture.destination.canonicalize().unwrap()
        );
        assert_eq!(
            fs::read(path.join("000001.mp4")).unwrap(),
            b"someone else's file"
        );
        assert_eq!(fs::read(path.join("moved")).unwrap(), b"abc");
        assert!(!path.join("000002.mp4").exists());
        assert!(!path.join("index.txt").exists());
    }

    #[test]
    fn a_parent_moved_into_the_archive_during_the_space_probe_is_rejected() {
        let fixture = Fixture::new();
        let mut control = ample();
        control.available = Some(|_, dir, files| {
            if files == 0 {
                let stage = fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd())).unwrap();
                let parent = stage.parent().unwrap();
                fs::rename(parent, parent.with_file_name("archive").join("moved")).unwrap();
            }
            64 << 30
        });
        assert_eq!(fixture.request(true).save(&control), Err(PRIVATE));
        let moved = fixture.temp.path().join("archive/moved");
        assert!(fs::read_dir(moved).unwrap().next().is_none());
    }

    #[test]
    fn a_parent_renamed_during_publication_reports_its_current_location() {
        let fixture = Fixture::new();
        let mut control = ample();
        control.available = Some(|_, dir, files| {
            if files == 0 {
                let stage = fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd())).unwrap();
                let parent = stage.parent().unwrap();
                fs::rename(parent, parent.with_file_name("moved")).unwrap();
                fs::create_dir(parent).unwrap();
            }
            64 << 30
        });
        let Status::Complete(path) = fixture.request(true).save(&control).unwrap() else {
            panic!()
        };
        assert_eq!(
            path.parent().unwrap(),
            fixture.destination.with_file_name("moved")
        );
        assert!(path.join("index.txt").is_file());
        assert!(fixture.empty());
    }

    #[test]
    fn shared_disk_space_loss_stops_before_the_next_write() {
        let mut control = ample();
        control.available = Some(|control, _, _| {
            if control.copied.load(Ordering::Relaxed) == 0 {
                64 << 30
            } else {
                RECORDING_RESERVE_BYTES
            }
        });
        let fixture = Fixture::new();
        let mut input = File::open(fixture.config.store.unwrap().join("private-1.mp4")).unwrap();
        let mut stage = Stage::new(File::open(&fixture.destination).unwrap()).unwrap();
        let mut output = stage.create("000001.mp4").unwrap();
        assert_eq!(
            copy_clip(
                &mut input,
                &mut output,
                &mut [0; 2],
                3,
                &control,
                RECORDING_RESERVE_BYTES
            ),
            Err(SPACE)
        );
        assert_eq!(output.file.metadata().unwrap().len(), 2);
    }

    #[test]
    fn checked_profile_on_another_volume_does_not_prove_the_writer_moved() {
        let fixture = Fixture::new();
        use std::os::unix::fs::PermissionsExt;
        let other = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/dev/shm")
            .unwrap();
        let mut request = fixture.request(false);
        request.config.store = Some(other.path().to_owned());
        let parent = request.parent().unwrap();
        let store = kestrel_wall::storage::Location::for_recorder(&request.config).unwrap();
        request.config.store_identity = Some(store.identity().unwrap());
        assert_eq!(request.reserve(&parent), Ok(RECORDING_RESERVE_BYTES));
    }

    #[test]
    fn long_camera_names_keep_the_complete_id_in_their_digest() {
        let prefix = "a".repeat(64);
        assert_eq!(camera_slug(&prefix), prefix);
        assert_ne!(
            camera_slug(&format!("{prefix}1")),
            camera_slug(&format!("{prefix}2"))
        );
    }

    #[test]
    fn long_profile_names_protect_the_real_zone_folder() {
        let fixture = Fixture::new();
        let mut request = fixture.request(false);
        request.config_path = fixture.path.with_file_name("a".repeat(251));
        fs::copy(&fixture.path, &request.config_path).unwrap();
        request.parent().unwrap();
        let sidecar = kestrel_wall::zones::settings_path(&request.config_path, "cam");
        request.destination = sidecar.parent().unwrap().join("other");
        fs::create_dir_all(&request.destination).unwrap();
        assert_eq!(request.parent().unwrap_err(), PRIVATE);
    }

    #[test]
    fn a_lost_output_during_the_final_space_probe_cannot_be_published() {
        let fixture = Fixture::new();
        let mut control = ample();
        control.available = Some(|_, dir, files| {
            if files == 0 {
                let path = PathBuf::from(format!("/proc/self/fd/{}/000001.mp4", dir.as_raw_fd()));
                fs::remove_file(path).unwrap();
            }
            64 << 30
        });
        assert_eq!(fixture.request(false).save(&control), Err(WRITE));
        assert!(fixture.empty());
    }

    #[test]
    fn an_import_viewer_cannot_export_into_a_newly_configured_store() {
        let fixture = Fixture::new();
        let request = Request {
            still: None,
            config: Config::load(&fixture.path).unwrap(),
            config_path: fixture.path.clone(),
            native: false,
            id: "gate-1".into(),
            clips: Vec::new(),
            destination: fixture.destination.clone(),
            total: 0,
        };
        let new_profile = format!(
            "store='{}'\n{}",
            fixture.destination.display(),
            fs::read_to_string(&fixture.path).unwrap()
        );
        fs::write(&fixture.path, new_profile).unwrap();
        assert_eq!(
            Config::load(&fixture.path).unwrap().store.as_ref(),
            Some(&fixture.destination)
        );
        assert_eq!(request.parent().unwrap_err(), STORAGE_CHANGED);
        assert!(fixture.empty());
    }

    #[test]
    fn a_recorder_using_last_launches_store_protects_only_its_tree() {
        let fixture = Fixture::new();
        let root = fixture.temp.path().join("old");
        let child = root.join("day");
        fs::create_dir_all(&child).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&child, fs::Permissions::from_mode(0o700)).unwrap();
        let mut request = fixture.request(false);
        request.destination = child.clone();
        let lock = File::create(root.join("recorder.lock")).unwrap();
        lock.try_lock().unwrap();
        fs::write(root.join("index.db"), []).unwrap();
        assert!(matches!(request.parent(), Err(PRIVATE)));
        request.destination = fixture.destination.clone();
        assert!(request.parent().is_ok());
        // Recorder startup after the first check also blocks publication.
        let mut control = ample();
        control.available = Some(|_, dir, files| {
            if files == 0 {
                let path = fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd())).unwrap();
                let parent = path.parent().unwrap();
                File::create(parent.join("recorder.lock")).unwrap();
                File::create(parent.join("index.db")).unwrap();
            }
            64 << 30
        });
        assert_eq!(request.save(&control), Err(PRIVATE));
        assert_eq!(fs::read_dir(&fixture.destination).unwrap().count(), 2);
    }

    #[test]
    fn shared_disk_reserve_applies_at_publish_time() {
        let fixture = Fixture::new();
        let mut control = ample();
        control.available = Some(|_, _, files| {
            if files == 0 {
                RECORDING_RESERVE_BYTES
            } else {
                64 << 30
            }
        });
        assert_eq!(fixture.request(false).save(&control), Err(SPACE));
        assert!(fixture.empty());
    }

    #[test]
    fn reserve_applies_to_shared_storage_without_a_uuid() {
        let fixture = Fixture::new();
        for native in [true, false] {
            let mut request = fixture.request(native);
            let parent = request.parent().unwrap();
            assert_eq!(request.reserve(&parent), Ok(10 << 30));
            request.config.store_uuid = Some("fixture".into());
            assert_eq!(request.reserve(&parent), Ok(10 << 30));
            request.config.store = None;
            assert_eq!(request.reserve(&parent), Ok(0));
        }
    }

    #[test]
    fn archive_errors_respect_cancel_without_hiding_active_failures() {
        let fixture = Fixture::new();
        let request = fixture.request(false);
        let control = ample();
        fs::remove_file(fixture.config.archive_db.as_ref().unwrap()).unwrap();
        assert_eq!(request.archive(&control).err(), Some(SOURCE));
        control.cancelled.store(true, Ordering::Relaxed);
        assert_eq!(request.archive(&control).err(), Some(CANCELLED));
        assert_eq!(control.source_error(), CANCELLED);
    }

    #[test]
    fn symlinked_recording_root_still_protects_a_nested_mount() {
        let fixture = Fixture::new();
        let mut request = fixture.request(false);
        let link = fixture.temp.path().join("imported");
        std::os::unix::fs::symlink("/dev", &link).unwrap();
        request.config.recordings = Some(link);
        let nested = tempfile::tempdir_in("/dev/shm").unwrap();
        assert_eq!(request.checked_parent(nested.path()).unwrap_err(), PRIVATE);
        assert!(request.parent().is_ok());
    }

    #[test]
    fn a_modified_index_is_neither_published_nor_deleted() {
        let fixture = Fixture::new();
        let mut control = ample();
        control.available = Some(|worker, file, _| {
            let path = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
            if path.ends_with("index.txt") && worker.copied.load(Ordering::Relaxed) > 0 {
                use std::os::unix::fs::FileExt;
                file.write_all_at(b"altered", 0).unwrap();
            }
            64 << 30
        });
        let result = fixture.request(true).save(&control).unwrap();
        let Status::CleanupFailed(Some(path)) = result else {
            panic!("{result:?}")
        };
        assert!(fs::read(path.join("index.txt"))
            .unwrap()
            .starts_with(b"altered"));
        assert!(!path.join("000001.mp4").exists());
    }

    #[test]
    fn cancelled_readback_never_restarts_after_the_cleanup_deadline() {
        let fixture = Fixture::new();
        let mut control = ample();
        control.cleanup_budget = Some(Duration::ZERO);
        control.available = Some(|control, file, _| {
            let path = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
            // Cancel immediately before the last file is sealed. With no
            // budget left, even a small correct file must not be claimed.
            if path.ends_with("index.txt") && control.copied.load(Ordering::Relaxed) == 8 {
                control.cancelled.store(true, Ordering::Relaxed);
            }
            64 << 30
        });
        let result = fixture.request(true).save(&control);
        let Ok(Status::CleanupFailed(Some(path))) = result else {
            panic!("{result:?}");
        };
        assert!(path.join("index.txt").is_file());
        assert!(!path.join("000001.mp4").exists());
        assert!(!path.join("000002.mp4").exists());
        assert_eq!(fs::read_dir(&fixture.destination).unwrap().count(), 1);
    }

    #[test]
    fn a_bookmark_callback_cannot_publish_changed_or_extra_files() {
        for (edit, reject) in [(false, false), (true, false), (true, true)] {
            let fixture = Fixture::new();
            let mut stage = Stage::new(File::open(&fixture.destination).unwrap()).unwrap();
            let name = "000001.mp4";
            let mut file = stage.create(name).unwrap();
            file.write_all(b"source").unwrap();
            stage.seal(name, &file.file).unwrap();
            let changed =
                fixture
                    .destination
                    .join(&stage.name)
                    .join(if edit { name } else { "extra" });
            let result = stage.publish("bundle", &ample(), || {
                fs::write(&changed, b"edited").unwrap();
                if reject {
                    return Err(SOURCE);
                }
                Ok(())
            });
            assert_eq!(result, Err(WRITE));
            assert!(!fixture.destination.join("bundle").exists());
            assert!(!stage.cleanup());
            assert_eq!(fs::read(changed).unwrap(), b"edited");
        }
    }

    #[test]
    fn a_cancelled_readback_only_cleans_the_unchanged_staged_payload() {
        for change in ["none", "edit", "replace"] {
            let fixture = Fixture::new();
            let mut stage = Stage::new(File::open(&fixture.destination).unwrap()).unwrap();
            let name = "000001.mp4";
            let mut file = stage.create(name).unwrap();
            file.write_all(b"source").unwrap();
            let digest = format!("{:x}", Sha256::digest(b"source"));
            let path = fixture.destination.join(&stage.name).join(name);
            let control = ample();
            control.cancelled.store(true, Ordering::Relaxed);
            assert_eq!(
                stage.seal_media(name, &file.file, 6, &digest, &control),
                Err(CANCELLED)
            );
            // Even restarting the operation must never turn the cleanup
            // permission into a publication seal.
            assert_eq!(stage.publish("bundle", &ample(), || Ok(())), Err(WRITE));
            if change == "replace" {
                fs::remove_file(&path).unwrap();
                fs::write(&path, b"source").unwrap();
            } else if change == "edit" {
                fs::write(&path, b"edited").unwrap();
            }
            assert_eq!(stage.cleanup(), change == "none");
            assert_eq!(path.exists(), change != "none");
        }
    }

    #[test]
    fn interrupted_writes_clean_only_the_bytes_we_wrote() {
        for name in [
            "000001.mp4",
            "frame.jpg",
            "index.txt",
            "manifest.json",
            "index.html",
        ] {
            for edited in [false, true] {
                let fixture = Fixture::new();
                let mut stage = Stage::new(File::open(&fixture.destination).unwrap()).unwrap();
                let mut file = stage.create(name).unwrap();
                file.write_all(b"prefix").unwrap();
                let path = fixture.destination.join(&stage.name).join(name);
                if edited {
                    fs::write(&path, b"edited").unwrap();
                }
                // A cancellation or failed write returns before seal_media.
                drop(file);
                assert_eq!(stage.cleanup(), !edited, "{name}");
                if edited {
                    assert_eq!(fs::read(path).unwrap(), b"edited");
                } else {
                    assert!(fixture.empty());
                }
            }
        }
    }

    #[test]
    fn cancelled_readback_can_clean_untouched_output_only() {
        for name in ["000001.mp4", "frame.jpg", "index.txt"] {
            let fixture = Fixture::new();
            let mut stage = Stage::new(File::open(&fixture.destination).unwrap()).unwrap();
            let mut file = stage.create(name).unwrap();
            let bytes = vec![7; 130_000];
            file.write_all(&bytes).unwrap();
            file.file.sync_all().unwrap();
            let digest = format!("{:x}", Sha256::digest(&bytes));
            let control = ample();
            control.cancelled.store(true, Ordering::Relaxed);
            assert_eq!(
                stage.seal_media(name, &file.file, bytes.len() as u64, &digest, &control),
                Err(CANCELLED)
            );
            assert_eq!(stage.publish("bundle", &control, || Ok(())), Err(CANCELLED));
            assert!(stage.cleanup(), "{name}");
            assert!(fixture.empty());
        }
    }

    #[test]
    fn a_cancelled_checksum_cannot_authorize_deleting_an_edit() {
        let fixture = Fixture::new();
        let mut stage = Stage::new(File::open(&fixture.destination).unwrap()).unwrap();
        let name = "000001.mp4";
        let mut file = stage.create(name).unwrap();
        file.write_all(b"source").unwrap();
        let digest = format!("{:x}", Sha256::digest(b"source"));
        let path = fixture.destination.join(&stage.name).join(name);
        fs::write(&path, b"edited").unwrap();
        let control = ample();
        control.cancelled.store(true, Ordering::Relaxed);
        assert_eq!(
            stage.seal_media(name, &file.file, 6, &digest, &control),
            Err(CANCELLED)
        );
        assert!(!stage.cleanup());
        assert_eq!(fs::read(&path).unwrap(), b"edited");
    }

    #[test]
    fn in_place_edits_before_sealing_are_never_published_or_deleted() {
        for name in ["frame.jpg", "000001.mp4"] {
            let fixture = Fixture::new();
            let mut stage = Stage::new(File::open(&fixture.destination).unwrap()).unwrap();
            let mut file = stage.create(name).unwrap();
            file.write_all(b"source").unwrap();
            file.file.sync_all().unwrap();
            let digest = format!("{:x}", Sha256::digest(b"source"));
            let path = fixture.destination.join(&stage.name).join(name);
            fs::write(&path, b"edited").unwrap();
            assert_eq!(
                stage.seal_media(name, &file.file, 6, &digest, &ample()),
                Err(WRITE)
            );
            assert_eq!(stage.publish("bundle", &ample(), || Ok(())), Err(WRITE));
            assert!(!stage.cleanup());
            assert_eq!(fs::read(&path).unwrap(), b"edited");
        }
    }

    #[test]
    fn staging_requires_trusted_ownership_and_rename_protection() {
        let uid = Uid::effective().as_raw();
        assert!(trusted_parent(uid, 0o700));
        assert!(trusted_parent(0, 0o1777));
        assert!(!trusted_parent(uid, 0o775));
        assert!(!trusted_parent(uid, 0o777));
        assert!(!trusted_parent(uid.wrapping_add(1).max(1), 0o1777));
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new();
        fs::set_permissions(&fixture.destination, fs::Permissions::from_mode(0o770)).unwrap();
        assert!(fixture.request(false).parent().is_err());
        assert!(fixture.empty());
    }

    #[test]
    fn mount_aliases_cover_subtrees_but_allow_siblings() {
        let mounts = br"10 0 8:1 / / rw
11 10 8:1 /private\040data/video /alias rw
12 10 8:1 /private\040data/video/camera /other rw
13 10 9:1 / /second rw";
        let tree = VolumePath::resolve(mounts, b"10", Path::new("/private data/video")).unwrap();
        for (id, name, blocked) in [
            ("11", "/alias", true),
            ("12", "/other/day", true),
            ("10", "/private data/video-backup", false),
            ("13", "/second/private data/video", false),
        ] {
            assert_eq!(
                VolumePath::resolve(mounts, id.as_bytes(), Path::new(name))
                    .unwrap()
                    .under(&tree),
                blocked
            );
        }
        assert!(VolumePath::resolve(mounts, b"12", Path::new("/unrelated")).is_err());
    }

    #[test]
    fn timed_out_location_check_releases_the_caller_before_the_disk() {
        use std::sync::mpsc;
        static SLOTS: Semaphore = Semaphore::const_new(2);
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                context.block_on(async {
                    let (release, waiting) = mpsc::channel();
                    let blocked = Bundle::check_location(
                        &SLOTS,
                        Duration::from_millis(30),
                        move || waiting.recv_timeout(Duration::from_secs(3)).is_ok(),
                        || {},
                    )
                    .await;
                    assert!(blocked.unwrap_err().contains("timed out"));
                    assert!(
                        Bundle::check_location(&SLOTS, Duration::from_secs(2), || true, || {})
                            .await
                            .is_ok()
                    );
                    assert_eq!(SLOTS.available_permits(), 1);
                    let _last = SLOTS.try_acquire().unwrap();
                    assert!(
                        Bundle::check_location(&SLOTS, Duration::from_secs(2), || true, || {})
                            .await
                            .unwrap_err()
                            .contains("still running")
                    );
                    // A stale success on the slow disk can arrive only after the
                    // healthy disk has been checked.
                    assert!(release.send(()).is_ok());
                })
            })
            .unwrap();
    }

    #[test]
    fn late_folder_success_stays_a_timeout_after_the_worker_finishes() {
        use std::sync::mpsc;
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                context.block_on(async {
                    let (release, waiting) = mpsc::channel();
                    let late = Bundle::check_location(
                        &LOCATION_CHECKS,
                        Duration::from_millis(30),
                        move || waiting.recv_timeout(Duration::from_secs(3)).is_ok(),
                        || release.send(()).unwrap(),
                    )
                    .await;
                    let invalid = Bundle::check_location(
                        &LOCATION_CHECKS,
                        Duration::from_secs(3),
                        || false,
                        || {},
                    )
                    .await;
                    assert!(late.unwrap_err().contains("timed out"));
                    assert!(invalid.unwrap_err().contains("Could not verify"));
                })
            })
            .unwrap();
    }

    #[test]
    fn a_late_folder_reply_is_rejected_when_gtk_dispatches_both_together() {
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let task = context.spawn_local(Bundle::check_location(
                    &LOCATION_CHECKS,
                    Duration::from_millis(30),
                    || {
                        thread::sleep(Duration::from_millis(60));
                        true
                    },
                    || {},
                ));
                context.iteration(false);
                thread::sleep(Duration::from_millis(100));
                assert!(context
                    .block_on(task)
                    .unwrap()
                    .unwrap_err()
                    .contains("timed out"));
            })
            .unwrap();
    }

    #[test]
    fn open_folder_rejects_a_replacement_at_the_published_name() {
        let fixture = Fixture::new();
        let Status::Complete(bundle) = fixture.request(true).save(&ample()).unwrap() else {
            panic!()
        };
        assert!(bundle.verified());
        fs::rename(&bundle.path, bundle.with_file_name("moved")).unwrap();
        fs::create_dir(&bundle.path).unwrap();
        assert!(!bundle.verified());
    }

    #[test]
    fn failed_stage_open_cleans_up_only_its_original_empty_directory() {
        let fixture = Fixture::new();
        let dir = || File::open(&fixture.destination).unwrap();
        assert!(matches!(
            Stage::create_directory(dir(), |_, _| Err(DESTINATION)),
            Err(Status::Failed(DESTINATION))
        ));
        assert!(fixture.empty());
        let failed = Stage::create_directory(dir(), |_, name| {
            fs::write(fixture.destination.join(name).join("keep"), b"test").unwrap();
            Err(DESTINATION)
        });
        let Err(Status::CleanupFailed(Some(location))) = failed else {
            panic!()
        };
        assert_eq!(fs::read(location.join("keep")).unwrap(), b"test");
        fs::remove_file(location.join("keep")).unwrap();
        fs::remove_dir(location).unwrap();
        let moved = fixture.destination.join("moved");
        assert!(matches!(
            Stage::create_directory(dir(), |_, name| {
                let path = fixture.destination.join(name);
                fs::rename(&path, &moved).unwrap();
                fs::create_dir(&path).unwrap();
                Err(DESTINATION)
            }),
            Err(Status::CleanupFailed(None))
        ));
        assert_eq!(fs::read_dir(&fixture.destination).unwrap().count(), 2);
    }

    #[test]
    fn an_unexpected_file_is_neither_published_nor_removed() {
        let fixture = Fixture::new();
        let mut stage = Stage::new(File::open(&fixture.destination).unwrap()).unwrap();
        let mut index = stage.create("index.txt").unwrap();
        index.write_all(b"index").unwrap();
        index.finish_index(&mut stage, &ample()).unwrap();
        let dir = fixture.destination.join(&stage.name);
        fs::write(dir.join("unexpected"), b"private").unwrap();
        assert_eq!(stage.publish("bundle", &ample(), || Ok(())), Err(WRITE));
        assert!(!fixture.destination.join("bundle").exists());
        assert!(!stage.cleanup());
        assert!(!dir.join("index.txt").exists());
        assert_eq!(fs::read(dir.join("unexpected")).unwrap(), b"private");
    }

    #[test]
    fn publish_never_replaces_an_empty_directory_created_during_a_copy() {
        let fixture = Fixture::new();
        let mut stage = Stage::new(File::open(&fixture.destination).unwrap()).unwrap();
        let path = fixture.destination.join("late");
        fs::create_dir(&path).unwrap();
        let ino = path.metadata().unwrap().ino();
        assert_eq!(stage.publish("late", &ample(), || Ok(())), Err(EXISTS));
        drop(stage);
        assert_eq!(path.metadata().unwrap().ino(), ino);
        assert_eq!(fs::read_dir(fixture.destination).unwrap().count(), 1);
    }

    #[test]
    fn cleanup_never_follows_a_replacement_stage() {
        let fixture = Fixture::new();
        let mut stage = Stage::new(File::open(&fixture.destination).unwrap()).unwrap();
        stage.create("index.txt").unwrap();
        let path = fixture.destination.join(&stage.name);
        let moved = fixture.destination.join("moved");
        fs::rename(&path, &moved).unwrap();
        let replacement = fixture.temp.path().join("other");
        fs::create_dir(&replacement).unwrap();
        fs::write(replacement.join("index.txt"), "untouched").unwrap();
        symlink(&replacement, &path).unwrap();
        assert!(!stage.in_place());
        drop(stage);
        assert!(path.is_symlink());
        assert_eq!(fs::read(path.join("index.txt")).unwrap(), b"untouched");
        assert_eq!(fs::read_dir(moved).unwrap().count(), 0);
    }

    #[test]
    fn one_worker_cancels_cleanly_then_allows_another_imported_copy() {
        let fixture = Fixture::new();
        let req = fixture.request(false);
        let start = || Job::launch(req.clone(), ample());
        // Block the first source recheck after creating the stage, without
        // depending on the speed of the test disk or copying large fixtures.
        let db = Connection::open(fixture.config.archive_db.as_ref().unwrap()).unwrap();
        db.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let active = start().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while fixture.empty() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(start().is_err());
        active.cancel();
        db.execute_batch("ROLLBACK").unwrap();
        while matches!(active.status(), Status::Copying { .. }) {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(active.status(), Status::Cancelled);
        assert!(fixture.empty());

        let job = start().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match job.status() {
                Status::Copying { copied, total } => {
                    assert!(copied <= total && total == 8);
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(5));
                }
                Status::Complete(path) => {
                    assert_eq!(fs::read(path.join("000001.mp4")).unwrap(), b"abc");
                    break;
                }
                status => panic!("{status:?}"),
            }
        }
    }
}
