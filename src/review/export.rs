//! Explicit local copy only. The worker owns a fixed selection and never
//! starts a decoder, requests a camera stream, or writes to either archive.
use crate::model::{Archive, Clip, Config};
use kestrel_wall::RECORDING_RESERVE_BYTES;
use nix::{
    errno::Errno,
    fcntl::{
        openat, openat2, renameat2, AtFlags, OFlag, OpenHow, RenameFlags, ResolveFlag, AT_FDCWD,
    },
    sys::{
        stat::{fstatat, mkdirat, Mode},
        statvfs::fstatvfs,
    },
    unistd::{unlinkat, Uid, UnlinkatFlags},
};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, OnceLock,
    },
    thread::{self, JoinHandle},
};

type Result<T> = std::result::Result<T, &'static str>;
const CANCELLED: &str = "Copy cancelled";
const SOURCE: &str = "The recording changed or expired. Refresh the archive and try again.";
const DESTINATION: &str = "Choose a writable local folder without symbolic links.";
const PRIVATE: &str = "Choose a folder outside the recording and configuration folders.";
const WRITE: &str = "Could not save the copy. Check the destination and available space.";
const SPACE: &str = "There is not enough free space for this copy.";
const INVALID: &str = "Choose an available recording to copy.";
const EXISTS: &str = "A copy already exists. Choose another folder.";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Status {
    Copying { copied: u64, total: u64 },
    Complete(PathBuf),
    SavedUnsynced(PathBuf),
    Cancelled,
    Failed(&'static str),
}

#[derive(Default)]
struct Control {
    cancelled: AtomicBool,
    copied: AtomicU64,
    result: OnceLock<Status>,
}

impl Control {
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

pub(super) struct Job {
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
        clips: Vec<Clip>,
        destination: PathBuf,
    ) -> Result<Self> {
        let request = Request::new(cfg, config_path, native, camera, clips, destination)?;
        if BUSY.swap(true, Ordering::Acquire) {
            return Err("A copy is already in progress.");
        }
        let permit = Permit;
        let total = request.total;
        let control = Arc::new(Control::default());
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

struct Request {
    config: Config,
    config_path: PathBuf,
    native: bool,
    id: String,
    clips: Vec<Clip>,
    destination: PathBuf,
    total: u64,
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
            motion_only: cfg.motion_only,
            retention_hours: None,
            thumbnails: cfg.thumbnails.clone(),
            recordings: cfg.recordings.clone(),
        };
        Ok(Self {
            config,
            config_path: config_path.to_owned(),
            native,
            id: id.clone(),
            clips,
            destination,
            total,
        })
    }

    fn archive(&self) -> Result<Archive> {
        if self.native {
            Archive::motion_reader(&self.config)
        } else {
            Archive::imported_reader(&self.config)
        }
        .map_err(|_| SOURCE)
    }

    fn parent(&self) -> Result<File> {
        let path = &self.destination;
        if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
            return Err(DESTINATION);
        }
        let how = OpenHow::new()
            .flags(OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC)
            .resolve(ResolveFlag::RESOLVE_NO_SYMLINKS);
        let dir = File::from(openat2(AT_FDCWD, path, how).map_err(|_| DESTINATION)?);
        let info = dir.metadata().map_err(|_| DESTINATION)?;
        // Other accounts must not be able to rename a stage in a public folder.
        if !trusted_parent(info.uid(), info.mode()) {
            return Err("Choose a folder you own where other users cannot rename files.");
        }
        let config = self.config_path.canonicalize().map_err(|_| PRIVATE)?;
        let parent = config.parent().ok_or(PRIVATE)?;
        // A loose cameras.toml need not prevent saving in a sibling folder.
        // Keep dedicated configuration trees and private sidecars off limits.
        let dedicated = parent.file_name().is_some_and(|name| {
            [".config", "config", "kestrel", ".kestrel", ".secrets"]
                .iter()
                .any(|&n| name == n)
        });
        if path == parent
            || (dedicated && path.starts_with(parent))
            || path.starts_with(glib::user_config_dir())
            || path.starts_with(glib::home_dir().join(".secrets"))
        {
            return Err(PRIVATE);
        }
        for suffix in [".motion-zones", ".web-access", ".web-keys"] {
            let mut sidecar = config.as_os_str().to_owned();
            sidecar.push(suffix);
            if path.starts_with(sidecar) {
                return Err(PRIVATE);
            }
        }
        let cfg = &self.config;
        for root in [&cfg.store, &cfg.recordings, &cfg.thumbnails]
            .into_iter()
            .flatten()
        {
            match root.canonicalize() {
                Ok(real) if path.starts_with(&real) => return Err(PRIVATE),
                Ok(_) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(_) => return Err(PRIVATE),
            }
        }
        Ok(dir)
    }

    fn reserve(&self, parent: &File) -> Result<u64> {
        let Some(store) = self.config.store.as_ref() else {
            return Ok(0);
        };
        // UUID verifies the configured mount. The recording reserve applies
        // on *any* shared device, including an ordinary home filesystem.
        let dest = parent.metadata().map_err(|_| DESTINATION)?.dev();
        match store.metadata() {
            Ok(m) if m.dev() != dest => Ok(0),
            // Do not spend the reserve if the store went away mid-copy.
            _ => Ok(RECORDING_RESERVE_BYTES),
        }
    }

    fn save(&self, control: &Control) -> Result<Status> {
        control.check()?;
        let archive = self.archive()?;
        let parent = self.parent()?;
        let first = utc(self.clips[0].start)?;
        let slug = &self.id[..self.id.len().min(64)];
        let folder = format!("Kestrel-{slug}-{}", first.replace(':', "-"));
        // Avoid recopying a long selection when the name is taken. Atomic
        // no-replace rename below is authoritative if another writer races us.
        match fstatat(&parent, folder.as_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(_) => return Err(EXISTS),
            Err(Errno::ENOENT) => (),
            Err(_) => return Err(DESTINATION),
        }
        let reserve = self.reserve(&parent)?;
        space(&parent, self.total, self.clips.len(), reserve)?;
        let mut stage = Stage::new(parent)?;
        let mut index = stage.create("index.txt")?;
        stage.index = true;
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
                space(&stage.dir, remaining, self.clips.len() - n, reserve)?;
            }
            let name = filename(n);
            let mut input = source(&archive, clip)?;
            let mut output = stage.create(&name)?;
            stage.files += 1;
            let bytes = clip.metadata().len();
            let digest = copy_clip(
                &mut input,
                &mut output,
                &mut buffer,
                bytes,
                control,
                reserve,
            )?;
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
        index.sync_all().map_err(|_| WRITE)?;
        stage.dir.sync_all().map_err(|_| WRITE)?;

        // Retention can retire an earlier file while we copy a later one.
        // Check every identity and journal row again before making the bundle visible.
        control.check()?;
        let current = self.archive()?;
        if !archive.same_archive(&current) {
            return Err(SOURCE);
        }
        for clip in &self.clips {
            control.check()?;
            source(&current, clip)?;
        }
        if !same(&self.parent()?, &stage.parent) || !stage.in_place() {
            return Err(DESTINATION);
        }
        control.check()?;
        space(&stage.dir, 0, 0, self.reserve(&stage.dir)?)?;
        stage.publish(&folder)?;
        let path = self.destination.join(folder);
        Ok(if stage.parent.sync_all().is_ok() {
            Status::Complete(path)
        } else {
            Status::SavedUnsynced(path)
        })
    }
}

