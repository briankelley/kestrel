//! Camera-local motion settings. Coordinates refer to the full, unzoomed frame.
use crate::{hours, model::Camera};
use anyhow::{ensure, Context, Result};
use nix::{
    fcntl::{renameat2, OFlag, RenameFlags, AT_FDCWD},
    unistd::Uid,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Write},
    os::unix::{
        fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
};

pub const WIDTH: usize = 160;
pub const HEIGHT: usize = 90;
const FORMAT: &str = "kestrel-motion-zones-v1";
const SCHEDULED_FORMAT: &str = "kestrel-motion-zones-v2";
const ADVANCED_FORMAT: &str = "kestrel-motion-zones-v3";
const MAX_BYTES: u64 = 64 * 1024;
// Two complete legacy rules plus the extra TOML prefix on each night zone.
const MAX_PAIR_BYTES: u64 = 2 * MAX_BYTES + 16 * 1024;
pub const MAX_WINDOWS: usize = 8;
pub const MAX_CUSTOM: usize = 32;
pub const MAX_HOLD_MS: u16 = 10_000;
const MAX_PROFILE_BYTES: u64 = MAX_PAIR_BYTES + MAX_WINDOWS as u64 * (MAX_BYTES + 16 * 1024);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Filters {
    /// Sustained motion after the first qualifying pair of comparisons.
    pub minimum_ms: u16,
    /// Connected moving pixels on the 160 × 90 detection grid.
    pub minimum_area: u16,
    pub suppress_flashes: bool,
}

impl Filters {
    fn disabled(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Zone {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub exclude: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitivity: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub zones: Vec<Zone>,
    pub sensitivity: u8,
    #[serde(default, skip_serializing_if = "Filters::disabled")]
    pub filters: Filters,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            zones: vec![],
            sensitivity: 50,
            filters: Filters::default(),
        }
    }
}

impl Settings {
    pub fn advanced(&self) -> bool {
        !self.filters.disabled() || self.zones.iter().any(|z| z.sensitivity.is_some())
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=100).contains(&self.sensitivity),
            "Choose a sensitivity from 1 to 100"
        );
        ensure!(
            self.filters.minimum_ms <= MAX_HOLD_MS,
            "Choose a motion duration of up to 10 seconds"
        );
        ensure!(
            usize::from(self.filters.minimum_area) <= WIDTH * HEIGHT,
            "Choose a smaller minimum object size"
        );
        ensure!(
            !self.filters.suppress_flashes
                || usize::from(self.filters.minimum_area) < crate::changes::FLASH_AREA,
            "Choose a smaller minimum object size or turn off Ignore lighting changes"
        );
        ensure!(
            self.zones
                .iter()
                .filter(|z| z.sensitivity.is_some())
                .count()
                <= MAX_CUSTOM,
            "Use at most 32 independent zone sensitivities"
        );
        for zone in &self.zones {
            ensure!(
                zone.sensitivity
                    .is_none_or(|s| !zone.exclude && (1..=100).contains(&s)),
                "Only Watch zones can have a sensitivity from 1 to 100"
            );
            ensure!(
                zone.x >= 0.0
                    && zone.y >= 0.0
                    && zone.w > 0.0
                    && zone.h > 0.0
                    && zone.x + zone.w <= 1.0
                    && zone.y + zone.h <= 1.0,
                "Draw each motion zone inside the picture"
            );
        }
        let mask = self.mask();
        let active = mask.iter().filter(|p| **p).count();
        ensure!(active != 0, "Leave some visible area for motion detection");
        ensure!(
            active >= usize::from(self.filters.minimum_area),
            "Minimum object size exceeds watched area"
        );
        ensure!(
            self.filters.minimum_area < 2 || crate::changes::CompiledMask::new(self).fits_minimum(),
            "Watch a larger connected area or reduce minimum object size"
        );
        Ok(())
    }

    /// Row-major mask. Each sample belongs to a rectangle if its center falls
    /// between the inclusive top/left and exclusive bottom/right edges.
    pub fn mask(&self) -> Vec<bool> {
        let mut mask = vec![self.zones.iter().all(|z| z.exclude); WIDTH * HEIGHT];
        // Apply exclusions last regardless of how the user drew the zones.
        for exclude in [false, true] {
            for z in self.zones.iter().filter(|z| z.exclude == exclude) {
                for row in z.rows() {
                    mask[row].fill(!exclude);
                }
            }
        }
        mask
    }

    /// Even a tiny watch zone can trigger. Round a quarter of its area up.
    pub fn effective_threshold(&self, watched: usize) -> usize {
        Self::threshold_for(self.sensitivity, watched)
    }

    pub fn threshold_for(sensitivity: u8, watched: usize) -> usize {
        let remaining = usize::from(100u8.saturating_sub(sensitivity));
        (1 + (34 * remaining + 25) / 50).min(watched.div_ceil(4).max(1))
    }

    /// Changed pixels needed in a sample. Preserve the original 35 at 50.
    pub fn threshold(&self) -> usize {
        Self::threshold_for(self.sensitivity, WIDTH * HEIGHT)
    }
}

impl Zone {
    pub(crate) fn rows(&self) -> impl Iterator<Item = std::ops::Range<usize>> {
        fn edge(position: f64, size: usize) -> usize {
            // Adding a normalized origin and width can round an exact center
            // slightly upward. Keep that boundary on the intended sample.
            let index = position * size as f64 - 0.5;
            ((index - size as f64 * f64::EPSILON).ceil() as usize).min(size)
        }
        let left = edge(self.x, WIDTH);
        let right = edge(self.x + self.w, WIDTH).max(left);
        (edge(self.y, HEIGHT)..edge(self.y + self.h, HEIGHT))
            .map(move |y| y * WIDTH + left..y * WIDTH + right)
    }
}

pub fn settings_path(config: &Path, camera_id: &str) -> PathBuf {
    let resolved = config.canonicalize();
    resolved_path(resolved.as_deref().unwrap_or(config), camera_id)
}

fn resolved_path(config: &Path, camera_id: &str) -> PathBuf {
    let mut dir = config.as_os_str().to_owned();
    dir.push(".motion-zones");
    if let Some(base) = config
        .file_name()
        .filter(|name| name.len() + ".motion-zones".len() > 255)
    {
        // A distinct suffix cannot alias a literal short profile name.
        let hash = Sha256::digest(base.as_encoded_bytes());
        dir = config
            .with_file_name(format!(".kestrel-{hash:x}.zones"))
            .into_os_string();
    }
    // Valid camera IDs are already plain filenames. Keep even arbitrary input
    // within the sidecar directory and separate from valid IDs.
    let mut name = camera_id.replace('%', "%25").replace('/', "%2F");
    // Preserve existing names. The long form hashes the complete key
    // (including the stream suffix). An escaped ID cannot begin with "%h".
    if name.len() + ".toml".len() > 255 {
        name = format!("%h{:x}", Sha256::digest(camera_id.as_bytes()));
    }
    PathBuf::from(dir).join(format!("{name}.toml"))
}

/// Reusing an ID for a different stream must not apply the old camera's mask.
/// Keep the address and any query parameters out of both the path and file.
pub fn camera_path(config: &Path, cam: &Camera) -> PathBuf {
    let resolved = config.canonicalize();
    camera_path_resolved(resolved.as_deref().unwrap_or(config), cam)
}

/// Use the profile path already resolved at launch. Constructing each
/// camera's sidecar name on the desktop must not touch the filesystem.
pub fn camera_path_resolved(config: &Path, cam: &Camera) -> PathBuf {
    let digest = format!("{:x}", Sha256::digest(cam.url.as_bytes()));
    resolved_path(config, &format!("{}-{}", cam.id, &digest[..32]))
}

/// A camera has one all-day rule until the operator explicitly adds a
/// night rule. Save the pair together so two editors cannot mix revisions.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Profile {
    pub day: Settings,
    pub night: Option<Night>,
    pub windows: Vec<Window>,
}

/// Days are the start days of the window. Monday is bit zero. Early
/// morning after a midnight crossing belongs to the preceding day.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub days: u8,
    #[serde(with = "hours::clock")]
    pub start: u16,
    #[serde(with = "hours::clock")]
    pub end: u16,
    pub settings: Settings,
}

impl Window {
    pub fn includes(&self, week_minute: u16) -> bool {
        let minute = week_minute % hours::DAY;
        let mut weekday = week_minute / hours::DAY;
        if self.start > self.end && minute < self.end {
            weekday = (weekday + 6) % 7;
        }
        weekday < 7
            && self.days & (1 << weekday) != 0
            && ((self.start == 0 && self.end == 0) || hours::includes(self.start, self.end, minute))
    }
}

/// Validate overlapping intervals as a set, including Sunday into Monday.
/// A midnight-to-midnight window covers the complete selected day.
pub fn check_windows(windows: impl IntoIterator<Item = (u8, u16, u16)>) -> Result<()> {
    let mut windows = windows.into_iter().peekable();
    if windows.peek().is_none() {
        return Ok(());
    }
    let mut occupied = vec![false; 7 * hours::DAY as usize];
    for (n, (days, start, end)) in windows.enumerate() {
        ensure!(n < MAX_WINDOWS, "Use at most eight time windows");
        ensure!(
            (1..=127).contains(&days),
            "Choose at least one day per time window"
        );
        ensure!(
            start < hours::DAY && end < hours::DAY && (start == 0 || start != end),
            "Use different times or 00:00 to 00:00 for a full day"
        );
        let span = if start < end {
            end - start
        } else {
            hours::DAY - start + end
        };
        for day in 0..7 {
            if days & (1 << day) == 0 {
                continue;
            }
            let first = day * hours::DAY + start;
            for offset in 0..span {
                let i = usize::from((first + offset) % (7 * hours::DAY));
                ensure!(!occupied[i], "Weekly time windows must not overlap");
                occupied[i] = true;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Night {
    #[serde(with = "hours::clock")]
    pub start: u16,
    #[serde(with = "hours::clock")]
    pub end: u16,
    pub settings: Settings,
}

impl Night {
    pub fn includes(&self, minute: u16) -> bool {
        hours::includes(self.start, self.end, minute)
    }
}

impl Profile {
    pub fn desktop_only(&self) -> bool {
        self.night.is_some() || !self.windows.is_empty() || self.day.advanced()
    }

    pub fn validate(&self) -> Result<()> {
        self.day.validate()?;
        if let Some(night) = &self.night {
            ensure!(
                night.start < hours::DAY && night.end < hours::DAY && night.start != night.end,
                "Choose distinct night start and end times"
            );
            night.settings.validate()?;
        }
        check_windows(self.windows.iter().map(|w| (w.days, w.start, w.end)))?;
        for w in &self.windows {
            w.settings.validate()?;
        }
        Ok(())
    }

    pub fn at(&self, week_minute: u16) -> &Settings {
        if let Some(rule) = self.windows.iter().find(|w| w.includes(week_minute)) {
            return &rule.settings;
        }
        self.night
            .as_ref()
            .filter(|n| n.includes(week_minute % hours::DAY))
            .map_or(&self.day, |n| &n.settings)
    }

    fn byte_limit(&self) -> u64 {
        if self.format() == ADVANCED_FORMAT {
            MAX_PROFILE_BYTES
        } else if self.night.is_some() {
            MAX_PAIR_BYTES
        } else {
            MAX_BYTES
        }
    }

    fn format(&self) -> &'static str {
        if !self.windows.is_empty()
            || self.day.advanced()
            || self
                .night
                .as_ref()
                .is_some_and(|night| night.settings.advanced())
        {
            ADVANCED_FORMAT
        } else if self.night.is_some() {
            SCHEDULED_FORMAT
        } else {
            FORMAT
        }
    }
}

impl From<Settings> for Profile {
    fn from(day: Settings) -> Self {
        Self {
            day,
            ..Default::default()
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    format: String,
    settings: Settings,
    night: Option<Night>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    windows: Vec<Window>,
}

// Pin the directory throughout a save, including creation of the temporary file.
// A child started during I/O can inherit the open file description
// until exec. Release our advisory lock even if a duplicate survives.
struct DirectoryLock<'a>(&'a File);
impl Drop for DirectoryLock<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn directory(path: &Path, create: bool) -> Result<Option<File>> {
    let parent = path.parent().context("Missing motion settings directory")?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    if create {
        // Confirmation flushes this directory and its parent only. Never
        // create a missing profile hierarchy whose entries we cannot sync.
        if let Err(error) = fs::DirBuilder::new().mode(0o700).create(parent) {
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error).context("Cannot create motion settings directory");
            }
        }
    }
    let result = File::options()
        .read(true)
        .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW).bits())
        .open(parent);
    let dir = match result {
        Err(e) if !create && e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other.context("Cannot open motion settings directory")?,
    };
    if create {
        private(&dir)?;
    }
    Ok(Some(dir))
}

fn private(dir: &File) -> Result<()> {
    let info = dir.metadata()?;
    ensure!(
        info.uid() == Uid::effective().as_raw() && info.mode() & 0o022 == 0,
        "Use a private motion settings directory"
    );
    Ok(())
}

fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn active_directory(path: &Path, dir: &File) -> bool {
    same_file(parent_directory(path), dir)
}

fn pinned(dir: &File, path: &Path) -> Result<PathBuf> {
    Ok(
        PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(
            path.file_name()
                .context("Missing motion settings filename")?,
        ),
    )
}

fn read(path: &Path) -> Result<Option<(Profile, File)>> {
    read_with_links(path, 1)
}

fn read_with_links(path: &Path, links: u64) -> Result<Option<(Profile, File)>> {
    let result = File::options()
        .read(true)
        .write(links == 2)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path);
    let file = match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other.context("Cannot open motion settings")?,
    };
    let info = file.metadata()?;
    ensure!(
        info.is_file() && info.nlink() == links && info.uid() == Uid::effective().as_raw(),
        "Use a regular motion settings file owned by this user"
    );
    Ok(Some((decode(&contents(&file)?)?, file)))
}

fn contents(file: &File) -> Result<Vec<u8>> {
    let size = file.metadata()?.len();
    ensure!(
        size <= MAX_PROFILE_BYTES,
        "Motion settings file is too large"
    );
    let mut bytes = vec![0; size as usize];
    file.read_exact_at(&mut bytes, 0)?;
    ensure!(
        size == file.metadata()?.len(),
        "Motion settings file changed"
    );
    Ok(bytes)
}

fn decode(bytes: &[u8]) -> Result<Profile> {
    let text = std::str::from_utf8(bytes).context("Invalid motion settings file")?;
    // Never include an excerpt of unknown file contents in diagnostics.
    let doc: Document =
        toml::from_str(text).map_err(|_| anyhow::anyhow!("Invalid motion settings file"))?;
    let profile = Profile {
        day: doc.settings,
        night: doc.night,
        windows: doc.windows,
    };
    ensure!(
        doc.format == profile.format(),
        "Unknown motion settings format"
    );
    ensure!(
        text.len() as u64 <= profile.byte_limit(),
        "Motion settings file is too large"
    );
    profile.validate()?;
    Ok(profile)
}

/// Retry contention and directory switches without installing a default
/// or treating a camera's file as damaged.
pub fn busy(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<fs::TryLockError>(),
        Some(fs::TryLockError::WouldBlock)
    ) || error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::WouldBlock)
}

pub fn load_profile(path: &Path) -> Result<Profile> {
    load_with(path, read)
}

fn load_with(
    path: &Path,
    read_file: impl FnOnce(&Path) -> Result<Option<(Profile, File)>>,
) -> Result<Profile> {
    let Some(dir) = directory(path, false)? else {
        return Ok(Profile::default());
    };
    // A recorder reload keeps the last accepted mask on errors and retries.
    // Do not block its other cameras behind a potentially slow disk sync.
    dir.try_lock_shared()
        .context("Motion settings are busy. Try again shortly.")?;
    let mut _lock = DirectoryLock(&dir);
    let target = pinned(&dir, path)?;
    let current = || -> Result<()> {
        if !active_directory(path, &dir) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Motion settings directory changed. Try again shortly.",
            )
            .into());
        }
        Ok(())
    };
    let recovering = guarded(&target);
    if recovering {
        // Another loader can finish recovery while we change locks.
        drop(_lock);
        dir.try_lock()
            .context("Motion settings are busy. Try again shortly.")?;
        _lock = DirectoryLock(&dir);
        if guarded(&target) {
            private(&dir)?;
            recover(&dir, &target, current)?;
        }
    }
    // A restore need not respect this directory's lock. Check after the
    // final read, even when a missing file would select the default mask.
    let loaded = read_file(&target);
    current()?;
    let settings = loaded?.map(|(settings, _)| settings);
    if recovering {
        settings.context("Motion settings changed during recovery")
    } else {
        Ok(settings.unwrap_or_default())
    }
}

fn guarded(target: &Path) -> bool {
    target
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.nlink() == 2)
}

fn same_file(path: &Path, file: &File) -> bool {
    check_identity(path, file).unwrap_or(false)
}

fn check_identity(path: &Path, file: &File) -> io::Result<bool> {
    let named = match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        other => other?,
    };
    let pinned = file.metadata()?;
    Ok(named.dev() == pinned.dev() && named.ino() == pinned.ino())
}

// Two separate name checks can each succeed against different inodes
// during an unlocked restore. Compare the descriptors directly as well.
fn matches_observed(path: &Path, expected: &File, observed: &File) -> io::Result<bool> {
    let pin = expected.metadata()?;
    let read = observed.metadata()?;
    Ok(pin.nlink() == 1
        && (pin.dev(), pin.ino()) == (read.dev(), read.ino())
        && check_identity(path, expected)?)
}

fn prefix(target: &Path) -> String {
    let key = Sha256::digest(target.file_name().unwrap().as_encoded_bytes());
    format!(".kestrel-{key:x}-")
}

fn stage(target: &Path) -> io::Result<tempfile::NamedTempFile> {
    tempfile::Builder::new()
        .prefix(&prefix(target))
        .suffix(".previous")
        .tempfile_in(target.parent().unwrap())
}