fn source(archive: &Archive, clip: &Clip) -> Result<File> {
    let file = archive.open_clip(clip).map_err(|_| SOURCE)?;
    let now = file.metadata().map_err(|_| SOURCE)?;
    let was = clip.metadata();
    if (now.ctime(), now.ctime_nsec()) != (was.ctime(), was.ctime_nsec()) {
        return Err(SOURCE);
    }
    Ok(file)
}

fn copy_clip(
    input: &mut File,
    output: &mut File,
    buffer: &mut [u8],
    mut left: u64,
    control: &Control,
    reserve: u64,
) -> Result<String> {
    let mut hash = Sha256::new();
    let mut since_check = 0;
    while left != 0 {
        control.check()?;
        if reserve != 0 && since_check >= 8 << 20 {
            space(output, left, 1, reserve)?;
            since_check = 0;
        }
        let n = left.min(buffer.len() as u64) as usize;
        input.read_exact(&mut buffer[..n]).map_err(|_| SOURCE)?;
        output.write_all(&buffer[..n]).map_err(|_| WRITE)?;
        hash.update(&buffer[..n]);
        control.copied.fetch_add(n as u64, Ordering::Relaxed);
        left -= n as u64;
        since_check += n;
    }
    if input.read(&mut [0]).map_err(|_| SOURCE)? != 0 {
        return Err(SOURCE);
    }
    control.check()?;
    output.sync_all().map_err(|_| WRITE)?;
    Ok(format!("{:x}", hash.finalize()))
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

fn space(dir: &File, bytes: u64, files: usize, reserve: u64) -> Result<()> {
    let stats = fstatvfs(dir).map_err(|_| DESTINATION)?;
    let available = stats
        .blocks_available()
        .saturating_mul(stats.fragment_size());
    // Allow for the index, the last partial block of each file and some
    // headroom. Quota and write failures still abort the entire copy.
    let overhead = (16 << 20) + files as u64 * (stats.fragment_size() + 512);
    if bytes.saturating_add(overhead).saturating_add(reserve) > available {
        return Err(SPACE);
    }
    Ok(())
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
    dir: File,
    files: usize,
    index: bool,
    published: bool,
}

impl Stage {
    fn open(parent: &File, name: &str) -> Result<File> {
        let flags = OFlag::O_DIRECTORY | OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        Ok(File::from(
            openat(parent, name, flags, Mode::empty()).map_err(|_| DESTINATION)?,
        ))
    }

    fn new(parent: File) -> Result<Self> {
        Self::create_directory(parent, Self::open)
    }

    fn create_directory(
        parent: File,
        open: impl FnOnce(&File, &str) -> Result<File>,
    ) -> Result<Self> {
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|_| WRITE)?;
        let name = format!(".kestrel-{:032x}.partial", u128::from_be_bytes(random));
        mkdirat(&parent, name.as_str(), Mode::S_IRWXU).map_err(|_| DESTINATION)?;
        let identity = || {
            let info = fstatat(&parent, name.as_str(), AtFlags::AT_SYMLINK_NOFOLLOW).ok()?;
            Some((info.st_dev, info.st_ino))
        };
        let created = identity().ok_or(DESTINATION)?;
        let dir = match open(&parent, &name) {
            Ok(dir) => dir,
            Err(error) => {
                // fstatat and rmdir still work at the file descriptor limit.
                // Never recurse or remove a replacement after a failed open.
                if identity() == Some(created) {
                    let _ = unlinkat(&parent, name.as_str(), UnlinkatFlags::RemoveDir);
                }
                return Err(error);
            }
        };
        let info = dir.metadata().map_err(|_| DESTINATION)?;
        if (info.dev(), info.ino()) != created {
            return Err(DESTINATION);
        }
        let stage = Self {
            parent,
            name,
            dir,
            files: 0,
            index: false,
            published: false,
        };
        Self::private(&stage.dir, 0o700)?;
        Ok(stage)
    }

    fn private(file: &File, mode: u32) -> Result<()> {
        let info = file.metadata().map_err(|_| DESTINATION)?;
        if info.uid() != Uid::effective().as_raw() || info.mode() & 0o777 != mode {
            return Err("Choose a folder on a disk that supports private file permissions.");
        }
        Ok(())
    }

    fn create(&self, name: &str) -> Result<File> {
        let flags =
            OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_WRONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
        let fd =
            openat(&self.dir, name, flags, Mode::S_IRUSR | Mode::S_IWUSR).map_err(|_| WRITE)?;
        let file = File::from(fd);
        if let Err(reason) = Self::private(&file, 0o600) {
            let _ = unlinkat(&self.dir, name, UnlinkatFlags::NoRemoveDir);
            return Err(reason);
        }
        Ok(file)
    }

    fn in_place(&self) -> bool {
        Self::open(&self.parent, &self.name).is_ok_and(|d| same(&d, &self.dir))
    }

    fn publish(&mut self, folder: &str) -> Result<()> {
        renameat2(
            &self.parent,
            self.name.as_str(),
            &self.parent,
            folder,
            RenameFlags::RENAME_NOREPLACE,
        )
        .map_err(|error| match error {
            Errno::EEXIST => EXISTS,
            _ => WRITE,
        })?;
        self.published = true;
        Ok(())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        for n in 0..self.files {
            let _ = unlinkat(&self.dir, filename(n).as_str(), UnlinkatFlags::NoRemoveDir);
        }
        if self.index {
            let _ = unlinkat(&self.dir, "index.txt", UnlinkatFlags::NoRemoveDir);
        }
        if self.in_place() {
            let _ = unlinkat(&self.parent, self.name.as_str(), UnlinkatFlags::RemoveDir);
        }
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

    #[test]
    fn original_clips_and_private_utc_index_publish_together() {
        let fixture = Fixture::new();
        let request = fixture.request(true);
        assert!(request.config.camera.is_empty());
        assert!(request.config.username.is_empty() && request.config.password.is_empty());
        let control = Control::default();
        let Status::Complete(path) = request.save(&control).unwrap() else {
            panic!()
        };
        assert_eq!(
            path,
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
        let duplicate = Control::default();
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
            let control = Control::default();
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
        assert_eq!(request.save(&Control::default()), Err(SOURCE));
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
            assert_eq!(request.save(&Control::default()), Err(PRIVATE));
        }
        let linked = root.join("alias");
        symlink(root, &linked).unwrap();
        request.destination = linked.join("copies");
        assert_eq!(request.save(&Control::default()), Err(DESTINATION));
        request.destination = root.join("config/nested");
        fs::create_dir_all(&request.destination).unwrap();
        request.config_path = root.join("config/cameras.toml");
        fs::copy(fixture.path, &request.config_path).unwrap();
        assert_eq!(request.save(&Control::default()), Err(PRIVATE));
        assert_eq!(fs::read_dir(request.destination).unwrap().count(), 0);
    }

    #[test]
    fn cancellation_and_insufficient_space_leave_no_bundle() {
        let fixture = Fixture::new();
        let mut request = fixture.request(true);
        let control = Control::default();
        control.cancelled.store(true, Ordering::Relaxed);
        assert_eq!(request.save(&control), Err(CANCELLED));
        request.total = u64::MAX;
        assert_eq!(request.save(&Control::default()), Err(SPACE));
        assert_eq!(
            space(&request.parent().unwrap(), 1, 1, u64::MAX),
            Err(SPACE)
        );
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
    fn failed_stage_open_cleans_up_only_its_original_empty_directory() {
        let fixture = Fixture::new();
        let dir = || File::open(&fixture.destination).unwrap();
        assert!(Stage::create_directory(dir(), |_, _| Err(DESTINATION)).is_err());
        assert!(fixture.empty());
        let moved = fixture.destination.join("moved");
        assert!(Stage::create_directory(dir(), |_, name| {
            let path = fixture.destination.join(name);
            fs::rename(&path, &moved).unwrap();
            fs::create_dir(&path).unwrap();
            Err(DESTINATION)
        })
        .is_err());
        assert_eq!(fs::read_dir(&fixture.destination).unwrap().count(), 2);
    }

    #[test]
    fn publish_never_replaces_an_empty_directory_created_during_a_copy() {
        let fixture = Fixture::new();
        let mut stage = Stage::new(File::open(&fixture.destination).unwrap()).unwrap();
        let path = fixture.destination.join("late");
        fs::create_dir(&path).unwrap();
        let ino = path.metadata().unwrap().ino();
        assert_eq!(stage.publish("late"), Err(EXISTS));
        drop(stage);
        assert_eq!(path.metadata().unwrap().ino(), ino);
        assert_eq!(fs::read_dir(fixture.destination).unwrap().count(), 1);
    }

    #[test]
    fn cleanup_never_follows_a_replacement_stage() {
        let fixture = Fixture::new();
        let mut stage = Stage::new(File::open(&fixture.destination).unwrap()).unwrap();
        stage.create("index.txt").unwrap();
        stage.index = true;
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
        let start = || {
            Job::start(
                &fixture.config,
                &fixture.path,
                false,
                0,
                req.clips.clone(),
                fixture.destination.clone(),
            )
        };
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