// Persist the identity and contents of both sides in the guard's name
// before the exchange. A pair of similarly named files is not proof that
// the displaced settings are the ones accepted by the editor.
fn guard_path(
    previous: &Path,
    original: &Profile,
    checked: &File,
    draft: &File,
) -> Result<PathBuf> {
    let accepted = contents(checked)?;
    ensure!(
        decode(&accepted)? == *original,
        "Previous motion settings changed"
    );
    let proof = Sha256::new()
        .chain_update(previous.file_name().unwrap().as_encoded_bytes())
        .chain_update(checked.metadata()?.ino().to_be_bytes())
        .chain_update(Sha256::digest(&accepted))
        .chain_update(draft.metadata()?.ino().to_be_bytes())
        .chain_update(contents(draft)?)
        .finalize();
    Ok(previous.with_extension(format!("{proof:x}.pending")))
}

fn recover(dir: &File, target: &Path, before_swap: impl FnOnce() -> Result<()>) -> Result<()> {
    let (_, draft) = read_with_links(target, 2)?.context("Missing motion draft")?;
    let prefix = prefix(target);
    for entry in target.parent().unwrap().read_dir()? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|s| s.starts_with(&prefix) && s.ends_with(".pending"))
        {
            continue;
        }
        let pending = entry.path();
        if !same_file(&pending, &draft) {
            continue;
        }
        let previous = pending.with_extension("").with_extension("previous");
        let (original, checked) = read(&previous)?.context("Missing previous motion settings")?;
        let verified = || -> Result<bool> {
            Ok(
                guard_path(&previous, &original, &checked, &draft)? == pending
                    && same_file(&pending, &draft)
                    && checked.metadata()?.nlink() == 1
                    && draft.metadata()?.nlink() == 2,
            )
        };
        let mut first = Some(before_swap);
        rollback(target, &previous, &draft, || {
            if let Some(before_swap) = first.take() {
                before_swap()?;
                ensure!(
                    verified()? && same_file(&previous, &checked) && same_file(target, &draft),
                    "Cannot verify interrupted motion settings"
                );
            }
            Ok(())
        })?;
        // An unlocked restore may have won during rollback. Leave all
        // disputed files alone and read the winner under the same lock.
        // Sync the recovery before dropping either link. Cleanup failure
        // must not hide a successfully restored mask.
        if dir.sync_all().is_ok()
            && same_file(target, &checked)
            && same_file(&previous, &draft)
            && verified().unwrap_or(false)
            && draft.set_len(0).is_ok()
        {
            for path in [&previous, &pending] {
                if same_file(path, &draft) && fs::remove_file(path).is_err() {
                    eprintln!("Could not remove a discarded motion draft");
                }
            }
            if dir.sync_all().is_err() {
                eprintln!("Could not sync motion draft cleanup");
            }
        }
        return Ok(());
    }
    anyhow::bail!("Cannot verify interrupted motion settings")
}

fn swap(target: &Path, other: &Path) -> nix::Result<()> {
    renameat2(
        AT_FDCWD,
        other,
        AT_FDCWD,
        target,
        RenameFlags::RENAME_EXCHANGE,
    )
}

// A restore outside Kestrel may ignore the directory lock. Exchange the
// names atomically so the displaced file survives until we can check it
// against the still-open descriptor from validation.
fn exchange(
    tmp: tempfile::NamedTempFile,
    target: &Path,
    original: &Profile,
    checked: &File,
) -> Result<bool> {
    exchange_with_cleanup(
        tmp,
        target,
        original,
        checked,
        |path| fs::remove_file(path),
        || Ok(()),
        || Ok(()),
    )
}

fn exchange_with_cleanup(
    mut tmp: tempfile::NamedTempFile,
    target: &Path,
    original: &Profile,
    checked: &File,
    cleanup: impl FnOnce(&Path) -> io::Result<()>,
    before_validation: impl FnOnce() -> io::Result<()>,
    before_rollback: impl FnMut() -> Result<()>,
) -> Result<bool> {
    // Even older readers that do not lock refuse files with multiple
    // links. Keep this second link until the displaced file is accepted.
    // An interrupted exchange leaves the .pending and .previous pair for
    // recovery, never an apparently valid but unconfirmed mask.
    let pending = guard_path(tmp.path(), original, checked, tmp.as_file())?;
    fs::hard_link(tmp.path(), &pending)?;
    // Persist the guard before the draft can occupy the configured path.
    if let Err(error) = File::open(target.parent().unwrap()).and_then(|dir| dir.sync_all()) {
        fs::remove_file(&pending)?;
        return Err(error.into());
    }
    match swap(target, tmp.path()) {
        Ok(()) => (),
        Err(e) => {
            fs::remove_file(&pending)?;
            return if e == nix::errno::Errno::ENOENT {
                Ok(false)
            } else {
                Err(e.into())
            };
        }
    }
    // Never let TempFile's destructor delete a file installed by a restore.
    tmp.disable_cleanup(true);
    before_validation()?;
    // Defer a validation I/O error until the original has been restored.
    // A different or malformed document is a conflict, not a failed read.
    let expected = match read(tmp.path()) {
        Ok(Some((s, file))) if s == *original => {
            matches_observed(tmp.path(), checked, &file).map_err(anyhow::Error::from)
        }
        // A symlink or an unreadable replacement can also fail to open.
        // Only a proven change of inode takes precedence over the error.
        Err(error) if error.is::<io::Error>() => match check_identity(tmp.path(), checked) {
            Ok(false) => Ok(false),
            _ => Err(error),
        },
        _ => Ok(false),
    };
    if matches!(expected, Ok(true))
        && same_file(target, tmp.as_file())
        && same_file(&pending, tmp.as_file())
    {
        fs::remove_file(&pending)?;
        // The replacement is already visible. A displaced private file
        // left behind must not skip directory sync or break the next save.
        if !same_file(tmp.path(), checked) || cleanup(tmp.path()).is_err() {
            eprintln!("Could not remove the previous private motion settings file");
        }
        return Ok(true);
    }
    // A failed rollback (including descriptor exhaustion) must leave the
    // original bytes and both sides of the recovery proof intact.
    rollback(target, tmp.path(), tmp.as_file(), before_rollback)?;
    File::open(target.parent().unwrap())?.sync_all()?;
    let restored = target.symlink_metadata()?;
    let draft = tmp.as_file().metadata()?;
    ensure!(
        restored.dev() != draft.dev() || restored.ino() != draft.ino(),
        "Cannot confirm motion settings rollback"
    );
    // An old reader may already hold a descriptor to the rejected draft.
    // Invalidate it before dropping either of its links.
    tmp.as_file().set_len(0)?;
    for path in [tmp.path(), &pending] {
        if same_file(path, tmp.as_file()) {
            fs::remove_file(path)?;
        }
    }
    expected.map(|_| false)
}

fn rollback(
    target: &Path,
    previous: &Path,
    draft: &File,
    mut before_rollback: impl FnMut() -> Result<()>,
) -> Result<()> {
    let mut installed = draft.try_clone()?;
    while same_file(target, &installed) {
        // Pin even an unreadable file or symlink without following it.
        let restoring = File::options()
            .read(true)
            .custom_flags((OFlag::O_PATH | OFlag::O_NOFOLLOW).bits())
            .open(previous)?;
        before_rollback()?;
        swap(target, previous)?;
        if same_file(previous, &installed) {
            break;
        }
        // An unlocked restore won the interval between check and exchange.
        // Its newer file is now at the private name. Put it back only while
        // the target still holds the older file we just installed. Never
        // unlink a displaced restore, even if another one races this repair.
        installed = restoring;
    }
    Ok(())
}

/// Single-rule clients must not mistake a schedule for an all-day rule.
pub fn load(path: &Path) -> Result<Settings> {
    let profile = load_profile(path)?;
    ensure!(
        !profile.desktop_only(),
        "Open advanced rules in the desktop viewer"
    );
    Ok(profile.day)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum SaveOutcome {
    Saved,
    /// Another writer is active or the file no longer matches the draft.
    Conflict,
    /// The new settings are already visible, but crash durability is uncertain.
    VisibleNotSynced,
}

/// Serialization exceeded the profile limit before touching the destination.
#[derive(Debug)]
pub struct ProfileTooLarge(&'static str);

impl std::fmt::Display for ProfileTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ProfileTooLarge {}

/// Keep both published identities pinned without holding the directory lock
/// while the editor is waiting to retry a failed sync or final read.
#[derive(Debug)]
pub struct UnconfirmedSave {
    dir: File,
    published: File,
}

impl std::fmt::Display for UnconfirmedSave {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Could not confirm the published motion settings")
    }
}

impl std::error::Error for UnconfirmedSave {}

impl UnconfirmedSave {
    /// Retry only the sync and verification, never the write.
    pub fn recheck(&self, path: &Path, settings: &Profile) -> Result<SaveOutcome> {
        self.dir.try_lock().context("Motion settings are busy")?;
        let _lock = DirectoryLock(&self.dir);
        confirm(path, &self.dir, &self.published, settings, File::sync_all)
    }
}

pub fn save_checked(path: &Path, original: &Settings, settings: &Settings) -> Result<SaveOutcome> {
    save_profile_checked(path, &original.clone().into(), &settings.clone().into())
}

pub fn save_profile_checked(
    path: &Path,
    original: &Profile,
    settings: &Profile,
) -> Result<SaveOutcome> {
    save_with_sync(path, original, settings, File::sync_all)
}

fn save_with_sync(
    path: &Path,
    original: &Profile,
    settings: &Profile,
    sync_directory: impl FnMut(&File) -> io::Result<()>,
) -> Result<SaveOutcome> {
    publish(path, original, settings, sync_directory).map(|(outcome, _)| outcome)
}

/// Keep a receipt for the exact file that was installed. A visible but
/// unsynced publication can then be retried without replacing that file.
pub fn save_tracked(
    path: &Path,
    original: &Profile,
    settings: &Profile,
) -> Result<(SaveOutcome, Option<UnconfirmedSave>)> {
    publish(path, original, settings, File::sync_all)
}

fn publish(
    path: &Path,
    original: &Profile,
    settings: &Profile,
    sync_directory: impl FnMut(&File) -> io::Result<()>,
) -> Result<(SaveOutcome, Option<UnconfirmedSave>)> {
    settings.validate()?;
    if !settings.day.advanced() && (settings.night.is_some() || !settings.windows.is_empty()) {
        // Clearing the night checkbox must leave a writable legacy rule.
        let standalone = Document {
            format: FORMAT.to_owned(),
            settings: settings.day.clone(),
            night: None,
            windows: Vec::new(),
        };
        ensure!(
            toml::to_string(&standalone)?.len() as u64 <= MAX_BYTES,
            ProfileTooLarge("Reduce the day rule to fit a single motion profile")
        );
    }
    let text = toml::to_string(&Document {
        format: settings.format().to_owned(),
        settings: settings.day.clone(),
        night: settings.night.clone(),
        windows: settings.windows.clone(),
    })?;
    ensure!(
        text.len() as u64 <= settings.byte_limit(),
        ProfileTooLarge("Motion settings file is too large")
    );
    let dir = directory(path, true)?.context("Missing motion settings directory")?;
    match dir.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok((SaveOutcome::Conflict, None)),
        Err(e) => return Err(e).context("Cannot lock motion settings"),
    }
    let _lock = DirectoryLock(&dir);
    let target = pinned(&dir, path)?;
    // A prior exchange can leave its guarded draft in place. Restore the
    // verified baseline under the same exclusive lock before comparing it.
    if guarded(&target) {
        recover(&dir, &target, || {
            ensure!(
                active_directory(path, &dir),
                "Motion settings directory changed"
            );
            Ok(())
        })?;
    }
    let mut tmp = stage(&target)?;
    tmp.write_all(text.as_bytes())?;
    tmp.as_file().sync_all()?;
    // Replace only a recognized Kestrel sidecar. Refuse any other file, including
    // unknown versions, symlinks and hard links. Publish new files without clobbering.
    let current = read(&target)?;
    if current
        .as_ref()
        .map(|(s, _)| s)
        .unwrap_or(&Profile::default())
        != original
        || !active_directory(path, &dir)
    {
        return Ok((SaveOutcome::Conflict, None));
    }
    let published = tmp.as_file().try_clone()?;
    if let Some((_, checked)) = current {
        if !exchange(tmp, &target, original, &checked)? {
            dir.sync_all()?;
            return Ok((SaveOutcome::Conflict, None));
        }
    } else {
        // Never fall back to a link/unlink pair. Failure of the unlink
        // would leave a sidecar that every reader must reject.
        match renameat2(
            AT_FDCWD,
            tmp.path(),
            AT_FDCWD,
            &target,
            RenameFlags::RENAME_NOREPLACE,
        ) {
            Ok(()) => tmp.disable_cleanup(true),
            Err(nix::errno::Errno::EEXIST) => return Ok((SaveOutcome::Conflict, None)),
            Err(e) => {
                return Err(e)
                    .context("Cannot create motion settings without replacing an existing file")
            }
        }
    }
    let result = confirm(path, &dir, &published, settings, sync_directory);
    drop(_lock);
    let receipt = UnconfirmedSave { dir, published };
    match result {
        Ok(outcome) => Ok((outcome, Some(receipt))),
        Err(error) => Err(error.context(receipt)),
    }
}

fn confirm(
    path: &Path,
    dir: &File,
    published: &File,
    settings: &Profile,
    mut sync_directory: impl FnMut(&File) -> io::Result<()>,
) -> Result<SaveOutcome> {
    // Sync both the rename and the sidecar directory entry, even on a
    // retry after the directory was created but the parent flush failed.
    let synced = sync_directory(dir)
        .and_then(|()| File::open(format!("/proc/self/fd/{}/..", dir.as_raw_fd())))
        .and_then(|parent| sync_directory(&parent));
    // An unlocked restore may rewrite the very same inode during sync.
    // Recheck the submitted settings as well as both pinned identities.
    let target = pinned(dir, path)?;
    let observed = read(&target);
    if published.metadata()?.nlink() != 1
        || !check_identity(&target, published)?
        || !check_identity(parent_directory(path), dir)?
    {
        return Ok(SaveOutcome::Conflict);
    }
    // A changed or malformed sidecar is a confirmed conflict. Failure to
    // read it says nothing about the bytes that were actually published.
    let (actual, file) = match observed {
        Ok(Some(value)) => value,
        Err(error) if error.is::<io::Error>() => return Err(error),
        _ => return Ok(SaveOutcome::Conflict),
    };
    if actual != *settings || !matches_observed(&target, published, &file)? {
        return Ok(SaveOutcome::Conflict);
    }
    Ok(if synced.is_ok() {
        SaveOutcome::Saved
    } else {
        SaveOutcome::VisibleNotSynced
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn pair() -> Profile {
        Profile {
            windows: vec![],
            day: Settings::default(),
            night: Some(Night {
                start: 18 * 60 + 30,
                end: 6 * 60,
                settings: Settings {
                    filters: Default::default(),
                    sensitivity: 80,
                    zones: vec![strip(0.5, 0.5, false)],
                },
            }),
        }
    }

    #[test]
    fn local_boundaries_are_start_inclusive_and_end_exclusive() {
        let mut profile = pair();
        for (minute, expected) in [
            (0, 80),
            (359, 80),
            (360, 50),
            (1109, 50),
            (1110, 80),
            (1439, 80),
        ] {
            assert_eq!(profile.at(minute).sensitivity, expected);
        }
        let rule = profile.night.as_mut().unwrap();
        rule.start = 60;
        rule.end = 90;
        assert!(!rule.includes(59));
        assert!(rule.includes(60));
        assert!(!rule.includes(90));
    }

    #[test]
    fn weekly_windows_override_the_matching_day_or_night_and_round_trip() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("motion.toml");
        let mut profile = pair();
        let mut watch = strip(0.0, 0.5, false);
        watch.sensitivity = Some(25);
        profile.windows.push(Window {
            days: 1 << 6,
            start: 23 * 60,
            end: 60,
            settings: Settings {
                zones: vec![watch, strip(0.0, 0.1, true)],
                sensitivity: 90,
                filters: Filters {
                    minimum_ms: 750,
                    minimum_area: 5,
                    suppress_flashes: true,
                },
            },
        });
        profile.windows.push(Window {
            days: 1 << 5,
            start: 0,
            end: 0,
            settings: Settings {
                sensitivity: 30,
                ..Default::default()
            },
        });
        let sunday = 6 * hours::DAY;
        for (minute, expected) in [
            (0, 90),
            (59, 90),
            (60, 80),
            (hours::DAY, 80),
            (sunday - hours::DAY, 30),
            (sunday - 1, 30),
            (sunday, 80),
            (sunday + 720, 50),
            (sunday + 1379, 80),
            (sunday + 1380, 90),
        ] {
            assert_eq!(profile.at(minute).sensitivity, expected);
        }
        let base = Profile::default();
        assert_eq!(
            save_profile_checked(&path, &base, &profile)?,
            SaveOutcome::Saved
        );
        let text = fs::read_to_string(&path)?;
        assert!(text.contains(ADVANCED_FORMAT));
        assert!(load(&path).is_err());
        assert_eq!(load_profile(&path)?, profile);
        assert_eq!(
            save_profile_checked(&path, &base, &pair())?,
            SaveOutcome::Conflict
        );
        fs::write(&path, text.replace(ADVANCED_FORMAT, SCHEDULED_FORMAT))?;
        assert!(load_profile(&path).is_err());
        fs::write(&path, text)?;
        assert_eq!(
            save_profile_checked(&path, &profile, &base)?,
            SaveOutcome::Saved
        );
        let restored = fs::read_to_string(&path)?;
        assert!(restored.contains(FORMAT) && !restored.contains("filters"));
        Ok(())
    }

    #[test]
    fn reject_overlap_including_across_midnight_but_allow_touching_windows() {
        let sunday = (64, 1380, 60);
        assert!(check_windows([sunday, (1, 59, 120)]).is_err());
        assert!(check_windows([sunday, (1, 60, 120)]).is_ok());
        assert!(check_windows([sunday, (1, 0, 0)]).is_err());
        assert!(check_windows([(127, 0, 0)]).is_ok());
        for invalid in [(0, 0, 0), (128, 0, 0), (1, 123, 123), (2, 0, hours::DAY)] {
            assert!(check_windows([invalid]).is_err());
        }
        assert!(check_windows((0..9).map(|i| (1, i, i + 1))).is_err());
    }

    #[test]
    fn lighting_filter_must_leave_a_possible_patch_size() {
        let mut s = Settings::default();
        s.filters.minimum_area = 10800;
        assert!(s.validate().is_ok());
        s.filters.suppress_flashes = true;
        assert!(s.validate().is_err());
        s.filters.minimum_area = 10799;
        assert!(s.validate().is_ok());
    }

    #[test]
    fn validate_custom_sensitivity_and_size_against_independent_regions() {
        let mut s = Settings {
            zones: vec![strip(0., 0.5, false), strip(0.5, 0.5, false)],
            ..Default::default()
        };
        s.zones[0].sensitivity = Some(0);
        assert!(s.validate().is_err());
        s.zones[0].sensitivity = Some(75);
        s.zones[0].exclude = true;
        assert!(s.validate().is_err());
        s.zones[0].exclude = false;
        s.filters.minimum_area = (WIDTH * HEIGHT / 2 + 1) as u16;
        assert!(s.validate().is_err());
        s.filters.minimum_area -= 1;
        assert!(s.validate().is_ok());
        s.filters.minimum_ms = 10001;
        assert!(s.validate().is_err());
        s.filters = Filters::default();
        s.zones = vec![s.zones[0].clone(); MAX_CUSTOM + 1];
        assert!(s.validate().is_err());
    }

    #[test]
    fn schedules_save_and_conflict_as_a_unit_and_leave_single_rule_files_compatible() -> Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("motion.toml");
        let original = Settings::default();
        save(&path, &original)?;
        let single = fs::read_to_string(&path)?;
        assert!(single.contains(FORMAT) && !single.contains("night"));
        let base = load_profile(&path)?;
        let profile = pair();
        assert_eq!(
            save_profile_checked(&path, &base, &profile)?,
            SaveOutcome::Saved
        );
        assert_eq!(load_profile(&path)?, profile);
        let text = fs::read_to_string(&path)?;
        assert!(text.contains("18:30") && text.contains("06:00"));
        assert!(load(&path).is_err());
        assert_eq!(
            save_checked(&path, &original, &original)?,
            SaveOutcome::Conflict
        );
        let mut changed = profile.clone();
        changed.night.as_mut().unwrap().settings.sensitivity = 10;
        assert_eq!(
            save_profile_checked(&path, &profile, &changed)?,
            SaveOutcome::Saved
        );
        assert_eq!(
            save_profile_checked(&path, &profile, &base)?,
            SaveOutcome::Conflict
        );
        assert_eq!(load_profile(&path)?, changed);
        assert_eq!(
            save_profile_checked(&path, &changed, &base)?,
            SaveOutcome::Saved
        );
        assert_eq!(fs::read_to_string(&path)?, single);
        Ok(())
    }

    #[test]
    fn a_scheduled_day_rule_must_still_fit_on_its_own() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("motion.toml");
        let mut both = pair();
        both.day.zones = vec![strip(0., 0.5, false); 1200];
        assert!(save_profile_checked(&path, &Profile::default(), &both).is_err());
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn a_large_single_rule_can_be_duplicated_for_night() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("motion.toml");
        let day = Settings {
            zones: vec![strip(0., 0.5, false); 530],
            ..Settings::default()
        };
        save(&path, &day)?;
        let base = load_profile(&path)?;
        let mut both = base.clone();
        both.night = Some(Night {
            start: 1200,
            end: 360,
            settings: day.clone(),
        });
        assert_eq!(
            save_profile_checked(&path, &base, &both)?,
            SaveOutcome::Saved
        );
        assert!(path.metadata()?.len() > MAX_BYTES);
        assert_eq!(load_profile(&path)?, both);
        let mut too_large = both.clone();
        too_large.day.zones = vec![strip(0., 0.5, false); 3000];
        assert!(save_profile_checked(&path, &both, &too_large).is_err());
        assert_eq!(load_profile(&path)?, both);
        Ok(())
    }

    #[test]
    fn malformed_schedules_cannot_replace_either_rule() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("motion.toml");
        let profile = pair();
        let base = Profile::default();
        assert_eq!(
            save_profile_checked(&path, &base, &profile)?,
            SaveOutcome::Saved
        );
        let valid = fs::read_to_string(&path)?;
        for bad in [
            valid.replace("18:30", "24:15"),
            valid.replace("18:30", "06:00"),
            valid.replace(SCHEDULED_FORMAT, FORMAT),
            valid.replace("18:30", "private-value"),
        ] {
            fs::write(&path, &bad)?;
            assert!(!load_profile(&path)
                .unwrap_err()
                .to_string()
                .contains("private-value"));
            assert!(save_profile_checked(&path, &profile, &base).is_err());
            assert_eq!(fs::read_to_string(&path)?, bad);
        }
        fs::write(&path, &valid)?;
        let mut invalid = pair();
        invalid.night.as_mut().unwrap().settings.sensitivity = 0;
        assert!(save_profile_checked(&path, &profile, &invalid).is_err());
        assert_eq!(load_profile(&path)?, profile);
        Ok(())
    }

    fn save(path: &Path, settings: &Settings) -> Result<()> {
        let original = load(path)?;
        ensure!(save_checked(path, &original, settings)? == SaveOutcome::Saved);
        Ok(())
    }

    fn strip(x: f64, w: f64, exclude: bool) -> Zone {
        Zone {
            sensitivity: None,
            x,
            w,
            y: 0.0,
            h: 1.0,
            exclude,
        }
    }

    #[test]
    fn defaults_and_sensitivity() {
        let mut settings = Settings::default();
        assert_eq!(settings.threshold(), 35);
        assert_eq!(settings.mask(), vec![true; WIDTH * HEIGHT]);
        let mut previous = usize::MAX;
        for value in 1..=100 {
            settings.sensitivity = value;
            assert!((1..=previous).contains(&settings.threshold()));
            previous = settings.threshold();
        }
        assert_eq!(previous, 1);
        for value in [0, 101] {
            settings.sensitivity = value;
            assert!(settings.validate().is_err());
        }
    }

    #[test]
    fn inclusion_union_exclusions_and_sample_centers() -> Result<()> {
        let mut settings = Settings::default();
        settings.zones.push(strip(0.25, 0.25, true));
        assert_eq!(settings.mask().iter().filter(|&&x| x).count(), 120 * HEIGHT);
        settings.zones.push(strip(0.0, 0.5, false));
        settings.zones.push(strip(0.25, 0.5, false));
        settings.validate()?;
        for row in settings.mask().as_chunks::<WIDTH>().0 {
            for (x, &active) in row.iter().enumerate() {
                assert_eq!(active, x < 40 || (80..120).contains(&x));
            }
        }
        settings.zones = vec![Zone {
            sensitivity: None,
            x: 0.5 / WIDTH as f64,
            w: 1.0 / WIDTH as f64,
            y: 0.4 / HEIGHT as f64,
            h: 0.2 / HEIGHT as f64,
            exclude: false,
        }];
        let mask = settings.mask();
        assert!(mask[0]);
        assert!(!mask[1..].contains(&true));
        Ok(())
    }

    #[test]
    fn invalid_or_empty_areas_fail() {
        for zone in [
            strip(-0.1, 0.5, false),
            strip(0.8, 0.3, true),
            strip(0.1, 0.0, true),
            strip(0.0, 0.0001, false),
            strip(0.0, 1.0, true),
            strip(f64::NAN, 0.1, false),
            strip(0.0, f64::INFINITY, true),
        ] {
            let settings = Settings {
                zones: vec![zone],
                ..Settings::default()
            };
            assert!(settings.validate().is_err());
        }
    }

    #[test]
    fn saving_creates_only_the_sidecar_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let parent = dir.path().join("new-profile");
        let path = settings_path(&parent.join("cameras.toml"), "gate");
        let baseline = Profile::default();
        assert!(save_checked(&path, &baseline.day, &baseline.day).is_err());
        assert!(save_tracked(&path, &baseline, &baseline).is_err());
        assert!(!parent.exists());
        fs::create_dir(&parent)?;
        assert_eq!(
            save_tracked(&path, &baseline, &baseline)?.0,
            SaveOutcome::Saved
        );
        assert_eq!(
            save_checked(&path, &baseline.day, &baseline.day)?,
            SaveOutcome::Saved
        );
        Ok(())
    }

    #[test]
    fn private_atomic_replacement_and_config_isolation() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cfg = tmp.path().join("one.toml");
        let path = settings_path(&cfg, "gate");
        assert_eq!(path.parent(), settings_path(&cfg, "/../bad").parent());
        assert_eq!(load(&path)?, Settings::default());
        assert!(!path.parent().unwrap().exists());
        let mut settings = Settings {
            filters: Default::default(),
            zones: vec![strip(0.1, 0.6, true)],
            sensitivity: 78,
        };
        save(&path, &settings)?;
        assert_eq!(load(&path)?, settings);
        assert_eq!(load(&settings_path(&cfg, "gate2"))?, Settings::default());
        assert_eq!(
            load(&settings_path(&tmp.path().join("two.toml"), "gate"))?,
            Settings::default()
        );
        let original = File::open(&path)?;
        assert_eq!(original.metadata()?.mode() & 0o777, 0o600);
        assert_eq!(path.parent().unwrap().metadata()?.mode() & 0o777, 0o700);
        settings.sensitivity = 23;
        save(&path, &settings)?;
        assert_ne!(original.metadata()?.ino(), path.metadata()?.ino());
        assert_eq!(load(&path)?, settings);
        assert!(save(
            &path,
            &Settings {
                sensitivity: 0,
                ..settings.clone()
            }
        )
        .is_err());
        assert_eq!(load(&path)?, settings);
        Ok(())
    }

    #[test]
    fn camera_masks_follow_config_symlinks_and_stream_identity() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let config = tmp.path().join("cameras.toml");
        fs::write(&config, "")?;
        let alias = tmp.path().join("alias.toml");
        symlink("cameras.toml", &alias)?;
        let mut cam = Camera {
            id: "gate".into(),
            name: "Gate".into(),
            url: "rtsp://unit-test.invalid/live?token=private".into(),
            codec: "h264".into(),
            force_square_pixels: false,
        };
        let original = camera_path(&config, &cam);
        assert_eq!(camera_path(&alias, &cam), original);
        assert_eq!(camera_path_resolved(&alias.canonicalize()?, &cam), original);
        assert_ne!(camera_path_resolved(&alias, &cam), original);
        assert!(original
            .ends_with("cameras.toml.motion-zones/gate-884b0359368f0ae59135b9ec65d1f706.toml"));
        let saved = Settings {
            sensitivity: 73,
            ..Settings::default()
        };
        save(&original, &saved)?;
        assert!(!fs::read_to_string(&original)?.contains("unit-test.invalid"));
        cam.name = "Entrance".into();
        assert_eq!(load(&camera_path(&alias, &cam))?, saved);
        cam.id = "driveway".into();
        assert_eq!(load(&camera_path(&config, &cam))?, Settings::default());
        cam.id = "gate".into();
        cam.url = "rtsp://replacement.invalid/live".into();
        assert_eq!(load(&camera_path(&config, &cam))?, Settings::default());
        assert_eq!(load(&original)?, saved);
        Ok(())
    }

    #[test]
    fn long_camera_ids_have_distinct_bounded_sidecars() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cfg = tmp.path().join("config.toml");
        let mut cam = Camera {
            id: "a".repeat(217),
            name: "Gate".into(),
            url: "rtsp://example.invalid/live".into(),
            codec: "h264".into(),
            force_square_pixels: false,
        };
        let short = camera_path(&cfg, &cam);
        assert_eq!(short.file_name().unwrap().len(), 255);
        cam.id.push('a');
        let long = camera_path(&cfg, &cam);
        assert!(long.file_name().unwrap().len() < 255);
        let changed = Settings {
            sensitivity: 91,
            ..Settings::default()
        };
        save(&long, &changed)?;
        assert_eq!(load(&long)?, changed);
        assert_ne!(long, short);
        cam.id.push('b');
        assert_ne!(camera_path(&cfg, &cam), long);
        cam.id.pop();
        cam.url.push('2');
        assert_ne!(camera_path(&cfg, &cam), long);
        Ok(())
    }

    #[test]
    fn an_inherited_descriptor_does_not_keep_a_completed_save_locked() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("motion.toml");
        let base = Profile::default();
        let changed = pair();
        let mut inherited = None;
        let result = save_with_sync(&path, &base, &changed, |dir| {
            if inherited.is_none() {
                // Like a subprocess between fork and exec, retain the same open file description.
                inherited = Some(dir.try_clone()?);
                assert!(matches!(
                    File::open(tmp.path())?.try_lock(),
                    Err(fs::TryLockError::WouldBlock)
                ));
            }
            Ok(())
        })?;
        assert_eq!(result, SaveOutcome::Saved);
        assert!(inherited.is_some());
        assert_eq!(
            save_profile_checked(&path, &changed, &base)?,
            SaveOutcome::Saved
        );
        Ok(())
    }

    #[test]
    fn long_profile_names_do_not_alias_or_exceed_the_directory_limit() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let sidecar = |len| settings_path(&tmp.path().join("a".repeat(len)), "gate");
        let original = sidecar(255 - ".motion-zones".len());
        assert_eq!(original.parent().unwrap().file_name().unwrap().len(), 255);
        let long = sidecar(247);
        assert_ne!(long, sidecar(248));
        save(&long, &Settings::default())?;
        assert!(long.is_file());
        Ok(())
    }

    #[test]
    fn cleanup_failure_preserves_a_confirmed_sidecar_exchange() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("gate.toml");
        let replacement = dir.path().join("replacement.toml");
        let original = Settings::default();
        let changed = Settings {
            sensitivity: 81,
            ..Settings::default()
        };
        save(&target, &original)?;
        save(&replacement, &changed)?;
        let (_, checked) = read(&target)?.unwrap();
        let tmp = tempfile::NamedTempFile::new_in(dir.path())?;
        fs::copy(&replacement, tmp.path())?;
        let previous = tmp.path().to_owned();
        assert!(exchange_with_cleanup(
            tmp,
            &target,
            &original.clone().into(),
            &checked,
            |_| { Err(io::ErrorKind::PermissionDenied.into()) },
            || Ok(()),
            || Ok(())
        )?);
        assert_eq!(load(&target)?, changed);
        assert_eq!(load(&previous)?, original);
        assert_eq!(
            save_checked(&target, &changed, &original)?,
            SaveOutcome::Saved
        );
        Ok(())
    }

    // Descriptor exhaustion is process-wide. Keep it off all other tests
    // and cap the number of open files even on a very large workstation.
    fn isolated_limit(test: &str) -> Result<bool> {
        const CHILD: &str = "KESTREL_TEST_LIMITED_FILES";
        if std::env::var_os(CHILD).is_some() {
            return Ok(false);
        }
        let result = std::process::Command::new("/bin/sh")
            .args(["-c", r#"ulimit -n 64 && exec "$@" "#, "kestrel-test"])
            .arg(std::env::current_exe()?)
            .arg("--exact")
            .arg(format!("zones::tests::{test}"))
            .env(CHILD, "yes")
            .output()?;
        let out = String::from_utf8_lossy(&result.stdout);
        assert!(result.status.success() && out.contains("1 passed"), "{out}");
        Ok(true)
    }

    fn exhaust(file: &File, held: &mut Vec<File>) -> io::Result<()> {
        for _ in 0..64 {
            match file.try_clone() {
                Ok(other) => held.push(other),
                Err(e) if e.raw_os_error() == Some(nix::errno::Errno::EMFILE as i32) => {
                    return Ok(())
                }
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::other("Expected descriptor exhaustion"))
    }

    fn interrupt(path: &Path) -> Result<(Profile, File, PathBuf, PathBuf)> {
        interrupt_with(path, false)
    }

    fn interrupt_with(path: &Path, shortage: bool) -> Result<(Profile, File, PathBuf, PathBuf)> {
        let mut original = pair();
        original.day = Settings {
            zones: vec![Zone {
                x: 0.,
                y: 0.,
                w: 1. / WIDTH as f64,
                h: 1. / HEIGHT as f64,
                exclude: false,
                sensitivity: None,
            }],
            ..Settings::default()
        };
        assert_eq!(
            save_profile_checked(path, &Profile::default(), &original)?,
            SaveOutcome::Saved
        );
        let (_, checked) = read(path)?.unwrap();
        let replacement = path.with_extension("replacement");
        save(&replacement, &Settings::default())?;
        let tmp = stage(path)?;
        fs::copy(&replacement, tmp.path())?;
        let previous = tmp.path().to_owned();
        let pending = guard_path(&previous, &original, &checked, tmp.as_file())?;
        let lock = File::open(path.parent().unwrap())?;
        lock.lock()?;
        let mut held = Vec::new();
        let result = exchange_with_cleanup(
            tmp,
            path,
            &original,
            &checked,
            |path| fs::remove_file(path),
            || {
                assert_eq!(path.metadata()?.nlink(), 2);
                assert!(read(path).is_err());
                if shortage {
                    return exhaust(&lock, &mut held);
                }
                Err(io::Error::other("interruption before validation"))
            },
            || Ok(()),
        );
        drop(held);
        let error = result.unwrap_err();
        if shortage {
            assert_eq!(
                error.downcast_ref::<io::Error>().unwrap().raw_os_error(),
                Some(nix::errno::Errno::EMFILE as i32)
            );
        }
        assert!(busy(&load(path).unwrap_err()));
        drop(lock);
        assert!(same_file(&pending, &File::open(path)?));
        Ok((original, checked, previous, pending))
    }

    #[test]
    fn descriptor_shortage_preserves_the_rollback_pair() -> Result<()> {
        if isolated_limit("descriptor_shortage_preserves_the_rollback_pair")? {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("gate.toml");
        let (original, checked, previous, pending) = interrupt_with(&path, true)?;
        assert_eq!(load_profile(&path)?, original);
        assert!(same_file(&path, &checked));
        assert!(!pending.exists() && !previous.exists());
        Ok(())
    }

    #[test]
    fn moved_settings_are_retried_after_ordinary_and_recovery_reads() -> Result<()> {
        for recovering in [false, true] {
            let dir = tempfile::tempdir()?;
            let active = dir.path().join("active");
            let restore = dir.path().join("restore");
            let path = active.join("gate.toml");
            let restored = Settings {
                sensitivity: 72,
                ..Settings::default()
            };
            save(&restore.join("gate.toml"), &restored)?;
            if recovering {
                interrupt(&path)?;
            } else {
                save(&path, &Settings::default())?;
            }
            let loaded = load_with(&path, |file| {
                let read = read(file)?;
                fs::rename(&active, dir.path().join("old"))?;
                fs::rename(&restore, &active)?;
                Ok(read)
            });
            assert!(busy(&loaded.unwrap_err()));
            assert_eq!(load(&path)?, restored);
        }
        Ok(())
    }

    #[test]
    fn an_interrupted_exchange_restores_the_previous_mask_on_load() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("gate.toml");
        let (original, checked, previous, pending) = interrupt(&path)?;
        let reader = File::open(dir.path())?;
        reader.lock_shared()?;
        assert!(busy(&load(&path).unwrap_err()));
        assert!(same_file(&previous, &checked));
        drop(reader);
        assert_eq!(load_profile(&path)?, original);
        assert!(load(&path).is_err());
        let mut sample = crate::changes::Sample::default();
        sample.current[0] = 1;
        sample.previous[0] = 1;
        assert!(sample.score(load_profile(&path)?.at(720)).triggered);
        assert!(!sample.score(load_profile(&path)?.at(0)).triggered);
        assert!(!sample.score(&Settings::default()).triggered);
        assert!(same_file(&path, &checked));
        assert!(!pending.exists() && !previous.exists());
        assert_eq!(
            save_profile_checked(&path, &original, &Profile::default())?,
            SaveOutcome::Saved
        );
        Ok(())
    }

    #[test]
    fn retrying_save_recovers_the_guarded_pair_before_comparing_the_baseline() -> Result<()> {
        for stale in [false, true] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("gate.toml");
            let (original, checked, previous, pending) = interrupt(&path)?;
            let mut baseline = original.clone();
            if stale {
                baseline.day.sensitivity += 1;
            }
            let mut draft = original.clone();
            draft.day.sensitivity = 91;
            let outcome = save_profile_checked(&path, &baseline, &draft)?;
            assert!(!pending.exists() && !previous.exists());
            if stale {
                assert_eq!(outcome, SaveOutcome::Conflict);
                assert!(same_file(&path, &checked));
                assert_eq!(load_profile(&path)?, original);
            } else {
                assert_eq!(outcome, SaveOutcome::Saved);
                assert_eq!(load_profile(&path)?, draft);
            }
        }
        Ok(())
    }

    #[test]
    fn replacement_during_recovery_survives_untouched() -> Result<()> {
        for replace_old in [false, true] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("gate.toml");
            let (_, checked, previous, pending) = interrupt(&path)?;
            let other = dir.path().join("other.toml");
            let replacement = Settings {
                sensitivity: 23,
                ..Settings::default()
            };
            save(&other, &replacement)?;
            let lock = File::open(dir.path())?;
            lock.lock()?;
            let replaced = if replace_old { &previous } else { &path };
            let draft = File::open(&pending)?;
            assert!(recover(&lock, &path, || Ok(fs::rename(&other, replaced)?)).is_err());
            assert_eq!(read(replaced)?.unwrap().0, replacement.into());
            assert!(same_file(&pending, &draft));
            if replace_old {
                assert!(same_file(&path, &draft));
            } else {
                assert!(same_file(&previous, &checked));
            }
        }
        Ok(())
    }

    #[test]
    fn interrupted_save_never_promotes_a_replaced_or_modified_pair() -> Result<()> {
        for case in [
            "same bytes",
            "old contents",
            "draft contents",
            "symlink",
            "unknown guard",
        ] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("gate.toml");
            let (_, _checked, previous, mut pending) = interrupt(&path)?;
            let other = dir.path().join("other.toml");
            save(
                &other,
                &Settings {
                    sensitivity: 45,
                    ..Settings::default()
                },
            )?;
            match case {
                "same bytes" => {
                    fs::copy(&previous, &other)?;
                    fs::rename(&other, &previous)?;
                }
                "old contents" => {
                    fs::copy(&other, &previous)?;
                }
                "draft contents" => {
                    fs::copy(&other, &pending)?;
                }
                "symlink" => {
                    fs::remove_file(&previous)?;
                    symlink(&other, &previous)?;
                }
                _ => {
                    let legacy = previous.with_extension("pending");
                    fs::rename(&pending, &legacy)?;
                    pending = legacy;
                }
            }
            let before = || -> Result<_> {
                Ok([path.as_path(), &previous, &pending]
                    .into_iter()
                    .map(|p| Ok((p.symlink_metadata()?.ino(), fs::read(p)?)))
                    .collect::<io::Result<Vec<_>>>()?)
            };
            let files = before()?;
            assert!(load_profile(&path).is_err(), "{case}");
            assert_eq!(before()?, files);
        }
        Ok(())
    }

    #[test]
    fn unreadable_displaced_file_reports_the_error_after_rollback() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("gate.toml");
        let original = Settings::default();
        save(&path, &original)?;
        let checked = File::open(&path)?;
        checked.set_permissions(fs::Permissions::from_mode(0o000))?;
        if File::open(&path).is_ok() {
            // A privileged process can bypass the test's denial of read access.
            return Ok(());
        }
        let result = exchange(stage(&path)?, &path, &original.clone().into(), &checked);
        checked.set_permissions(fs::Permissions::from_mode(0o600))?;
        let error = result.unwrap_err().downcast::<io::Error>()?;
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(same_file(&path, &checked));
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        assert_eq!(load(&path)?, original);
        assert_eq!(
            save_checked(&path, &original, &original)?,
            SaveOutcome::Saved
        );
        Ok(())
    }

    #[test]
    fn rollback_retains_the_newest_restore_during_the_exchange() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("gate.toml");
        save(&path, &Settings::default())?;
        let (original, checked) = read(&path)?.unwrap();
        let restored = dir.path().join("restored");
        fs::write(&restored, b"first restore")?;
        fs::rename(&restored, &path)?;
        let tmp = tempfile::NamedTempFile::new_in(dir.path())?;
        let previous = tmp.path().to_owned();
        let mut changes = [b"second restore".as_slice(), b"third restore"].into_iter();
        assert!(!exchange_with_cleanup(
            tmp,
            &path,
            &original,
            &checked,
            |path| fs::remove_file(path),
            || Ok(()),
            || {
                if let Some(data) = changes.next() {
                    fs::write(&restored, data)?;
                    fs::rename(&restored, &path)?;
                }
                Ok(())
            }
        )?);
        assert_eq!(fs::read(&path)?, b"third restore");
        assert_eq!(fs::read(&previous)?, b"second restore");
        Ok(())
    }

    #[test]
    fn a_restored_sidecar_cannot_be_clobbered_after_validation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("gate.toml");
        save(&path, &Settings::default())?;
        let (original, checked) = read(&path)?.unwrap();
        let restored = dir.path().join("restored");
        fs::write(&restored, b"a replacement that must survive")?;
        let id = restored.metadata()?.ino();
        fs::rename(&restored, &path)?;
        let tmp = tempfile::NamedTempFile::new_in(dir.path())?;
        assert!(!exchange(tmp, &path, &original, &checked)?);
        assert_eq!(path.metadata()?.ino(), id);
        assert_eq!(fs::read(&path)?, b"a replacement that must survive");
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);

        // O_NOFOLLOW rejects a symlink with an I/O error, but the new
        // inode conclusively proves a conflict even without a read.
        fs::rename(&path, &restored)?;
        symlink(&restored, &path)?;
        assert!(!exchange(stage(&path)?, &path, &original, &checked)?);
        assert_eq!(fs::read_link(&path)?, restored);
        assert_eq!(path.metadata()?.ino(), id);
        Ok(())
    }

    #[test]
    fn retries_flush_the_parent_and_reject_a_replaced_directory() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = settings_path(&tmp.path().join("config.toml"), "gate");
        let base = Settings::default();
        let changed = Settings {
            sensitivity: 72,
            ..base.clone()
        };
        let parent = tmp.path().metadata()?.ino();
        for original in [&base, &changed] {
            let mut calls = 0;
            let outcome = save_with_sync(
                &path,
                &original.clone().into(),
                &changed.clone().into(),
                |dir| {
                    calls += 1;
                    if dir.metadata()?.ino() == parent {
                        Err(io::Error::other("parent sync failed"))
                    } else {
                        Ok(())
                    }
                },
            )?;
            assert_eq!(calls, 2);
            assert_eq!(outcome, SaveOutcome::VisibleNotSynced);
            assert_eq!(load(&path)?, changed);
        }
        let folder = path.parent().unwrap();
        let moved = tmp.path().join("old");
        let outcome = save_with_sync(&path, &changed.clone().into(), &base.clone().into(), |_| {
            if !moved.exists() {
                fs::rename(folder, &moved)?;
                fs::create_dir(folder)?;
            }
            Ok(())
        })?;
        assert_eq!(outcome, SaveOutcome::Conflict);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn a_busy_writer_hides_an_unaccepted_draft() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("gate.toml");
        let original = Settings::default();
        let changed = Settings {
            sensitivity: 90,
            ..original.clone()
        };
        save(&path, &original)?;
        let draft = tmp.path().join("draft.toml");
        save(&draft, &changed)?;
        let lock = File::open(tmp.path())?;
        lock.lock()?;
        fs::rename(&draft, &path)?;
        assert!(load(&path).is_err());
        drop(lock);
        assert_eq!(load(&path)?, changed);
        Ok(())
    }

    #[test]
    fn failed_confirmation_can_recheck_the_exact_publication() -> Result<()> {
        if isolated_limit("failed_confirmation_can_recheck_the_exact_publication")? {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("gate.toml");
        let original = Settings::default();
        let submitted = Settings {
            sensitivity: 77,
            ..Settings::default()
        };
        save(&path, &original)?;
        let mut held = Vec::new();
        let result = save_with_sync(
            &path,
            &original.into(),
            &submitted.clone().into(),
            |folder| {
                folder.sync_all()?;
                exhaust(folder, &mut held)
            },
        );
        drop(held);
        assert_eq!(load(&path)?, submitted);
        let receipt = result.unwrap_err().downcast::<UnconfirmedSave>()?;
        let published = File::open(&path)?;
        let locked = File::open(dir.path())?;
        locked.lock()?;
        assert!(busy(
            &receipt
                .recheck(&path, &submitted.clone().into())
                .unwrap_err()
        ));
        drop(locked);
        assert_eq!(
            receipt.recheck(&path, &submitted.clone().into())?,
            SaveOutcome::Saved
        );
        assert!(same_file(&path, &published));
        let bytes = fs::read(&path)?;
        fs::write(&path, b"invalid replacement")?;
        assert_eq!(
            receipt.recheck(&path, &submitted.clone().into())?,
            SaveOutcome::Conflict
        );
        fs::write(&path, bytes)?;
        save(&path, &submitted)?;
        assert_eq!(
            receipt.recheck(&path, &submitted.clone().into())?,
            SaveOutcome::Conflict
        );
        assert_eq!(load(&path)?, submitted);
        Ok(())
    }

    #[test]
    fn confirmation_rejects_a_restored_copy_between_identity_checks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("gate.toml");
        let copy = dir.path().join("copy.toml");
        let settings = Settings::default();
        save(&path, &settings)?;
        let published = File::open(&path)?;
        fs::copy(&path, &copy)?;
        swap(&path, &copy)?;
        let (actual, observed) = read(&path)?.unwrap();
        assert_eq!(actual, Profile::from(settings));
        swap(&path, &copy)?;
        assert!(check_identity(&path, &published)?);
        assert!(!matches_observed(&path, &published, &observed)?);
        swap(&path, &copy)?;
        assert!(!matches_observed(&path, &published, &observed)?);
        Ok(())
    }

    #[test]
    fn in_place_restore_during_sync_conflicts_with_save() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("gate.toml");
        let backup = dir.path().join("restored.toml");
        let original = Settings::default();
        let submitted = Settings {
            sensitivity: 77,
            ..original.clone()
        };
        let restored = Settings {
            sensitivity: 72,
            ..original.clone()
        };
        save(&backup, &restored)?;
        for existing in [false, true] {
            if existing {
                save(&path, &original)?;
            }
            let outcome = save_with_sync(
                &path,
                &original.clone().into(),
                &submitted.clone().into(),
                |_| {
                    let file = File::open(&path)?;
                    fs::copy(&backup, &path)?;
                    assert!(same_file(&path, &file));
                    Ok(())
                },
            )?;
            assert_eq!(outcome, SaveOutcome::Conflict);
            assert_eq!(load(&path)?, restored);
        }
        Ok(())
    }

    #[test]
    fn a_new_sidecar_must_still_have_one_link_at_confirmation() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("gate.toml");
        let other = tmp.path().join("other");
        let settings = Settings::default();
        let outcome = save_with_sync(
            &path,
            &settings.clone().into(),
            &settings.clone().into(),
            |_| {
                if !other.exists() {
                    fs::hard_link(&path, &other)?;
                }
                Ok(())
            },
        )?;
        assert_eq!(outcome, SaveOutcome::Conflict);
        assert!(load(&path).is_err());
        fs::remove_file(&other)?;
        assert_eq!(load(&path)?, settings);
        Ok(())
    }

    #[test]
    fn competing_drafts_cannot_overwrite_one_another() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = settings_path(&tmp.path().join("config.toml"), "gate");
        let base = Settings::default();
        let first = Settings {
            sensitivity: 70,
            ..base.clone()
        };
        let second = Settings {
            sensitivity: 10,
            ..base.clone()
        };
        let start = std::sync::Barrier::new(2);
        let writer = |settings: &Settings| {
            start.wait();
            save_checked(&path, &base, settings)
        };
        let (a, b) = std::thread::scope(|scope| {
            let a = scope.spawn(|| writer(&first));
            let b = writer(&second);
            (a.join().unwrap(), b)
        });
        let winner = match (a?, b?) {
            (SaveOutcome::Saved, SaveOutcome::Conflict) => &first,
            (SaveOutcome::Conflict, SaveOutcome::Saved) => &second,
            results => panic!("Unexpected concurrent save outcomes {results:?}"),
        };
        assert_eq!(&load(&path)?, winner);
        assert_eq!(save_checked(&path, &base, &base)?, SaveOutcome::Conflict);
        assert_eq!(&load(&path)?, winner);
        fs::remove_file(&path)?;
        assert_eq!(save_checked(&path, winner, &base)?, SaveOutcome::Conflict);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn inherited_directory_descriptor_does_not_keep_the_save_locked() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = settings_path(&tmp.path().join("config.toml"), "gate");
        let base = Settings::default();
        let changed = Settings {
            sensitivity: 90,
            ..base.clone()
        };
        let mut inherited = None;
        let outcome = save_with_sync(
            &path,
            &base.clone().into(),
            &changed.clone().into(),
            |dir| {
                if inherited.is_none() {
                    inherited = Some(dir.try_clone()?);
                }
                dir.sync_all()
            },
        )?;
        assert_eq!(outcome, SaveOutcome::Saved);
        assert!(inherited.is_some());
        assert_eq!(load(&path)?, changed);
        Ok(())
    }

    #[test]
    fn directory_flush_failure_reports_an_already_published_change() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = settings_path(&tmp.path().join("config.toml"), "gate");
        let base = Settings::default();
        let changed = Settings {
            sensitivity: 90,
            ..base.clone()
        };
        let (outcome, receipt) =
            publish(&path, &base.clone().into(), &changed.clone().into(), |_| {
                Err(io::Error::other("synthetic sync failure"))
            })?;
        assert_eq!(outcome, SaveOutcome::VisibleNotSynced);
        assert_eq!(load(&path)?, changed);
        let visible = File::open(&path)?;
        assert_eq!(
            receipt.unwrap().recheck(&path, &changed.clone().into())?,
            SaveOutcome::Saved
        );
        assert!(same_file(&path, &visible));
        assert_eq!(save_checked(&path, &base, &base)?, SaveOutcome::Conflict);
        assert_eq!(save_checked(&path, &changed, &base)?, SaveOutcome::Saved);
        Ok(())
    }

    #[test]
    fn refuses_unrecognized_files_and_links() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cfg = tmp.path().join("one.toml");
        let path = settings_path(&cfg, "gate");
        let settings = Settings::default();
        save(&path, &settings)?;
        let other = settings_path(&cfg, "other");
        fs::hard_link(&path, &other)?;
        assert!(save_checked(&other, &settings, &settings).is_err());
        fs::remove_file(&other)?;
        symlink(&path, &other)?;
        assert!(load(&other).is_err());
        assert!(save_checked(&other, &settings, &settings).is_err());
        assert!(other.is_symlink());
        fs::remove_file(&other)?;
        fs::write(&other, "unrelated = true")?;
        assert!(load(&other).is_err());
        assert!(save_checked(&other, &settings, &settings).is_err());
        assert_eq!(fs::read_to_string(&other)?, "unrelated = true");
        let alias = settings_path(&tmp.path().join("alias.toml"), "gate");
        symlink(path.parent().unwrap(), alias.parent().unwrap())?;
        assert!(load(&alias).is_err());
        assert!(save_checked(&alias, &settings, &settings).is_err());
        assert_eq!(load(&path)?, settings);
        Ok(())
    }
}
