use crate::seal::{self, PlaybackCache, PlaybackStamp};
use anyhow::{ensure, Context, Result};
use nix::fcntl::{openat2, OFlag, OpenHow, ResolveFlag};
use nix::sys::inotify::{AddWatchFlags as Watch, InitFlags, Inotify, WatchDescriptor};
use rusqlite::{Connection, FileControl, OpenFlags, OptionalExtension};
use serde::Deserialize;
use sha2::{Digest, Sha256};
mod desktop;
mod export;
mod marks;
mod notebook;
pub use notebook::{Bookmark, BookmarkSource, Classifier};
mod page;
mod preview;
pub mod recording;
pub use desktop::{Coverage, DesktopFilter, Overview, RecordingDay};
pub use marks::{MARKED_ORIGINS, MAX_MARKS};
pub use page::{ClipKey, EventKey, EventPage, Timeline};
pub use preview::PreviewFrame;
pub use recording::{RecordingMode, RecordingPolicy};
use std::{
    fs::{File, Metadata},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

#[derive(Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub camera: Vec<Camera>,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub allow_insecure_rtsp: bool,
    pub archive_db: Option<PathBuf>,
    pub store: Option<PathBuf>,
    /// Linux filesystem UUID. When set, the recorder requires a pre-existing store.
    pub store_uuid: Option<String>,
    /// Directory selected by recording setup, including its creation time.
    pub store_identity: Option<String>,
    #[serde(default)]
    pub motion_only: bool,
    pub retention_hours: Option<u32>,
    #[serde(default)]
    pub recording: std::collections::BTreeMap<String, RecordingPolicy>,
    pub thumbnails: Option<PathBuf>,
    pub recordings: Option<PathBuf>,
}

#[derive(Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Camera {
    pub id: String,
    pub name: String,
    pub url: String,
    pub codec: String,
    /// Ignore incorrect pixel aspect metadata on this camera during display.
    #[serde(default)]
    pub force_square_pixels: bool,
}

/// Match the exact configured stream without recording its URL in the journal.
pub fn stream_identity(cam: &Camera) -> String {
    format!("{:x}", Sha256::digest(cam.url.as_bytes()))
}

impl Config {
    /// Resolve once, before loading, so retargeting a launch link cannot
    /// silently switch the running process to a different set of sidecars.
    pub fn resolve(path: &Path) -> Result<PathBuf> {
        path.canonicalize()
            .context("Cannot locate the camera configuration")
    }

    pub fn load(path: &Path) -> Result<Self> {
        let file = File::open(path).context("Cannot open the camera configuration")?;
        let version = file.metadata()?;
        let config = Self::read_config(&file)?;
        // A save can roll back between open and lock acquisition. Only
        // start retention from the inode that still occupies this path.
        ensure!(
            seal::unchanged(&version, &file.metadata()?)
                && seal::unchanged(&version, &path.metadata()?),
            "Camera configuration changed during loading"
        );
        Ok(config)
    }

    pub(crate) fn read_config(file: &File) -> Result<Self> {
        // The desktop holds an exclusive lock on the draft from staging
        // through validation of the displaced profile or rollback.
        file.try_lock_shared()
            .context("Cannot verify the camera configuration. Retry after saving.")?;
        use std::io::Read;
        const LIMIT: u64 = 1024 * 1024;
        let mut data = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut data)?;
        ensure!(
            data.len() as u64 <= LIMIT,
            "Camera configuration too large (maximum 1 MiB)"
        );
        Self::parse(std::str::from_utf8(&data).context("Camera configuration requires UTF-8")?)
    }
    pub fn parse(data: &str) -> Result<Self> {
        // Do not include the TOML parser's excerpt. It can expose authentication data.
        let mut c: Self = toml::from_str(data).map_err(|_| {
            anyhow::anyhow!("Invalid camera configuration. Check the example TOML file.")
        })?;
        c.validate()?;
        if let Some(identity) = &mut c.store_identity {
            identity.make_ascii_lowercase();
        }
        Ok(c)
    }
    fn validate(&self) -> Result<()> {
        if let Some(hours) = self.retention_hours {
            ensure!(
                self.motion_only && (1..=8760).contains(&hours),
                "Set motion_only and choose 1 to 8760 hours for event retention"
            );
        }
        for (id, policy) in &self.recording {
            ensure!(
                self.camera.iter().any(|c| &c.id == id),
                "Unknown camera in recording settings."
            );
            policy.validate()?;
        }
        if let Some(identity) = &self.store_identity {
            ensure!(
                self.store.as_ref().is_some_and(|p| p.is_absolute())
                    && identity.len() == 64
                    && identity.bytes().all(|b| b.is_ascii_hexdigit()),
                "Choose the recording folder again to verify its identity"
            );
        }
        if let Some(uuid) = &self.store_uuid {
            ensure!(
                self.store.as_ref().is_some_and(|p| p.is_absolute())
                    && !uuid.is_empty()
                    && uuid.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'),
                "Use an absolute store path and a filesystem UUID for store_uuid"
            );
        }
        ensure!(
            self.password.is_empty() || !self.username.is_empty(),
            "A password requires a username"
        );
        ensure!(
            !self.camera.is_empty() && self.camera.len() <= 36,
            "Choose 1 to 36 cameras"
        );
        let mut seen = std::collections::HashSet::new();
        for (n, c) in self.camera.iter().enumerate() {
            ensure!(
                !c.id.is_empty()
                    && c.id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                    && seen.insert(&c.id),
                "Invalid or duplicate ID at camera {}",
                n + 1
            );
            ensure!(
                !c.name.trim().is_empty(),
                "Name required at camera {}",
                n + 1
            );
            ensure!(
                c.codec == "h264" || c.codec == "h265",
                "Use h264 or h265 for camera {}",
                n + 1
            );
            let authority = c
                .url
                .strip_prefix("rtsp://")
                .or_else(|| c.url.strip_prefix("rtsps://"))
                .and_then(|url| url.split(['/', '?', '#']).next())
                .unwrap_or_default();
            ensure!(
                !authority.is_empty()
                    && !authority.contains('@')
                    && !c.url.contains(char::is_whitespace),
                "Invalid RTSP URL at camera {}. Use the separate login fields.",
                n + 1
            );
        }
        Ok(())
    }

    pub fn native_store(&self) -> Result<&Path> {
        let root = self.store.as_deref().context("No store")?;
        if self.store_uuid.is_some() || self.store_identity.is_some() {
            let directory = File::options()
                .read(true)
                .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NONBLOCK).bits())
                .open(root)?;
            crate::storage::verify_uuid(&directory, self)?;
        }
        Ok(root)
    }

    /// A missing index is meaningful only on the configured disk.
    pub fn has_recording_index(&self) -> Result<bool> {
        let Some(path) = self.store.as_deref() else {
            return Ok(false);
        };
        let directory = match File::options()
            .read(true)
            .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NONBLOCK).bits())
            .open(path)
        {
            Ok(directory) => directory,
            // An unguarded legacy profile may name a store the recorder
            // has never created. A configured UUID must always be present.
            Err(e)
                if self.store_uuid.is_none()
                    && self.store_identity.is_none()
                    && e.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(false)
            }
            Err(e) => return Err(e.into()),
        };
        self.probe_index(&directory, path)
    }

    fn probe_index(&self, directory: &File, path: &Path) -> Result<bool> {
        crate::storage::verify_uuid(directory, self)?;
        let info = directory.metadata()?;
        let index = PathBuf::from(format!("/proc/self/fd/{}/index.db", directory.as_raw_fd()));
        let found = match index.symlink_metadata() {
            Ok(entry) => {
                ensure!(
                    entry.is_file() && entry.dev() == info.dev(),
                    "Invalid recording index"
                );
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        let current = path.metadata()?;
        ensure!(
            (info.dev(), info.ino()) == (current.dev(), current.ino()),
            "Recording store changed while checking the index"
        );
        Ok(found)
    }

    /// Reading an archive or running --sample does not contact any camera.
    pub fn check_transport(&self) -> Result<()> {
        if !self.username.is_empty() && self.camera.iter().any(|c| c.url.starts_with("rtsp://")) {
            ensure!(self.allow_insecure_rtsp,
                "A camera uses unencrypted RTSP with credentials. Use rtsps:// or explicitly set allow_insecure_rtsp = true for a trusted network.");
            eprintln!(
                "Using unencrypted RTSP. Basic authentication can expose the camera password."
            );
        }
        Ok(())
    }
}

// Each entry spans one or more units on a uniform grid.
pub fn layout(n: usize, balanced: bool) -> Vec<(i32, i32, i32, i32)> {
    let mut tiles = Vec::new();
    if n == 10 {
        // Two large previews / eight small or three rows proportional to tile width.
        if balanced {
            for i in 0..6 {
                tiles.push((i % 3 * 4, i / 3 * 4, 4, 4));
            }
            for i in 0..4 {
                tiles.push((i * 3, 8, 3, 3));
            }
        } else {
            for i in 0..2 {
                tiles.push((i * 2, 0, 2, 2));
            }
            for i in 0..8 {
                tiles.push((i % 4, i / 4 + 2, 1, 1));
            }
        }
    } else {
        let cols = (n as f64).sqrt().ceil() as i32;
        for i in 0..n as i32 {
            tiles.push((i % cols, i / cols, 1, 1));
        }
    }
    tiles
}

#[derive(Clone)]
pub struct Event {
    /// Imported detections can share the same camera, label and second.
    pub id: Option<String>,
    /// Distinguish repeated copies of the same imported detection.
    pub row: Option<i64>,
    pub camera: usize,
    pub label: String,
    pub thumbnail: Option<PathBuf>,
    pub start: i64,
    pub end: i64,
    /// Original half-open bounds for clip selection and cross-camera seeks.
    pub exact_start: f64,
    pub exact_end: f64,
    /// Exact span before expanding the integer bounds for clip lookup.
    pub duration: f64,
}

#[derive(Clone)]
pub struct Clip {
    pub path: PathBuf,
    pub start: f64,
    pub end: f64,
    identity: Metadata,
    journal: Option<MotionKey>,
    stamp: PlaybackStamp,
    trigger_ms: Box<[u32]>,
    // Non-motion recordings still require exact catalog membership on reopen.
    indexed: Option<(bool, String, String)>,
    // An imported incident may revisit thousands of unindexed rows. This
    // is only a lookup hint and never replaces the identity checks.
    imported_rowid: Option<i64>,
    // A redacted export reader may no longer have every camera in scope.
    // Keep the original exact-spelling requirement across reopen.
    exact_camera: bool,
    // Browser handles cross into a fresh reader for each range request.
    // Never let that reader reinterpret the granted camera or path.
    exact_index: bool,
}

/// Keep the version verified at open with its descriptor. A later read of
/// the descriptor's metadata alone could describe an unverified edit.
pub struct PlaybackFile {
    file: File,
    identity: Metadata,
}

impl PlaybackFile {
    pub fn checked_parts(&self) -> Result<(&File, &Metadata)> {
        ensure!(
            seal::unchanged(&self.identity, &self.file.metadata()?),
            "Recording changed after verification"
        );
        Ok((&self.file, &self.identity))
    }

    pub fn into_file(self) -> File {
        self.file
    }
}

impl Clip {
    /// Times of detector hits known at publication, in the recording clock.
    pub fn motion_times(&self) -> impl Iterator<Item = f64> + '_ {
        self.trigger_ms
            .iter()
            .map(|&ms| self.start + f64::from(ms) / 1000.)
    }

    pub fn metadata(&self) -> &Metadata {
        &self.identity
    }

    pub fn same_recording(&self, other: &Self) -> bool {
        let a = self.metadata();
        let b = other.metadata();
        self.path == other.path
            && self.start == other.start
            && self.journal.is_some() == other.journal.is_some()
            && self.stamp == other.stamp
            && (!matches!(self.stamp, PlaybackStamp::Sealed(_)) || seal::unchanged(a, b))
            && a.dev() == b.dev()
            && a.ino() == b.ino()
            && a.len() == b.len()
            && matches!((a.modified(), b.modified()), (Ok(x), Ok(y)) if x == y)
    }

    /// Deduplicate aliases only after matching the camera. Keep the chosen
    /// catalog spelling for every subsequent open and publication check.
    pub fn same_export_source(&self, other: &Self) -> bool {
        self.start == other.start
            && self.end == other.end
            && seal::unchanged(&self.identity, &other.identity)
            && self.journal.is_some() == other.journal.is_some()
            && self.stamp == other.stamp
    }
}

#[derive(Clone)]
struct MotionKey {
    path: String,
    camera: String,
    source: Option<String>,
}

struct ClipScan {
    range: std::ops::Range<f64>,
    grouped: bool,
    motion: bool,
    max_rows: Option<usize>,
}

struct Publication {
    // A row with no valid stamp differs from an absent journal row.
    stamp: Option<PlaybackStamp>,
    marks: Box<[u32]>,
}

#[derive(PartialEq)]
struct StreamScope {
    camera: String,
    source: String,
}

impl StreamScope {
    fn new(cam: &Camera) -> Self {
        Self {
            camera: cam.id.clone(),
            source: stream_identity(cam),
        }
    }
}

/// Distinguish a retired candidate from a replaced catalog. Other errors,
/// including a temporarily unavailable disk or query, remain retryable.
#[derive(Debug, Eq, PartialEq)]
pub enum LookupFailure {
    ArchiveChanged,
    ClipGone,
}

impl std::fmt::Display for LookupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ArchiveChanged => "Archive changed",
            Self::ClipGone => "Recording no longer available",
        })
    }
}

impl std::error::Error for LookupFailure {}

/// Identity of both handles pinned by one scan. Normal commits, including
/// WAL writes, can change the index contents without replacing the catalog.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ArchiveIdentity {
    native: bool,
    directory: (u64, u64),
    catalog: (u64, u64),
}

impl ArchiveIdentity {
    /// A timed desktop operation needs its own connection. Reopen only
    /// the exact store and catalog that supplied the selected recording.
    pub fn reopen_desktop(self, cfg: &Config) -> Result<Archive> {
        let db = Archive::reader(cfg, self.native)?;
        ensure!(db.identity == self, LookupFailure::ArchiveChanged);
        Ok(db)
    }
}

pub struct Archive {
    db: Connection,
    // Long-lived search cursors hold SQLite snapshots. Never let those
    // snapshots supply a candidate's final publication check.
    search: Connection,
    root: PathBuf,
    configured_root: PathBuf,
    directory: File,
    identity: ArchiveIdentity,
    motion_listing: bool,
    // Only a still-published edge authorizes the exact native tuple cutoff.
    // Check it in the same SQLite snapshot as the browser's event list.
    native_edge_present: bool,
    playback_cache: PlaybackCache,
    imported_selection: Option<export::Membership>,
    exact_cameras: std::collections::HashSet<String>,
    exact_index: bool,
    canceled: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    stream: Option<StreamScope>,
    // Imported event pages have an exact camera ID but no native stream journal.
    imported_camera: Option<String>,
    pub events: Vec<Event>,
    pub overview: Overview,
}

/// Maximum total path and camera metadata retained by an incident scan.
pub const INCIDENT_METADATA_BYTES: usize = 32 << 20;

#[derive(Debug)]
pub struct IncidentMetadataLimit;

impl std::fmt::Display for IncidentMetadataLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Incident metadata budget exceeded")
    }
}

impl std::error::Error for IncidentMetadataLimit {}

enum ClipQuery {
    Bookmark,
    Window {
        grouped: bool,
        max_rows: Option<usize>,
    },
    Incident,
}

enum Listing {
    Imported,
    Motion,
    Footage,
}

enum Scope<'a> {
    Desktop(Option<usize>, &'a DesktopFilter),
    Web {
        camera: usize,
        limit: usize,
        page: &'a EventPage,
        comparison: bool,
    },
}

/// One browser-local time converted to an absolute instant by the caller.
/// Bound the search window independently of the length of a motion event.
#[derive(Clone, Copy)]
pub struct Moment(f64, Option<(f64, f64)>);

impl Moment {
    const RADIUS: f64 = 1800.;

    pub fn new(seconds: i64) -> Option<Self> {
        Self::precise(seconds as f64)
    }

    pub fn precise(seconds: f64) -> Option<Self> {
        Self::search(seconds, false)
    }

    pub fn search(seconds: f64, imported: bool) -> Option<Self> {
        let first = if imported { -62_135_596_800.0 } else { 0.0 };
        (first..253_402_300_800.0)
            .contains(&seconds)
            .then_some(Self(seconds, None))
    }

    /// Compare and Follow operate on an existing recording. Imported
    /// playback accepts the full JavaScript Date range, even where the
    /// civil calendar used for manually entering a Jump cannot represent it.
    pub fn playhead(seconds: f64, imported: bool) -> Option<Self> {
        if imported {
            (-8_640_000_000_000.0..8_640_000_000_000.0)
                .contains(&seconds)
                .then_some(Self(seconds, None))
        } else {
            Self::precise(seconds)
        }
    }

    pub fn following(self, target: &Clip) -> Self {
        Self(self.0, Some((target.start, target.end)))
    }

    pub fn distance(self, clip: &Clip) -> f64 {
        let when = self.0;
        (clip.start - when).max(when - clip.end).max(0.)
    }
}

// Camera IDs are exact strings. Override imported NOCASE/RTRIM collations
// and reject numeric storage before ranking or opening any candidate. Keep
// the column bare on the equality side so ordinary camera indexes still work.
const CAMERA_MATCH: &str = "camera COLLATE BINARY=:camera AND typeof(camera)='text'";

// Restored origins can lack the recorder's primary key. Check uniqueness
// before matching the source so a second stream cannot claim the same clip.
// CAST(... AS BLOB) uses the database encoding. Also check the UTF-8 bytes
// used by the filesystem, supplied directly on reopen or derived during scans.
fn origin_match(source: &str, bytes: &str) -> String {
    format!(
        "(SELECT COUNT(*)=1 AND MIN(typeof(o.path)='text' AND typeof(o.source)='text'
            AND o.source COLLATE BINARY={source})
          FROM motion_origins o
          WHERE o.path COLLATE BINARY IN (m.path,CAST(m.path AS BLOB),{bytes}))"
    )
}

fn recording_path(root: &Path, indexed: &Path) -> PathBuf {
    root.join(
        indexed
            .strip_prefix("/media/frigate/recordings")
            .unwrap_or(indexed),
    )
}

// Only for vetoing access. Never use a normalized path to establish a
// binding, open media, or authorize removal. Native opens forbid symlinks
// and mount crossings, so compare components without touching the disk.
fn dispute_key(root: &Path, path: &Path, direct: bool) -> Option<PathBuf> {
    use std::path::Component;
    let mapped = if direct {
        root.join(path)
    } else {
        recording_path(root, path)
    };
    let mut key = PathBuf::new();
    for part in mapped.strip_prefix(root).ok()?.components() {
        match part {
            Component::Normal(name) => key.push(name),
            Component::CurDir => (),
            Component::ParentDir if key.pop() => (),
            _ => return None,
        }
    }
    Some(key)
}

/// Install the native dispute comparison on a pinned catalog connection.
pub fn register_dispute_paths(db: &Connection, root: &Path) -> rusqlite::Result<()> {
    use rusqlite::{functions::FunctionFlags, types::ValueRef};
    let root = root.to_owned();
    db.create_scalar_function(
        "kestrel_dispute_key",
        2,
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_DIRECTONLY,
        move |ctx| {
            let bytes = match ctx.get_raw(0) {
                ValueRef::Text(bytes) | ValueRef::Blob(bytes) => bytes,
                _ => return Ok(None),
            };
            let direct = ctx.get::<bool>(1)?;
            Ok(std::str::from_utf8(bytes)
                .ok()
                .and_then(|s| dispute_key(&root, Path::new(s), direct))
                .map(|key| key.into_os_string().into_encoded_bytes()))
        },
    )
}

// Keep the original comparison (including the column's collation). Build
// the extra set once per statement, not once per clip. A restored binary
// key can use either filesystem UTF-8 or the catalog's text encoding.
// Include both meanings if the store itself is under the Frigate prefix.
fn alias_paths(rows: &str) -> String {
    format!(
        "(SELECT path AS raw,path AS value FROM ({rows})
               UNION ALL SELECT path,CAST(path AS TEXT) FROM ({rows}) WHERE typeof(path)='blob') p
         CROSS JOIN (SELECT 0 AS direct UNION ALL SELECT 1) mode"
    )
}

fn alias_match(path: &str, direct: bool, rows: &str) -> String {
    let direct = u8::from(direct);
    let paths = alias_paths(rows);
    format!(
        "COALESCE(kestrel_dispute_key({path},{direct}) IN (
             SELECT kestrel_dispute_key(p.value,mode.direct) FROM {paths}),0)"
    )
}

fn dispute_match(path: &str, bytes: &str, direct: bool) -> String {
    let aliases = alias_match(path, direct, "SELECT path FROM main.motion_disputes");
    format!(
        "(EXISTS (SELECT 1 FROM main.motion_disputes d
                 WHERE d.path IN ({path},{bytes},CAST({path} AS BLOB))) OR {aliases})"
    )
}

/// Check a native recording against the live dispute table. The recorder
/// uses literal store paths, while playback also accepts the Frigate prefix.
pub fn motion_disputed(db: &Connection, path: &str, direct: bool) -> rusqlite::Result<bool> {
    db.prepare_cached(&format!("SELECT {}", dispute_match("?1", "?2", direct)))?
        .query_row((path, path.as_bytes()), |row| row.get(0))
}

// All spellings except an ordinary absolute path. Keep this predicate
// identical to the recorder's partial index so mixed stores can skip
// published history when probing a continuous file by its absolute name.
pub const POSSIBLE_ALIAS: &str = "typeof(path)='blob' OR substr(path,1,1)<>'/'
    OR instr(path||'/','//') OR instr(path||'/','/./') OR instr(path||'/','/../')
    OR instr(path,'/media/frigate/recordings/')=1";

// A second journal or origin name can assign footage to another camera,
// even if both rows are published and match the file stamp. For ordinary
// absolute names, only noncanonical entries can conflict. For other names,
// group all spellings once per statement, counting each original path only
// once across the two mappings and both possible binary encodings. Literal
// duplicates are checked separately using each table's exact lookup.
fn scoped_alias(table: &str) -> String {
    let sparse = alias_match(
        "m.path",
        false,
        &format!("SELECT path FROM main.{table} WHERE {POSSIBLE_ALIAS}"),
    );
    let all = alias_paths(&format!("SELECT path FROM main.{table}"));
    format!(
        "CASE WHEN ({POSSIBLE_ALIAS}) THEN
            COALESCE(kestrel_dispute_key(m.path,0) IN (
                SELECT kestrel_dispute_key(p.value,mode.direct) FROM {all}
                GROUP BY 1 HAVING COUNT(DISTINCT p.raw COLLATE BINARY)>1),0)
         ELSE {sparse} END"
    )
}

// For a single lookup, stop at the first other name instead of grouping
// the journal. The caller checks literal rows in the same snapshot, even
// when deciding whether an unjournaled continuous clip can be played.
fn catalog_alias(table: &str, root: &Path, indexed: &str) -> String {
    let canonical = dispute_key(root, Path::new(indexed), false)
        .is_some_and(|key| root.join(key).as_os_str() == indexed);
    let rows = if canonical {
        format!("SELECT path FROM main.{table} WHERE {POSSIBLE_ALIAS}")
    } else {
        format!("SELECT path FROM main.{table}")
    };
    let paths = alias_paths(&rows);
    format!(
        "EXISTS(SELECT 1 FROM {paths} WHERE p.raw COLLATE BINARY IS NOT ?1
             AND kestrel_dispute_key(p.value,mode.direct)=kestrel_dispute_key(?1,0))"
    )
}

// A matching published row is already in scope. Reject a second journal
// row before grouping events or spending a playback slot. Like publication,
// use the journal's collation and include pending rows and binary paths.
fn scoped_journal_match(source: &str, has_disputes: bool) -> String {
    let bytes = "kestrel_path_bytes(m.path)";
    let origin = origin_match(source, bytes);
    // A restored stream binding can outlive its journal row. Check the
    // remaining names independently before grouping or ranking clips.
    let other_origin = scoped_alias("motion_origins");
    let paths = format!("(m.path,{bytes},CAST(m.path AS BLOB))");
    let alias = scoped_alias("motion_clips");
    // Older archives have no dispute table. When present, use the same
    // path collation and byte representations as the final publication check.
    let undisputed = if has_disputes {
        format!("AND NOT {}", dispute_match("m.path", bytes, false))
    } else {
        String::new()
    };
    format!(
        "{origin} AND NOT ({other_origin}) AND NOT EXISTS (SELECT 1 FROM motion_clips j
            WHERE j.path IN {paths} LIMIT 1 OFFSET 1) AND NOT ({alias}) {undisputed}"
    )
}

/// Group adjacent published clips exactly as in the recorder's motion view.
/// SQLite cannot push a camera restriction through both window functions.
/// The web query binds both camera (?2) and source (?3) before either window
/// runs. Other streams must never extend or join this stream's events.
/// Scoped SQL targets the current recorder schema, including motion_disputes.
pub fn motion_events_sql(scoped: bool) -> String {
    if scoped {
        scoped_motion_sql(true)
    } else {
        grouped_motion_sql("")
    }
}

fn scoped_motion_sql(has_disputes: bool) -> String {
    grouped_motion_sql(&scoped_motion(has_disputes))
}

// The cursor and event groups must agree on publication. A case-folded
// replacement at the cut must not inherit a previous clip's strict cutoff.
fn scoped_motion(has_disputes: bool) -> String {
    format!("AND m.camera COLLATE BINARY=?2 AND typeof(m.camera)='text'
         AND typeof(m.path)='text' AND {}
         AND EXISTS (SELECT 1 FROM recordings r WHERE r.path COLLATE BINARY=m.path AND typeof(r.path)='text'
            AND r.camera COLLATE BINARY=m.camera AND typeof(r.camera)='text'
            AND r.start_time=m.start_time AND r.end_time=m.end_time)", scoped_journal_match("?3", has_disputes))
}

fn grouped_motion_sql(filter: &str) -> String {
    // A nested clip can end before an earlier one. Compare with the furthest
    // prior end, then assign all peers at a tied start to the same batch.
    format!(
        "WITH cuts AS (
            SELECT camera,start_time,end_time, CASE WHEN start_time <= MAX(end_time) OVER
                (PARTITION BY camera COLLATE BINARY ORDER BY start_time,end_time DESC
                 ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING)
                + 1.0 THEN 0 ELSE 1 END AS new_event
            FROM motion_clips m WHERE state=1 {filter}
              AND typeof(start_time) IN ('integer','real')
              AND typeof(end_time) IN ('integer','real')
              AND start_time>=0 AND end_time>start_time AND end_time<=253402300800
         ), numbered AS (
            SELECT *, SUM(new_event) OVER
                (PARTITION BY camera COLLATE BINARY ORDER BY start_time RANGE UNBOUNDED PRECEDING) AS batch FROM cuts
         )
         SELECT camera, MIN(start_time) AS start_time, MAX(end_time) AS end_time
         FROM numbered GROUP BY camera COLLATE BINARY,batch"
    )
}

// HasMoved checks the currently named inode. A temporary replacement can
// pass both SQLite checks and be swapped back before the final stat. Keep
// a short-lived watch on the pinned inode and each directory leading to it
// while opening. For a search-only directory, watch its name in the
// enclosing directory instead. Ignore unrelated siblings and WAL activity.
struct CatalogPin {
    file: File,
    changes: Inotify,
    entries: Vec<(WatchDescriptor, std::ffi::OsString)>,
}

impl CatalogPin {
    fn open(index: &Path) -> Result<Self> {
        let changes = Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK)?;
        let moved = Watch::IN_MOVE_SELF | Watch::IN_DELETE_SELF;
        let mut entries = Vec::new();
        let parents = index.ancestors().skip(1).collect::<Vec<_>>();
        // Bind aliases can revisit an inode. Never replace an earlier
        // child-name watch when adding a second guard on that inode.
        let directory = moved
            | Watch::IN_ONLYDIR
            | Watch::IN_DONT_FOLLOW
            | Watch::from_bits_retain(nix::libc::IN_MASK_ADD);
        for parent in parents.into_iter().rev().skip(1) {
            match changes.add_watch(parent, directory) {
                Ok(_) => {}
                Err(nix::errno::Errno::EACCES) => {
                    // Keep the enclosing directory's own move/delete guard.
                    // If it too is search-only we cannot prove this entry
                    // stayed in place through both opens, so fail closed.
                    let outer = parent.parent().context("Missing catalog ancestor")?;
                    let name = parent.file_name().context("Missing catalog directory")?;
                    let wd =
                        changes.add_watch(outer, directory | Watch::IN_MOVE | Watch::IN_DELETE)?;
                    ensure!(
                        parent.symlink_metadata()?.is_dir(),
                        "Invalid catalog directory"
                    );
                    entries.push((wd, name.to_owned()));
                }
                Err(error) => return Err(error.into()),
            }
        }
        // Closing a normal descriptor can release SQLite's POSIX locks on
        // this inode elsewhere in the process. O_PATH only pins the inode.
        let file = File::options()
            .read(true)
            .custom_flags((OFlag::O_PATH | OFlag::O_NOFOLLOW).bits())
            .open(index)?;
        ensure!(file.metadata()?.is_file(), "Invalid recording index");
        // Unlink changes the link count. DELETE_SELF can wait for close.
        let fd = format!("/proc/self/fd/{}", file.as_raw_fd());
        changes.add_watch(fd.as_str(), moved | Watch::IN_ATTRIB)?;
        let pin = Self {
            file,
            changes,
            entries,
        };
        pin.verify(index)?;
        Ok(pin)
    }

    fn verify(&self, index: &Path) -> Result<()> {
        let info = self.file.metadata()?;
        let catalog = index.symlink_metadata()?;
        ensure!(
            (catalog.dev(), catalog.ino()) == (info.dev(), info.ino()),
            "Recording index changed while opening"
        );
        // Drain past unrelated names, but never wait indefinitely for
        // a busy directory. Self events and queue overflow have no name.
        for _ in 0..16 {
            match self.changes.read_events() {
                Err(nix::errno::Errno::EAGAIN) => return Ok(()),
                Err(error) => return Err(error.into()),
                Ok(events) => {
                    for event in events {
                        let name = event
                            .name
                            .context("Recording index changed while opening")?;
                        ensure!(
                            !self.entries.contains(&(event.wd, name)),
                            "Recording index changed while opening"
                        );
                    }
                }
            }
        }
        anyhow::bail!("Recording directory too busy to verify")
    }
}

impl Archive {
    fn reader(cfg: &Config, native: bool) -> Result<Self> {
        let configured_root = std::path::absolute(if native {
            cfg.native_store()?
        } else {
            cfg.recordings.as_deref().context("No media directory")?
        })?;
        let root = configured_root.canonicalize()?;
        let directory = File::options()
            .read(true)
            .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
            .open(&root)?;
        let pinned = directory.metadata()?;
        let index = if native {
            crate::storage::verify_uuid(&directory, cfg)?;
            root.join("index.db")
        } else {
            // Existing imports may use a symlink to an external catalog.
            cfg.archive_db
                .as_ref()
                .context("No archive")?
                .canonicalize()?
        };
        let catalog = CatalogPin::open(&index)?;
        let info = catalog.file.metadata()?;
        ensure!(
            !native || info.dev() == pinned.dev(),
            "Invalid recording index"
        );
        let open = || {
            Connection::open_with_flags(
                &index,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
        };
        let db = open()?;
        let search = open()?;
        // Ask SQLite to check its actual open file. Stat alone could miss a
        // swap during open. Capture the identity now, never on a later lookup.
        for connection in [&db, &search] {
            let mut moved = 1;
            connection.file_control(rusqlite::DEFAULT_NAME, FileControl::HasMoved(&mut moved))?;
            ensure!(moved == 0, "Recording index changed while opening");
            if native {
                use rusqlite::{functions::FunctionFlags, types::ValueRef};
                register_dispute_paths(connection, &root)?;
                connection.create_scalar_function(
                    "kestrel_path_bytes",
                    1,
                    FunctionFlags::SQLITE_UTF8
                        | FunctionFlags::SQLITE_DETERMINISTIC
                        | FunctionFlags::SQLITE_DIRECTONLY,
                    |ctx| {
                        Ok(match ctx.get_raw(0) {
                            ValueRef::Text(bytes) => Some(bytes.to_vec()),
                            _ => None,
                        })
                    },
                )?;
            }
        }
        catalog.verify(&index)?;
        let current = root.metadata()?;
        ensure!(
            (current.dev(), current.ino()) == (pinned.dev(), pinned.ino()),
            "Recording store changed while opening the index"
        );
        Ok(Self {
            playback_cache: PlaybackCache::default(),
            imported_selection: None,
            exact_index: native,
            // Profile IDs are ASCII. A case-insensitive import may supply
            // an alias only when no other configured camera claims it.
            exact_cameras: cfg
                .camera
                .iter()
                .filter(|cam| {
                    !native
                        && cfg.camera.iter().any(|other| {
                            cam.id != other.id && cam.id.eq_ignore_ascii_case(&other.id)
                        })
                })
                .map(|cam| cam.id.clone())
                .collect(),
            canceled: None,
            db,
            search,
            root,
            configured_root,
            directory,
            identity: ArchiveIdentity {
                native,
                directory: (pinned.dev(), pinned.ino()),
                catalog: (info.dev(), info.ino()),
            },
            motion_listing: native,
            native_edge_present: false,
            stream: None,
            imported_camera: None,
            events: Vec::new(),
            overview: Overview::default(),
        })
    }

    /// A store may retain playable motion events after switching to continuous recording.
    pub fn has_motion_index(cfg: &Config) -> Result<bool> {
        if !cfg.has_recording_index()? {
            return Ok(false);
        }
        Ok(Self::motion_reader(cfg)?.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name COLLATE NOCASE='motion_events' AND type IN ('view','table'))",
                [],
                |row| row.get::<_, bool>(0),
            )?)
    }

    pub fn motion(cfg: &Config) -> Result<Self> {
        Self::desktop(cfg, true, false, None)
    }

    /// A desktop camera selection narrows the index scan by ID, preserving
    /// imported thumbnails and recordings made before stream binding.
    pub fn desktop(
        cfg: &Config,
        native: bool,
        footage: bool,
        camera: Option<usize>,
    ) -> Result<Self> {
        Self::desktop_filtered(cfg, native, footage, camera, &DesktopFilter::default())
    }

    pub fn desktop_filtered(
        cfg: &Config,
        native: bool,
        footage: bool,
        camera: Option<usize>,
        filter: &DesktopFilter,
    ) -> Result<Self> {
        Self::desktop_filtered_active(cfg, native, footage, camera, filter, || false)
    }

    /// Interrupt the actual sort/group scan when a desktop listing is dismissed.
    /// The returned reader has no lingering interest in this one request.
    pub fn desktop_filtered_active(
        cfg: &Config,
        native: bool,
        footage: bool,
        camera: Option<usize>,
        filter: &DesktopFilter,
        cancelled: impl Fn() -> bool + Send + 'static,
    ) -> Result<Self> {
        let listing = match (footage, native) {
            (true, _) => Listing::Footage,
            (false, true) => Listing::Motion,
            (false, false) => Listing::Imported,
        };
        let mut archive = Self::read(
            cfg,
            native,
            listing,
            Scope::Desktop(camera, filter),
            Some(Box::new(cancelled)),
        )?;
        archive.db.progress_handler(0, None::<fn() -> bool>)?;
        Ok(archive)
    }

    /// Apply the camera restriction before the result limit. Busy cameras
    /// must not push a quieter camera's history out of its own event list.
    pub fn camera_events(cfg: &Config, native: bool, camera: usize, limit: usize) -> Result<Self> {
        Self::camera_events_near(cfg, native, camera, limit, None)
    }

    pub fn camera_events_near(
        cfg: &Config,
        native: bool,
        camera: usize,
        limit: usize,
        at: Option<Moment>,
    ) -> Result<Self> {
        let page = at.map_or(EventPage::Latest, EventPage::Near);
        Self::camera_event_page(cfg, native, camera, limit, &page)
    }

    pub fn camera_event_page(
        cfg: &Config,
        native: bool,
        camera: usize,
        limit: usize,
        page: &EventPage,
    ) -> Result<Self> {
        let listing = if native {
            Listing::Motion
        } else {
            Listing::Imported
        };
        Self::read(
            cfg,
            native,
            listing,
            Scope::Web {
                camera,
                limit,
                page,
                comparison: false,
            },
            None,
        )
    }

    /// Reserve only events that overlap a recording covering this playhead.
    /// The ordinary camera, metadata, time and candidate bounds still apply.
    pub fn imported_comparison_events(
        cfg: &Config,
        camera: usize,
        limit: usize,
        at: Moment,
    ) -> Result<Self> {
        Self::read(
            cfg,
            false,
            Listing::Imported,
            Scope::Web {
                camera,
                limit,
                page: &EventPage::Near(at),
                comparison: true,
            },
            None,
        )
    }

    pub fn identity(&self) -> ArchiveIdentity {
        self.identity
    }

    pub fn same_archive(&self, other: &Self) -> bool {
        self.identity == other.identity
    }

    /// Open a read-only handle for targeted lookups without scanning all events.
    pub fn motion_reader(cfg: &Config) -> Result<Self> {
        Self::reader(cfg, true)
    }

    /// Recreate the web catalog's scope for each range request. Desktop
    /// readers deliberately retain access to pre-origin recordings.
    pub fn stream_reader(cfg: &Config, camera: usize) -> Result<Self> {
        let cam = cfg.camera.get(camera).context("Missing camera")?;
        let deadline = page::deadline();
        let mut archive = Self::motion_reader(cfg)?;
        page::limit_query_work(&mut archive.db, deadline)?;
        page::limit_query_work(&mut archive.search, deadline)?;
        archive.stream = Some(StreamScope::new(cam));
        Ok(archive)
    }

    /// Byte-range requests only need the pinned archive and the selected clip.
    pub fn imported_reader(cfg: &Config) -> Result<Self> {
        Self::reader(cfg, false)
    }

    pub fn open(cfg: &Config) -> Result<Self> {
        Self::desktop(cfg, false, false, None)
    }
    pub fn footage(cfg: &Config, native: bool) -> Result<Self> {
        Self::desktop(cfg, native, true, None)
    }
    fn read(
        cfg: &Config,
        native: bool,
        listing: Listing,
        scope: Scope<'_>,
        cancelled: Option<Box<dyn Fn() -> bool + Send>>,
    ) -> Result<Self> {
        // Stream grouped desktop rows once. Build all selector choices but
        // only materialize the first 5,000 matching events and thumbnails.
        let (selected, limit, page, desktop_filter, comparison) = match scope {
            Scope::Desktop(camera, filter) => {
                (camera, None, &EventPage::Latest, Some(filter), false)
            }
            Scope::Web {
                camera,
                limit,
                page,
                comparison,
            } => (Some(camera), Some(limit), page, None, comparison),
        };
        let camera = selected
            .map(|i| cfg.camera.get(i).context("Missing camera"))
            .transpose()?;
        let deadline = limit.map(|_| page::deadline());
        let mut archive = if native {
            Self::motion_reader(cfg)?
        } else {
            Self::imported_reader(cfg)?
        };
        if let Some(deadline) = deadline {
            page::limit_query_work(&mut archive.db, deadline)?;
            page::limit_query_work(&mut archive.search, deadline)?;
        } else {
            archive.db.progress_handler(4096, cancelled)?;
        }
        archive.motion_listing = matches!(listing, Listing::Motion);
        if matches!(scope, Scope::Web { .. }) {
            if native {
                archive.stream = camera.map(StreamScope::new);
            } else {
                archive.imported_camera = camera.map(|cam| cam.id.clone());
            }
        }
        let thumbs = cfg
            .thumbnails
            .as_ref()
            .filter(|_| desktop_filter.is_some() && matches!(listing, Listing::Imported));
        // Imported text can be much larger than the page itself. Stream
        // the sort with file-backed spill instead of retaining a top-N
        // index of arbitrary strings. Count only rows we actually decode.
        let imported = matches!(listing, Listing::Imported);
        let imported_page = imported && limit.is_some();
        if imported_page {
            archive.exact_index = true;
            archive.db.pragma_update(None, "temp_store", "FILE")?;
        }
        let cap = if limit.is_some() && !imported {
            "LIMIT ?1"
        } else {
            ""
        };
        let filter = match (camera, limit) {
            (None, _) => String::new(),
            (Some(_), Some(_)) if !imported_page => "WHERE camera COLLATE BINARY=?2".to_owned(),
            _ => format!("WHERE {CAMERA_MATCH}"),
        };
        let scope = camera
            .map(|_| format!("AND {CAMERA_MATCH}"))
            .unwrap_or_default();
        // Old browser tabs sent an ordinal across the whole start/ID
        // group. New session keys count only indistinguishable copies.
        // Compute the old ordinal only for those inline requests.
        let (legacy_key, legacy_sort) = if imported_page
            && page.boundary().is_some_and(|key| key.details.is_none())
        {
            (",ROW_NUMBER() OVER (PARTITION BY start_time,id COLLATE BINARY ORDER BY end_time,label COLLATE BINARY) AS legacy_position","legacy_position")
        } else {
            ("", "end_time")
        };
        let (window, priority, direction) = page.sql(imported);
        let edge = if native { page.edge() } else { None };
        // Rank eligible event windows by their latest covering recording
        // before applying the event budget. Detections ending at the cut
        // do not cover a clip starting there, except for point detections.
        let (cover, rank, eligible, order) = if comparison {
            (
                format!("WITH covering AS MATERIALIZED (
                    SELECT DISTINCT r.start_time,r.end_time FROM recordings r
                    WHERE r.camera COLLATE BINARY=:camera AND typeof(r.camera)='text'
                      AND r.start_time<=:at AND r.end_time>:at AND {} AND {}
                )", page::IMPORTED_BOUNDS, page::VALID_PATH),
                ",(SELECT MAX(c.start_time) FROM covering c
                    WHERE c.start_time<=e.end_time AND (e.start_time=e.end_time OR c.start_time<e.end_time)
                      AND c.end_time>e.start_time) AS latest",
                "AND latest IS NOT NULL",
                "latest DESC,",
            )
        } else {
            (String::new(), "", "", "")
        };
        let sql = match listing {
            Listing::Motion => {
                let source = if archive.stream.is_some() {
                    if !archive.has_table("motion_clips")? || !archive.has_table("motion_origins")? {
                        return Ok(archive);
                    }
                    format!("({})", scoped_motion_sql(archive.has_table("motion_disputes")?))
                } else if archive.has_table("motion_clips")? {
                    let filter = desktop_filter.context("Desktop archive required")?;
                    if archive.read_motion(&cfg.camera, camera, filter)? {
                        return Ok(archive);
                    }
                    // For irregular journals retain the original SQL semantics
                    // independently of the version of the stored view.
                    format!("({})", grouped_motion_sql(&scope))
                } else {
                    "motion_events".to_owned()
                };
                let check = if edge.is_some() {
                    format!(",EXISTS (SELECT 1 FROM motion_clips m WHERE state=1
                         AND m.path COLLATE BINARY=?6 AND m.start_time=?4 AND m.end_time=?5
                         {})", scoped_motion(archive.has_table("motion_disputes")?))
                } else {
                    String::new()
                };
                format!("SELECT camera,'motion',start_time,end_time,NULL,end_time-start_time{check}
                     FROM {source} {filter} {window} ORDER BY {priority} start_time {direction} {cap}")
            }
            Listing::Footage => {
                // SQLite casts truncate toward zero. Floor the bucket for
                // negative timestamps so it cannot span the Unix epoch.
                format!("SELECT camera,'footage',MIN(start_time),MAX(end_time),NULL,MAX(end_time)-MIN(start_time)
                 FROM recordings r WHERE {} {scope}
                 GROUP BY camera COLLATE BINARY, CAST(start_time/300 AS INTEGER)-(start_time<300*CAST(start_time/300 AS INTEGER))
                 ORDER BY MIN(start_time) DESC {cap}", page::VALID_BOUNDS)
            }
            // Even a view or WITHOUT ROWID source has a stable content
            // key. Only indistinguishable duplicates need a position.
            // Exclude events the browser cannot render before ordering.
            // Within Date's range every integer also survives an f64 cursor.
            Listing::Imported if imported_page => format!(
                "{cover} SELECT camera,label,start_time,end_time,id,end_time-start_time,NULLIF(position,1) {rank}
                 FROM (SELECT camera,label,start_time,COALESCE(end_time,start_time+10) AS end_time,id,
                    ROW_NUMBER() OVER (PARTITION BY start_time,id COLLATE BINARY,
                        COALESCE(end_time,start_time+10),label COLLATE BINARY) AS position {legacy_key}
                    FROM event {filter}
                    AND typeof(start_time) IN ('integer','real')
                    AND typeof(end_time) IN ('integer','real','null')
                    AND (end_time IS NULL OR end_time>=start_time)
                    AND start_time>=-8640000000000 AND COALESCE(end_time,start_time+10)<=8640000000000
                    AND typeof(id) IN ('text','null') AND typeof(label)='text')
                 e WHERE 1 {window} {eligible} ORDER BY {order} {priority} start_time {direction},
                    id COLLATE BINARY {direction},{legacy_sort} {direction},
                    label COLLATE BINARY {direction},position {direction}"),
            Listing::Imported => format!("SELECT camera,label,start_time,COALESCE(end_time,start_time+10),id,COALESCE(end_time-start_time,10),NULL
             FROM event {filter} ORDER BY start_time DESC, id DESC")
        };
        let mut scan = desktop_filter
            .map(|filter| desktop::Scan::new(filter, glib::TimeZone::local()))
            .transpose()?;
        {
            let mut stmt = archive.db.prepare(&sql)?;
            let mut args: Vec<&dyn rusqlite::ToSql> = vec![];
            if let Some(limit) = limit.as_ref().filter(|_| !imported) {
                args.push(limit);
            }
            if let Some(cam) = camera {
                args.push(&cam.id);
            }
            if let Some(stream) = &archive.stream {
                args.push(&stream.source);
            }
            let at = page.moment();
            if let Some(when) = &at {
                args.push(&when.0);
                if imported {
                    if let Some((start, end)) = &when.1 {
                        args.push(start);
                        args.push(end);
                    }
                }
            }
            if let Some(key) = page.boundary() {
                if let Some((start, end, path)) = edge {
                    args.push(start);
                    args.push(end);
                    args.push(path);
                } else {
                    args.push(&key.start);
                }
                if imported {
                    args.push(&key.id);
                    if let Some((end, label)) = &key.details {
                        args.push(end);
                        args.push(label);
                    }
                    args.push(&key.row);
                }
            }
            let mut rows = stmt.query(args.as_slice())?;
            // Charge bytes before copying a single ID or label. On
            // exhaustion fail the request, never return a false boundary.
            let mut metadata_left = page::MAX_IMPORTED_TEXT;
            let mut inspected = 0;
            while limit.is_none_or(|cap| archive.events.len() < cap) {
                let Some(r) = rows.next()? else { break };
                if imported_page {
                    // SQLite text may still contain invalid UTF-8. Allow
                    // the usual lookahead row but bound rejected rows too.
                    ensure!(
                        inspected <= page::MAX_CANDIDATES,
                        "Imported event scan budget exhausted"
                    );
                    inspected += 1;
                }
                // A damaged imported row, even beyond the display cap,
                // must not erase the rest of the catalog.
                let (Ok(key), Ok(label), Ok(start), Ok(end), Ok(id), Ok(duration)) = (
                    r.get_ref(0)?.as_str(),
                    r.get_ref(1)?.as_str(),
                    r.get::<_, f64>(2),
                    r.get::<_, f64>(3),
                    r.get_ref(4)?.as_str_or_null(),
                    r.get::<_, f64>(5),
                ) else {
                    continue;
                };
                if !start.is_finite() || !end.is_finite() || end < start || !duration.is_finite() {
                    continue;
                }
                if let Some(camera) = cfg.camera.iter().position(|c| c.id == key) {
                    if scan
                        .as_mut()
                        .is_some_and(|scan| !scan.accepts(label, start, end))
                    {
                        continue;
                    }
                    if imported_page {
                        metadata_left = metadata_left
                            .checked_sub(label.len() + id.map_or(0, str::len))
                            .context("Imported event metadata exceeds page budget")?;
                    }
                    // This is a logical filename only. The preview worker performs
                    // the sole lookup beneath the directory pinned before this scan.
                    let thumbnail = thumbs.zip(id).and_then(|(base, id)| {
                        (!id.is_empty() && id.len() <= 250 && !id.contains(['/', '\0']))
                            .then(|| base.join(key).join(format!("{id}.webp")))
                    });
                    if edge.is_some() && archive.events.is_empty() {
                        archive.native_edge_present = r.get(6)?;
                    }
                    archive.events.push(Event {
                        id: id.map(str::to_owned),
                        row: if imported { r.get(6)? } else { None },
                        camera,
                        label: label.to_owned(),
                        exact_start: start,
                        exact_end: end,
                        start: start.floor() as i64,
                        end: if matches!(listing, Listing::Motion) {
                            end.ceil() as i64
                        } else {
                            end as i64
                        },
                        duration,
                        thumbnail,
                    });
                }
            }
        }
        if let Some(scan) = scan {
            archive.overview = scan.finish();
        }
        Ok(archive)
    }
    // Both spellings identify the directory pinned at open. If one is
    // beneath the other, strip the more specific prefix so a configured
    // alias inside the root cannot redirect a lookup after replacement.
    fn imported_suffix<'p>(&self, path: &'p Path) -> Result<&'p Path> {
        let (first, other) = if self.configured_root.starts_with(&self.root) {
            (&self.configured_root, &self.root)
        } else {
            (&self.root, &self.configured_root)
        };
        Ok(path
            .strip_prefix(first)
            .or_else(|_| path.strip_prefix(other))?)
    }

    // BENEATH rejects even an absolute alias into this directory. Inspect
    // each link via a pinned descriptor, then restart from the same root.
    // Never resolve a link by opening an absolute pathname on the host.
    fn imported_alias(&self, relative: &Path, how: OpenHow) -> Result<File> {
        let inspect = how.flags(OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC);
        let mut path = relative.to_owned();
        'links: for _ in 0..40 {
            let mut prefix = PathBuf::new();
            let mut parts = path.components();
            while let Some(part) = parts.next() {
                prefix.push(part.as_os_str());
                let node = File::from(openat2(&self.directory, &prefix, inspect)?);
                if !node.metadata()?.is_symlink() {
                    continue;
                }
                let link = nix::fcntl::readlinkat(&node, "")?;
                let target = Path::new(&link);
                if target.is_absolute() {
                    prefix = self.imported_suffix(target)?.to_owned();
                } else {
                    prefix.pop();
                    prefix.push(target);
                }
                if !parts.as_path().as_os_str().is_empty() {
                    prefix.push(parts.as_path());
                }
                match openat2(&self.directory, &prefix, how) {
                    Ok(fd) => return Ok(File::from(fd)),
                    Err(nix::errno::Errno::EXDEV) => {
                        path = prefix;
                        continue 'links;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            break;
        }
        anyhow::bail!("Invalid imported recording alias")
    }

    /// Use the same pinned directory for listing, playback and later seeks.
    fn open_media(&self, path: &Path, flags: OFlag) -> Result<File> {
        let mut resolve = ResolveFlag::RESOLVE_BENEATH | ResolveFlag::RESOLVE_NO_MAGICLINKS;
        let relative = if self.identity.native {
            resolve |= ResolveFlag::RESOLVE_NO_XDEV | ResolveFlag::RESOLVE_NO_SYMLINKS;
            path.strip_prefix(&self.root)?
        } else {
            self.imported_suffix(path)?
        };
        let how = OpenHow::new()
            .flags(flags | OFlag::O_CLOEXEC)
            .resolve(resolve);
        let file = match openat2(&self.directory, relative, how) {
            Ok(fd) => File::from(fd),
            Err(nix::errno::Errno::EXDEV) if !self.identity.native => {
                self.imported_alias(relative, how)?
            }
            Err(err) => return Err(err.into()),
        };
        if !self.identity.native {
            // Relative links may point to another MP4 below the pinned directory.
            // Check the resolved descriptor, never the configured directory name.
            let target = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
            ensure!(
                target.extension().is_some_and(|e| e == "mp4"),
                "Invalid imported clip"
            );
        }
        Ok(file)
    }

    // A store can contain both continuous and journaled recordings. A missing
    // row may be continuous. A mismatched or pending row must never be played.
    fn published(
        &self,
        key: &MotionKey,
        clip: &Clip,
        file: &Metadata,
        stamp: &PlaybackStamp,
    ) -> Result<bool> {
        // A restored catalog can replace a table with a view after lookup.
        if !self.has_table("motion_clips")?
            || (key.source.is_some() && !self.has_table("motion_origins")?)
        {
            return Ok(false);
        }
        Ok(self
            .publication(key, clip, file, false)?
            .and_then(|row| row.stamp)
            .as_ref()
            == Some(stamp))
    }

    fn publication(
        &self,
        key: &MotionKey,
        clip: &Clip,
        file: &Metadata,
        with_marks: bool,
    ) -> Result<Option<Publication>> {
        // Check origin and publication together, including on every reopen.
        // The desktop query must also work before motion_origins exists.
        // Keep the catalog lookup broad. A colliding journal entry must give
        // an invalid stamp, never fall back to unjournaled playback.
        // A restored journal can lack a unique key or store the same path
        // bytes as both TEXT and BLOB. Two rows suffice to detect ambiguity.
        let origin = if key.source.is_some() {
            format!(
                "{} AND NOT ({})",
                origin_match("?7", "?8"),
                catalog_alias("motion_origins", &self.root, &key.path)
            )
        } else {
            "?7 IS NULL".into()
        };
        let offsets = if with_marks && marks::available(&self.db) {
            marks::selection()
        } else {
            "NULL".into()
        };
        // An alias supplies only an invalid row. Check it in the same
        // snapshot even when the exact lookup returns no rows.
        let alias = catalog_alias("motion_clips", &self.root, &key.path);
        let mut stmt = self.db.prepare_cached(&format!(
            "SELECT state=1 AND path COLLATE BINARY=?1 AND typeof(path)='text'
                AND camera COLLATE BINARY=?2 AND typeof(camera)='text'
                AND start_time=?3 AND end_time=?4
                AND bytes=?5 AND inode=?6
                AND EXISTS(SELECT 1 FROM recordings r WHERE r.path COLLATE BINARY=m.path AND typeof(r.path)='text'
                           AND r.camera COLLATE BINARY=m.camera AND typeof(r.camera)='text'
                           AND r.start_time=m.start_time AND r.end_time=m.end_time)
                AND {origin}, {offsets}, modified
             FROM motion_clips m WHERE path IN (?1,?8,CAST(?1 AS BLOB))
             UNION ALL SELECT 0,NULL,NULL WHERE {alias} LIMIT 2",
        ))?;
        let mut rows = stmt.query((
            &key.path,
            &key.camera,
            clip.start,
            clip.end,
            file.len(),
            file.ino(),
            &key.source,
            key.path.as_bytes(),
        ))?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let stamp = if row.get::<_, Option<bool>>(0)? == Some(true) {
            row.get_ref(2)?
                .as_str()
                .ok()
                .and_then(|text| PlaybackStamp::parse(file, text))
        } else {
            None
        };
        let marks = marks::read(row.get_ref(1)?, clip.end - clip.start);
        if rows.next()?.is_some() {
            return Ok(Some(Publication {
                stamp: None,
                marks: Box::default(),
            }));
        }
        Ok(Some(Publication { stamp, marks }))
    }

    // An enrolled clip can be back at its public name while its retirement
    // is still pending. Only the original sealed file can play there. Missing
    // journal rows are reserved for older recordings and imported archives.
    fn continuous_stamp(
        &self,
        path: &str,
        camera: &str,
        clip: &Clip,
        file: &Metadata,
    ) -> Result<Option<PlaybackStamp>> {
        if !self.identity.native || !self.has_table("kestrel_continuous_clips")? {
            return Ok(Some(PlaybackStamp::Legacy));
        }
        // Probe using the journal collation so a mismatched alias fails
        // validation instead of looking like an unenrolled legacy clip.
        // A restored BLOB key can hold either the filesystem bytes or
        // SQLite's own text encoding, which may be UTF-16.
        let mut stmt = self.db.prepare_cached(
            "SELECT CASE WHEN c.path COLLATE BINARY=?1 AND typeof(c.path)='text'
                   AND c.camera COLLATE BINARY=?2 AND typeof(c.camera)='text'
                   AND c.start_time=?3 AND c.end_time=?4
                   AND c.bytes=?5 AND c.inode=?6 AND c.directory_inode=?7 AND c.state IN (1,2,3)
                   AND EXISTS(SELECT 1 FROM main.recordings r
                        WHERE r.path COLLATE BINARY=c.path AND typeof(r.path)='text'
                        AND r.camera COLLATE BINARY=c.camera AND typeof(r.camera)='text'
                        AND r.start_time=c.start_time AND r.end_time=c.end_time AND r.bytes=c.bytes)
                 THEN c.modified END
             FROM main.kestrel_continuous_clips c WHERE c.path IN (?1,?8,CAST(?1 AS BLOB))",
        )?;
        let enrolled = stmt
            .query_one(
                (
                    path,
                    camera,
                    clip.start,
                    clip.end,
                    file.len(),
                    file.ino(),
                    self.identity.directory.1,
                    path.as_bytes(),
                ),
                |row| {
                    Ok(row
                        .get_ref(0)?
                        .as_str()
                        .ok()
                        .and_then(|text| PlaybackStamp::parse(file, text))
                        .filter(|stamp| matches!(stamp, PlaybackStamp::Sealed(_))))
                },
            )
            .optional()?;
        Ok(enrolled.unwrap_or(Some(PlaybackStamp::Legacy)))
    }

    /// A recorded scene may only guide changes to the camera which made it.
    /// Older, imported or unbound clips still work as read-only practice.
    pub fn open_for_replay(&self, clip: &Clip, cam: &Camera) -> Result<(File, bool)> {
        ensure!(self.stream.is_none(), "Desktop archive required");
        let file = self.open_clip(clip)?;
        if let Some(origin) = &clip.journal {
            if origin.camera == cam.id && self.has_table("motion_origins")? {
                let key = MotionKey {
                    source: Some(stream_identity(cam)),
                    ..origin.clone()
                };
                let matches = self.published(&key, clip, &file.metadata()?, &clip.stamp)?;
                return Ok((file, matches));
            }
        }
        Ok((file, false))
    }

    // A day chart can check readability while scanning rows. Keep the
    // descriptor private until open_clip verifies content and publication.
    fn open_candidate(&self, clip: &Clip) -> Result<(File, Metadata)> {
        if let Some(stream) = &self.stream {
            ensure!(
                clip.journal
                    .as_ref()
                    .is_some_and(|key| key.camera == stream.camera
                        && key.source.as_ref() == Some(&stream.source)),
                "Clip does not belong to this stream"
            );
        }
        if let Some(camera) = &self.imported_camera {
            ensure!(
                clip.indexed
                    .as_ref()
                    .is_some_and(|(native, id, _)| !native && id == camera),
                "Clip does not belong to this camera"
            );
        }
        let file = self.open_media(&clip.path, OFlag::O_RDONLY | OFlag::O_NONBLOCK)?;
        let now = file.metadata()?;
        let original = &clip.identity;
        ensure!(
            now.is_file()
                && now.dev() == original.dev()
                && now.ino() == original.ino()
                && now.len() == original.len()
                && now.modified()? == original.modified()?
                // Native desktop reads may span a rename. Browser handles
                // bind the listed ctime even for metadata-only journals.
                && ((self.identity.native && self.stream.is_none()) || seal::unchanged(original, &now)),
            LookupFailure::ClipGone
        );
        Ok((file, now))
    }

    /// A later mount or file replacement cannot redirect a cached result.
    pub fn open_clip(&self, clip: &Clip) -> Result<File> {
        self.open_clip_active(clip, || true)
    }

    /// Thumbnail and frame lookups can stop between checksum blocks even
    /// while working outside a desktop query.
    pub fn open_clip_active(&self, clip: &Clip, active: impl Fn() -> bool) -> Result<File> {
        self.open_clip_cached(clip, &self.playback_cache, active)
    }

    /// Share only verified checksums between successive short-lived readers.
    /// Each open still pins the archive and verifies the current publication.
    pub fn open_clip_cached(
        &self,
        clip: &Clip,
        cache: &PlaybackCache,
        active: impl Fn() -> bool,
    ) -> Result<File> {
        self.open_clip_versioned(clip, cache, active)
            .map(PlaybackFile::into_file)
    }

    /// Carry the exact verified version through staging for conversion.
    pub fn open_clip_versioned(
        &self,
        clip: &Clip,
        cache: &PlaybackCache,
        active: impl Fn() -> bool,
    ) -> Result<PlaybackFile> {
        let running = || active() && !self.canceled.as_ref().is_some_and(|cancel| cancel());
        ensure!(running(), "Playback canceled");
        let (file, now) = self.open_candidate(clip)?;
        if matches!(clip.stamp, PlaybackStamp::Sealed(_)) {
            ensure!(self.identity.native, "Native archive required");
            // Only hash the requested file, never every match in an event
            // or a day. Check publication again after potentially slow I/O.
            cache.verify(&file, &now, &clip.stamp, running)?;
        }
        self.check_publication(clip, &now, export::Check::Open)?;
        ensure!(
            seal::unchanged(&now, &file.metadata()?),
            "Recording changed while opening"
        );
        ensure!(running(), "Playback canceled");
        Ok(PlaybackFile {
            file,
            identity: now,
        })
    }

    // A disputed path is not a legacy continuous recording, even after
    // its motion journal row has been moved out of circulation.
    fn disputed(&self, path: &str) -> Result<bool> {
        Ok(self.identity.native
            && self.has_table("motion_disputes")?
            && motion_disputed(&self.db, path, false)?)
    }

    // A hard link can have a completely unrelated name in the journal.
    // Imported archives have no native ownership or dispute contract.
    fn eligible_media(&self, info: &Metadata) -> bool {
        info.is_file() && (!self.identity.native || info.nlink() == 1)
    }

    fn check_publication(
        &self,
        clip: &Clip,
        now: &Metadata,
        check: export::Check<'_>,
    ) -> Result<()> {
        ensure!(self.eligible_media(now), LookupFailure::ClipGone);
        if let Some(key) = &clip.journal {
            ensure!(
                self.identity.native
                    && self.published(key, clip, now, &clip.stamp)?
                    && !self.disputed(&key.path)?,
                LookupFailure::ClipGone
            );
        } else {
            let (native, camera, path) = clip
                .indexed
                .as_ref()
                .context("Missing recording identity")?;
            ensure!(
                self.identity.native == *native
                    && !self.disputed(path)?
                    && self.continuous_stamp(path, camera, clip, now)?.as_ref()
                        == Some(&clip.stamp)
                    && !(*native
                        && self.has_table("motion_clips")?
                        && self.db.query_row(
                            &format!(
                                "SELECT EXISTS(SELECT 1 FROM motion_clips
                                 WHERE path IN (?1,?2,CAST(?1 AS BLOB))) OR {}",
                                catalog_alias("motion_clips", &self.root, path)
                            ),
                            (path, path.as_bytes()),
                            |r| r.get::<_, bool>(0)
                        )?)
                    && self.recording_member(camera, path, clip, check)?,
                LookupFailure::ClipGone
            );
        }
        Ok(())
    }

    fn recording_member(
        &self,
        camera: &str,
        path: &str,
        clip: &Clip,
        check: export::Check<'_>,
    ) -> Result<bool> {
        // Native keys and browser grants require byte-exact text. A local
        // import may honor catalog aliases, including in its export cache.
        if self.exact_index || clip.exact_index {
            return Ok(self
                .db
                .prepare_cached(
                    "SELECT 1 FROM recordings
                 WHERE camera COLLATE BINARY=?1 AND typeof(camera)='text'
                 AND path COLLATE BINARY=?2 AND typeof(path)='text'
                 AND start_time=?3 AND end_time=?4",
                )?
                .exists((camera, path, clip.start, clip.end))?);
        }
        let exact = clip.exact_camera || self.exact_cameras.contains(camera);
        if let Some(rowid) = clip.imported_rowid {
            if self.import_has_rowid()?
                && self
                    .db
                    .prepare_cached(
                        "SELECT 1 FROM recordings WHERE _rowid_=?5 AND camera=?1 AND path=?2
                 AND start_time=?3 AND end_time=?4
                 AND typeof(camera)='text' AND (NOT ?6 OR camera COLLATE BINARY=?1)",
                    )?
                    .exists((camera, path, clip.start, clip.end, rowid, exact))?
            {
                return Ok(true);
            }
        }
        // VACUUM can renumber any or all rows, even after preparation.
        // Share one fallback scan across all missed hints.
        if let Some(batch) = &self.imported_selection {
            if let export::Check::WholeSelection(deferred) = check {
                // The caller checks this entire selection in a fresh
                // statement after the per-file identity checks.
                deferred.set(true);
                return Ok(batch.includes(camera, path, clip, exact));
            }
            // A view (e.g. WHERE expires > unixepoch()) or a virtual table
            // can lose a recording without changing main.data_version.
            if self
                .db
                .prepare_cached(
                    "SELECT 1 FROM pragma_table_list('recordings')
                     WHERE schema='main' AND type='table'",
                )?
                .exists([])?
            {
                if let Some(present) = batch.contains(&self.db, camera, path, clip, exact)? {
                    return Ok(present);
                }
            }
        }
        Ok(self
            .db
            .prepare_cached(
                "SELECT 1 FROM recordings WHERE camera=?1 AND path=?2
             AND start_time=?3 AND end_time=?4
             AND typeof(camera)='text' AND (NOT ?5 OR camera COLLATE BINARY=?1)",
            )?
            .exists((camera, path, clip.start, clip.end, exact))?)
    }

    /// Final export barrier after a successful verified open. Never grants
    /// access to media. Reject any content change since the original lookup.
    pub fn recheck_publication(&self, clip: &Clip) -> Result<()> {
        self.recheck_clip(clip, export::Check::Individual)
    }

    fn recheck_clip(&self, clip: &Clip, check: export::Check<'_>) -> Result<()> {
        let (file, now) = self.open_candidate(clip)?;
        self.check_publication(clip, &now, check)?;
        ensure!(
            seal::unchanged(&clip.identity, &file.metadata()?),
            "Recording changed during export"
        );
        Ok(())
    }
    pub fn clips(&self, cam: &Camera, from: i64, to: i64) -> Result<Vec<Clip>> {
        self.query_clips(cam, from as f64, to as f64, false, self.motion_listing)
    }
    /// Native events begin at MIN(start_time) of their own clips. Restrict
    /// the indexed range to that point unless the time window cuts a clip.
    /// Imported events may always start during a recording.
    pub fn event_tail(&self, cam: &Camera, event: &Event, seconds: i64) -> Result<Vec<Clip>> {
        let from = event.exact_start.max(event.exact_end - seconds as f64);
        let grouped = self.motion_listing && from == event.exact_start;
        let end = if event.exact_start == event.exact_end {
            event.exact_end.next_up()
        } else {
            event.exact_end
        };
        self.query_clips(cam, from, end, grouped, self.motion_listing)
    }
    /// An unfiltered initial selection may skip lost footage. Manual seeks,
    /// filtered opens and refreshes must stay in their requested window.
    pub fn initial_motion_window(&self, cam: &Camera, event: &Event) -> Result<Vec<Clip>> {
        let mut clips = self.motion_window(cam, event, event.exact_start)?;
        let active = || !self.canceled.as_ref().is_some_and(|cancel| cancel());
        for (index, clip) in clips.iter().enumerate() {
            ensure!(active(), "Archive scan canceled");
            if self.open_clip(clip).is_ok() {
                clips.drain(..index);
                return Ok(clips);
            }
        }
        self.later_motion(cam, event, event.exact_start + Self::WINDOW_SECONDS)
    }

    fn later_motion(&self, cam: &Camera, event: &Event, from: f64) -> Result<Vec<Clip>> {
        let active = || !self.canceled.as_ref().is_some_and(|cancel| cancel());
        ensure!(active(), "Archive scan canceled");
        let mut clips = Vec::new();
        if from >= event.exact_end {
            return Ok(clips);
        }

        // Use one bounded forward search, even when the event spans days.
        // Start the next window at the first verified candidate. Subsequent
        // clips still need their own verification when playback reaches them.
        let Some(journal) = self.clip_journal(cam)? else {
            return Ok(clips);
        };
        let mut query = self.search.prepare_cached(&format!(
            "SELECT r.path,r.start_time,r.end_time FROM recordings r
             WHERE r.camera COLLATE BINARY=?1 AND typeof(r.camera)='text' AND r.start_time>=?2 AND r.start_time<?3
               AND r.end_time<=?3 AND {} {}
             ORDER BY r.start_time,r.end_time DESC,r.path LIMIT {}",
            page::VALID_BOUNDS,
            self.clip_filter(journal)?,
            Self::WINDOW_ROWS
        ))?;
        let mut rows = query.query((&cam.id, from, event.exact_end))?;
        let mut until = event.exact_end;
        while let Some(row) = rows.next()? {
            ensure!(active(), "Archive scan canceled");
            if row.get::<_, f64>(1)? >= until {
                break;
            }
            let Some(clip) = self.checked_clip(cam, journal, true, row)? else {
                continue;
            };
            if clips.is_empty() {
                if self.open_clip(&clip).is_err() {
                    continue;
                }
                until = clip.start + Self::WINDOW_SECONDS;
            }
            clips.push(clip);
        }
        ensure!(active(), "Archive scan canceled");
        Ok(clips)
    }

    /// Keep the original motion event bounds available for navigation.
    /// Only open files around the requested time. Bound file probes even
    /// on an irregular journal full of overlapping or unreadable rows.
    pub fn motion_window(&self, cam: &Camera, event: &Event, at: f64) -> Result<Vec<Clip>> {
        self.read_motion_window(cam, event, at, false)
    }

    /// Continuous playback and forward frame steps may skip a missing
    /// region. Explicit seeks and refreshes never use this fallback.
    pub fn advancing_motion_window(
        &self,
        cam: &Camera,
        event: &Event,
        at: f64,
    ) -> Result<Vec<Clip>> {
        self.read_motion_window(cam, event, at, true)
    }

    fn read_motion_window(
        &self,
        cam: &Camera,
        event: &Event,
        at: f64,
        advance: bool,
    ) -> Result<Vec<Clip>> {
        ensure!(
            self.identity.native && self.stream.is_none() && self.motion_listing,
            "Desktop motion archive required"
        );
        let span = Self::WINDOW_SECONDS;
        let (start, end) = (event.exact_start, event.exact_end);
        ensure!(
            at.is_finite() && start.is_finite() && end.is_finite() && start < end,
            "Invalid event time"
        );
        let lo = (at - span / 2.).clamp(start, (end - span).max(start));
        let hi = (lo + span).min(end);
        let active = || !self.canceled.as_ref().is_some_and(|cancel| cancel());
        let mut clips = Vec::new();
        let scan = ClipScan {
            range: lo..hi,
            grouped: lo == start,
            motion: true,
            max_rows: Some(Self::WINDOW_ROWS),
        };
        let truncated = self.visit_clips(cam, scan, active, |clip| {
            if clip.start >= start && clip.end <= end {
                clips.push(clip);
            }
        })?;
        ensure!(active(), "Archive scan canceled");
        // A seek normally snaps to the last clip across a gap. With a
        // truncated scan, unseen rows may cover the requested instant.
        // Never present the end of the inspected prefix as that position.
        ensure!(
            !truncated || at <= start || clips.iter().any(|clip| clip.end > at),
            "Too many overlapping recordings to locate this time"
        );
        if advance && !truncated && at < end && hi < end {
            for clip in clips.iter().filter(|clip| clip.end > at) {
                ensure!(active(), "Archive scan canceled");
                if self.open_clip(clip).is_ok() {
                    return Ok(clips);
                }
            }
            return self.later_motion(cam, event, hi);
        }
        Ok(clips)
    }

    pub const WINDOW_SECONDS: f64 = 600.;
    const WINDOW_ROWS: usize = 512;

    pub fn event_near(&self, cam: &Camera, event: &Event, at: Moment) -> Result<Vec<Clip>> {
        let mut clips = Vec::new();
        self.visit_event_clips(cam, event, Some(at), || true, |clip| clips.push(clip))?;
        Ok(clips)
    }

    /// Visit verified clips in playback order without materializing a whole
    /// event. A timed search centers the hour. Recent listings use its tail.
    pub fn visit_event_clips(
        &self,
        cam: &Camera,
        event: &Event,
        at: Option<Moment>,
        active: impl Fn() -> bool,
        visit: impl FnMut(Clip),
    ) -> Result<()> {
        let Some(mut window) = event.window(at) else {
            return Ok(());
        };
        if window.start == window.end {
            // Widen an instantaneous detection by one representable value
            // to include a segment beginning precisely at that timestamp.
            window.end = window.end.next_up();
        }
        let grouped = self.motion_listing && window.start == event.exact_start;
        let scan = ClipScan {
            range: window,
            grouped,
            motion: self.motion_listing,
            max_rows: None,
        };
        self.visit_clips(cam, scan, active, visit)?;
        Ok(())
    }

    pub fn group(&self, cam: &Camera, event: &Event) -> Result<Vec<Clip>> {
        let from = event.start.div_euclid(300) as f64 * 300.;
        self.query_clips(cam, from, from + 300., true, false)
    }
    fn has_table(&self, name: &str) -> Result<bool> {
        // SQLite resolves identifiers without regard to ASCII case. Only an
        // absent journal permits legacy fallback. A trigger may share its name.
        let table: Option<bool> = self
            .db
            .query_row(
                "SELECT type='table' FROM sqlite_schema
             WHERE name COLLATE NOCASE=?1 AND type IN ('table','view')",
                [name],
                |row| row.get(0),
            )
            .optional()?;
        ensure!(table != Some(false), "Invalid recording journal");
        Ok(table.is_some())
    }
    fn query_clips(
        &self,
        cam: &Camera,
        from: f64,
        to: f64,
        grouped: bool,
        motion: bool,
    ) -> Result<Vec<Clip>> {
        let mut clips = Vec::new();
        let scan = ClipScan {
            range: from..to,
            grouped,
            motion,
            max_rows: None,
        };
        self.visit_clips(cam, scan, || true, |clip| clips.push(clip))?;
        Ok(clips)
    }

    // Desktop reads and exports install their own SQLite limits or
    // progress handler. A scoped reader keeps its original deadline.
    fn require_desktop_reader(&self) -> Result<()> {
        ensure!(
            self.stream.is_none() && self.imported_camera.is_none(),
            "Desktop archive required"
        );
        Ok(())
    }

    /// Desktop incident export needs every overlapping clip, including
    /// continuous recordings and partial minutes at either boundary.
    pub fn visit_recordings(
        &self,
        camera: &Camera,
        range: std::ops::Range<f64>,
        active: impl Fn() -> bool,
        visit: impl FnMut(Clip),
    ) -> Result<()> {
        self.visit_recordings_bounded(camera, range, active, |_| true, visit)
    }

    /// Charge the request-wide metadata budget before copying path text.
    /// A legacy prefix may hide an arbitrarily long run of separators.
    pub fn visit_recordings_bounded(
        &self,
        camera: &Camera,
        range: std::ops::Range<f64>,
        active: impl Fn() -> bool,
        mut charge: impl FnMut(usize) -> bool,
        mut visit: impl FnMut(Clip),
    ) -> Result<()> {
        self.require_desktop_reader()?;
        ensure!(
            range.start.is_finite() && range.end.is_finite() && range.start < range.end,
            "Invalid incident window"
        );
        // SQLite would sort every matching path before the first budget
        // check. Insert only admitted clips, checking cancellation between
        // insertions and again when delivering the ordered selection.
        let mut admitted = std::collections::BTreeSet::new();
        // Each path is charged twice below. Reject a value that cannot
        // possibly fit before SQLite materializes it for the row callback.
        use rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH;
        let prior = self.db.limit(SQLITE_LIMIT_LENGTH)?;
        self.db.set_limit(
            SQLITE_LIMIT_LENGTH,
            prior.min((INCIDENT_METADATA_BYTES / 2) as i32),
        )?;
        let result = self.scan_clips(
            camera,
            range,
            ClipQuery::Incident,
            false,
            &active,
            |journal, row| {
                let bytes = if let Ok(indexed) = row.get_ref(0)?.as_str() {
                    // The retained clip can own both the original SQL value and
                    // a root-prefixed playback path, plus its camera key.
                    indexed
                        .len()
                        .saturating_mul(2)
                        .saturating_add(self.root.as_os_str().len() + 1)
                        .saturating_add(camera.id.len())
                } else {
                    0 // Malformed rows still count against the row limit.
                };
                ensure!(charge(bytes), IncidentMetadataLimit);
                // Coverage requires read access, but keep checksum verification
                // for the actual copy. Incident files need no timeline marks.
                if let Some(mut clip) = self.checked_media(camera, journal, false, row, false)? {
                    clip.imported_rowid = row.get(3)?;
                    if self.open_candidate(&clip).is_ok() {
                        admitted.insert(export::Admitted(clip, admitted.len()));
                    }
                }
                Ok(None::<()>)
            },
        );
        self.db.set_limit(SQLITE_LIMIT_LENGTH, prior)?;
        if let Err(error) = result {
            if error
                .downcast_ref::<rusqlite::Error>()
                .and_then(|e| e.sqlite_error_code())
                == Some(rusqlite::ErrorCode::TooBig)
            {
                return Err(error.context(IncidentMetadataLimit));
            }
            return Err(error);
        }
        for export::Admitted(clip, _) in admitted {
            ensure!(active(), "Archive scan canceled");
            visit(clip);
        }
        Ok(())
    }

    /// Return true if the row limit left candidates unexamined. One
    /// index-only lookahead distinguishes a full window from a truncated
    /// one. Cancellation and query errors always propagate separately.
    fn visit_clips(
        &self,
        cam: &Camera,
        scan: ClipScan,
        active: impl Fn() -> bool,
        mut visit: impl FnMut(Clip),
    ) -> Result<bool> {
        let ClipScan {
            range,
            grouped,
            motion,
            max_rows,
        } = scan;
        let purpose = ClipQuery::Window { grouped, max_rows };
        let mut inspected = 0;
        let truncated = self.scan_clips(cam, range, purpose, motion, active, |journal, row| {
            if max_rows == Some(inspected) {
                return Ok(Some(()));
            }
            inspected += 1;
            if let Some(clip) = self.checked_clip(cam, journal, motion, row)? {
                visit(clip);
            }
            Ok(None)
        })?;
        Ok(truncated.is_some())
    }

    // Only ordinary imported tables can supply the SQLite key. A view,
    // WITHOUT ROWID table, or declared _rowid_ column needs the usual
    // membership query. table_xinfo includes hidden and generated columns.
    fn import_has_rowid(&self) -> Result<bool> {
        Ok(!self.identity.native
            && self
                .db
                .prepare_cached(
                    "SELECT 1 FROM pragma_table_list('recordings')
             WHERE schema='main' AND type='table' AND wr=0
               AND NOT EXISTS (SELECT 1 FROM pragma_table_xinfo('recordings','main')
                               WHERE name='_rowid_' COLLATE NOCASE)",
                )?
                .exists([])?)
    }

    /// Except for incident admission, visit rows in recording order.
    /// Return early for a lookup that only
    /// needs one surviving clip, without loading the rest of a long window.
    fn scan_clips<T>(
        &self,
        cam: &Camera,
        range: std::ops::Range<f64>,
        scan: ClipQuery,
        motion: bool,
        active: impl Fn() -> bool,
        mut select: impl FnMut(bool, &rusqlite::Row<'_>) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let (from, to) = (range.start, range.end);
        let Some(journal) = self.clip_journal(cam)? else {
            return Ok(None);
        };
        // In the library each segment belongs to exactly one five-minute group.
        // Events need every overlapping segment, including one already in progress.
        let lower = if matches!(scan, ClipQuery::Window { grouped: true, .. }) {
            "r.start_time>=?2"
        } else {
            "r.end_time>?2"
        };
        let hint = match scan {
            ClipQuery::Incident if self.import_has_rowid()? => ",r._rowid_",
            ClipQuery::Incident => ",NULL",
            _ => "",
        };
        let filter = self.clip_filter(journal && motion)?;
        // open_bookmark checks publication on db while this cursor is
        // active. Do not let the sorted scan pin that check to an old
        // snapshot if the recorder retires a candidate during verification.
        let connection = match scan {
            ClipQuery::Bookmark => &self.search,
            _ => &self.db,
        };
        // Export charges all overlapping candidates before validation.
        // Its manifest preserves numeric endpoints beyond the UI calendar.
        let (bounds, paths, order) = match scan {
            ClipQuery::Incident => ("1", "1", ""),
            _ => (
                page::VALID_BOUNDS,
                page::VALID_PATH,
                "ORDER BY r.start_time,r.end_time DESC,r.path",
            ),
        };
        let cap = match scan {
            ClipQuery::Window {
                max_rows: Some(n), ..
            } => format!("LIMIT {}", n + 1),
            _ => String::new(),
        };
        let camera = self.camera_match(cam);
        let mut query = connection.prepare_cached(&format!(
            "SELECT r.path,r.start_time,r.end_time{hint} FROM recordings r
             WHERE {camera} AND {lower} AND r.start_time<?3 AND {bounds} AND {paths} {filter} {order} {cap}"
        ))?;
        let mut rows = match &self.stream {
            Some(stream) => query.query((&cam.id, from, to, &stream.source))?,
            None => query.query((&cam.id, from, to))?,
        };
        while let Some(row) = rows.next()? {
            // Check before opening each file, even during a long series of
            // missing or replaced recordings that never reach the visitor.
            ensure!(active(), "Archive scan canceled");
            if let Some(value) = select(journal, row)? {
                return Ok(Some(value));
            }
        }
        Ok(None)
    }

    fn camera_match(&self, cam: &Camera) -> &'static str {
        // Even BINARY comparison applies numeric affinity. Once SQLite
        // stored an integer the original spelling (e.g. 01) is lost.
        if self.exact_index || self.exact_cameras.contains(&cam.id) {
            "r.camera COLLATE BINARY=?1 AND typeof(r.camera)='text'"
        } else {
            "r.camera=?1 AND typeof(r.camera)='text'"
        }
    }

    fn check_imported_camera(&self, cam: &Camera) -> Result<()> {
        if let Some(camera) = &self.imported_camera {
            ensure!(*camera == cam.id, "Unexpected archive camera");
        }
        Ok(())
    }

    fn clip_journal(&self, cam: &Camera) -> Result<Option<bool>> {
        self.check_imported_camera(cam)?;
        let journal = self.identity.native && self.has_table("motion_clips")?;
        if let Some(stream) = &self.stream {
            ensure!(*stream == StreamScope::new(cam), "Unexpected camera stream");
            if !journal || !self.has_table("motion_origins")? {
                return Ok(None);
            }
        }
        Ok(Some(journal))
    }

    fn clip_filter(&self, published_motion: bool) -> Result<String> {
        Ok(if self.stream.is_some() {
            format!("AND EXISTS (SELECT 1 FROM motion_clips m
                WHERE m.path COLLATE BINARY=r.path AND typeof(m.path)='text' AND typeof(r.path)='text'
                AND m.camera COLLATE BINARY=r.camera AND typeof(m.camera)='text'
                AND m.state=1 AND {}
                AND m.start_time=r.start_time AND m.end_time=r.end_time)", scoped_journal_match(":source", self.has_table("motion_disputes")?))
        } else if published_motion {
            // Unrelated continuous clips must not consume the candidate budget.
            "AND EXISTS (SELECT 1 FROM motion_clips m
                WHERE m.path COLLATE BINARY=r.path AND typeof(m.path)='text' AND typeof(r.path)='text'
                AND m.camera COLLATE BINARY=r.camera AND typeof(m.camera)='text' AND m.state=1
                AND m.start_time=r.start_time AND m.end_time=r.end_time)".into()
        } else {
            String::new()
        })
    }

    fn checked_clip(
        &self,
        cam: &Camera,
        journal: bool,
        motion: bool,
        row: &rusqlite::Row<'_>,
    ) -> Result<Option<Clip>> {
        self.checked_media(cam, journal, motion, row, self.stream.is_none())
    }

    fn checked_media(
        &self,
        cam: &Camera,
        journal: bool,
        motion: bool,
        row: &rusqlite::Row<'_>,
        with_marks: bool,
    ) -> Result<Option<Clip>> {
        let (Ok(indexed), Ok(start), Ok(end)) = (
            row.get::<_, String>(0),
            row.get::<_, f64>(1),
            row.get::<_, f64>(2),
        ) else {
            return Ok(None);
        };
        let path = recording_path(&self.root, Path::new(&indexed));
        if !start.is_finite()
            || !end.is_finite()
            || start >= end
            || self.disputed(&indexed)?
            || (self.identity.native && !path.extension().is_some_and(|e| e == "mp4"))
        {
            return Ok(None);
        }
        let Ok(file) = self.open_media(&path, OFlag::O_PATH) else {
            return Ok(None);
        };
        let identity = file.metadata()?;
        if !self.eligible_media(&identity) || identity.len() == 0 {
            return Ok(None);
        }
        let mut clip = Clip {
            path,
            start,
            end,
            identity,
            journal: None,
            stamp: PlaybackStamp::Legacy,
            trigger_ms: Box::default(),
            indexed: None,
            imported_rowid: None,
            exact_camera: self.exact_cameras.contains(&cam.id),
            exact_index: self.exact_index,
        };
        if journal {
            let key = MotionKey {
                path: indexed.clone(),
                camera: cam.id.clone(),
                source: self.stream.as_ref().map(|scope| scope.source.clone()),
            };
            match self.publication(&key, &clip, &clip.identity, with_marks)? {
                Some(Publication {
                    stamp: Some(stamp),
                    marks,
                }) => {
                    clip.journal = Some(key);
                    clip.stamp = stamp;
                    clip.trigger_ms = marks;
                }
                None if !motion && self.stream.is_none() => {}
                _ => return Ok(None),
            }
        }
        if clip.journal.is_none() {
            let Some(stamp) = self.continuous_stamp(&indexed, &cam.id, &clip, &clip.identity)?
            else {
                return Ok(None);
            };
            clip.stamp = stamp;
            clip.indexed = Some((self.identity.native, cam.id.clone(), indexed));
        }
        Ok(Some(clip))
    }
    pub fn sample_file(&self, cam: &Camera) -> Result<File> {
        self.sample_file_if_indexed(cam)?.context("Sample missing")
    }

    /// None means no eligible recording matched this camera. Verification
    /// failures on indexed candidates remain distinct from an empty result.
    pub fn sample_file_if_indexed(&self, cam: &Camera) -> Result<Option<File>> {
        Ok(self.sample_if_indexed(cam)?.map(PlaybackFile::into_file))
    }

    /// Keep the verified version until an offline preview is sealed.
    pub fn sample_versioned(&self, cam: &Camera) -> Result<PlaybackFile> {
        self.sample_if_indexed(cam)?.context("Sample missing")
    }

    fn sample_if_indexed(&self, cam: &Camera) -> Result<Option<PlaybackFile>> {
        // Missing files can cover an arbitrarily long run at the end of an
        // imported archive. Bound file probes while retaining camera scope,
        // journal checks and descriptor pinning for every candidate.
        let Some(journal) = self.clip_journal(cam)? else {
            return Ok(None);
        };
        let mut query = self.search.prepare_cached(&format!(
            "SELECT r.path,r.start_time,r.end_time FROM recordings r
             WHERE r.camera COLLATE BINARY=?1 AND typeof(r.camera)='text'
               AND r.end_time-r.start_time>8
               AND {} AND {} {}
             ORDER BY r.start_time DESC,r.end_time DESC,r.path COLLATE BINARY LIMIT 64",
            page::VALID_PATH,
            page::VALID_BOUNDS,
            self.clip_filter(journal && self.motion_listing)?,
        ))?;
        let mut rows = match &self.stream {
            Some(stream) => query.query((&cam.id, &stream.source))?,
            None => query.query([&cam.id])?,
        };
        let mut indexed = false;
        while let Some(row) = rows.next()? {
            indexed = true;
            if let Some(mut clip) = self.checked_clip(cam, journal, self.motion_listing, row)? {
                clip.exact_index = true;
                if let Ok(file) = self.open_clip_versioned(&clip, &self.playback_cache, || true) {
                    return Ok(Some(file));
                }
            }
        }
        ensure!(!indexed, "Sample missing");
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io, os::unix::fs::symlink};

    #[test]
    fn catalog_search_only_ancestor_allows_reads_but_rejects_a_restored_swap() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let hidden = root.join("hidden");
        let other = root.join("other");
        for (folder, version) in [(&hidden, 1), (&other, 2)] {
            fs::create_dir(folder)?;
            Connection::open(folder.join("db"))?.pragma_update(None, "user_version", version)?;
        }
        let nested = hidden.join("nested");
        fs::create_dir(&nested)?;
        fs::write(nested.join("db"), [])?;
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o100))?;
        let index = hidden.join("db");
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.archive_db = Some(index.clone());
        cfg.recordings = Some(root.to_owned());
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o100))?;
        let result = (|| -> Result<()> {
            let archive = Archive::imported_reader(&cfg)?;
            for reader in [&archive.db, &archive.search] {
                assert_eq!(
                    reader.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
                    1
                );
            }
            if fs::read_dir(&hidden).is_err() {
                assert!(CatalogPin::open(&nested.join("db")).is_err());
            }
            let pin = CatalogPin::open(&index)?;
            let sibling = Connection::open(root.join("extra.db"))?;
            sibling.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE data(n);")?;
            drop(sibling);
            pin.verify(&index)?;
            let parked = root.join("parked");
            for _ in 0..2 {
                fs::rename(&hidden, &parked)?;
                fs::rename(&other, &hidden)?;
                fs::rename(&parked, &other)?;
            }
            assert_eq!(index.metadata()?.ino(), pin.file.metadata()?.ino());
            assert!(pin.verify(&index).is_err());
            Ok(())
        })();
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o700))?;
        result
    }

    #[test]
    fn catalog_pin_detects_swaps_restored_after_both_sqlite_checks() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("store");
        let other = temp.path().join("other");
        let index = root.join("index.db");
        for (dir, marker) in [(&root, 1), (&other, 2)] {
            fs::create_dir(dir)?;
            Connection::open(dir.join("index.db"))?.pragma_update(None, "user_version", marker)?;
        }
        for (first, second) in [(&index, &other.join("index.db")), (&root, &other)] {
            let parked = temp.path().join("parked");
            let swap = || -> Result<()> {
                fs::rename(first, &parked)?;
                fs::rename(second, first)?;
                fs::rename(&parked, second)?;
                Ok(())
            };
            let pin = CatalogPin::open(&index)?;
            swap()?;
            let open = || {
                Connection::open_with_flags(
                    &index,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
                )
            };
            let readers = [open()?, open()?];
            for db in &readers {
                let mut moved = 1;
                db.file_control(rusqlite::DEFAULT_NAME, FileControl::HasMoved(&mut moved))?;
                assert_eq!(moved, 0);
            }
            swap()?;
            assert_eq!(index.metadata()?.ino(), pin.file.metadata()?.ino());
            for db in &readers {
                assert_eq!(
                    db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
                    2
                );
            }
            assert!(pin.verify(&index).is_err());
        }
        let db = Connection::open(&index)?;
        db.execute_batch("PRAGMA journal_mode=WAL;")?;
        let pin = CatalogPin::open(&index)?;
        db.execute_batch(
            "CREATE TABLE events(t); INSERT INTO events VALUES(1); PRAGMA wal_checkpoint;",
        )?;
        pin.verify(&index)?;
        Ok(())
    }

    #[test]
    fn continuous_publication_requires_exact_text_keys_in_both_tables() -> Result<()> {
        for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
            check_continuous_publication(encoding)?;
        }
        Ok(())
    }

    fn check_continuous_publication(encoding: &str) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        let db = Connection::open(temp.path().join("index.db"))?;
        db.pragma_update(None, "encoding", encoding)?;
        db.execute_batch(
            "CREATE TABLE recordings(camera NUMERIC COLLATE NOCASE,path TEXT COLLATE RTRIM,
                start_time,end_time,bytes);
             CREATE TABLE kestrel_continuous_clips(camera NUMERIC COLLATE NOCASE,
                path TEXT PRIMARY KEY COLLATE RTRIM,start_time,end_time,bytes,inode,
                directory_inode,state,modified);
             INSERT INTO recordings VALUES ('gate','clip.mp4',1,5,4);",
        )?;
        let path = temp.path().join("clip.mp4");
        fs::write(&path, b"clip")?;
        let file = File::open(&path)?;
        let identity = file.metadata()?;
        let stamp = seal::create(&file, &identity)?;
        let archive = Archive::motion_reader(&cfg)?;
        let clip = Clip {
            path,
            start: 1.,
            end: 5.,
            stamp: PlaybackStamp::parse(&identity, &stamp).unwrap(),
            identity,
            journal: None,
            trigger_ms: Box::default(),
            indexed: Some((true, "gate".into(), "clip.mp4".into())),
            imported_rowid: None,
            exact_camera: false,
            exact_index: true,
        };
        let lookup = |camera| archive.continuous_stamp("clip.mp4", camera, &clip, &clip.identity);
        assert!(matches!(lookup("gate")?, Some(PlaybackStamp::Legacy)));
        db.execute(
            "INSERT INTO kestrel_continuous_clips
             SELECT *,?1,?2,1,?3 FROM recordings",
            (clip.identity.ino(), temp.path().metadata()?.ino(), stamp),
        )?;
        for state in 1..=3 {
            db.execute("UPDATE kestrel_continuous_clips SET state=?1", [state])?;
            archive.check_publication(&clip, &clip.identity, export::Check::Open)?;
        }
        // A filesystem BLOB alone must not look like an absent journal.
        db.execute(
            "UPDATE kestrel_continuous_clips SET path=?1",
            [b"clip.mp4".as_slice()],
        )?;
        assert!(lookup("gate")?.is_none(), "{encoding}");
        db.execute("UPDATE kestrel_continuous_clips SET path='clip.mp4'", [])?;
        for table in ["kestrel_continuous_clips", "recordings"] {
            for change in [
                "camera='GATE'",
                "path='clip.mp4 '",
                "path=CAST(path AS BLOB)",
            ] {
                db.execute(&format!("UPDATE {table} SET {change}"), [])?;
                assert!(lookup("gate")?.is_none(), "{table} {change}");
                assert!(archive
                    .check_publication(&clip, &clip.identity, export::Check::Individual)
                    .is_err());
                db.execute(
                    &format!("UPDATE {table} SET camera='gate',path='clip.mp4'"),
                    [],
                )?;
            }
        }
        // BINARY alone still lets numeric affinity equate 1 and "01".
        db.execute_batch(
            "UPDATE recordings SET camera=1; UPDATE kestrel_continuous_clips SET camera=1;",
        )?;
        assert!(lookup("01")?.is_none());
        Ok(())
    }

    #[test]
    fn restored_native_catalog_recognizes_mixed_case_journals_and_rejects_views() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        let db = Connection::open(temp.path().join("index.db"))?;
        let reader = Archive::motion_reader(&cfg)?;
        let journal = || reader.clip_journal(&cfg.camera[0]);
        db.execute_batch(
            "CREATE TABLE history(path);
             CREATE TRIGGER motion_clips AFTER INSERT ON history BEGIN SELECT 1; END;",
        )?;
        assert_eq!(journal()?, Some(false));
        assert!(!reader.disputed("clip.mp4")?);
        db.execute_batch(
            "CREATE TABLE Motion_Clips(path TEXT PRIMARY KEY);
             CREATE TABLE MOTION_DISPUTES(path TEXT PRIMARY KEY);
             INSERT INTO motion_disputes VALUES ('clip.mp4');
             CREATE VIEW Motion_Events AS SELECT * FROM Motion_Clips;",
        )?;
        assert_eq!(journal()?, Some(true));
        assert!(reader.disputed("clip.mp4")?);
        assert!(!reader.disputed("CLIP.mp4")?);
        assert!(Archive::has_motion_index(&cfg)?);
        db.execute_batch(
            "DROP VIEW Motion_Events;
             DROP TABLE Motion_Clips;
             DROP TABLE MOTION_DISPUTES;
             CREATE VIEW Motion_Clips AS SELECT 'clip.mp4' AS path;
             CREATE VIEW MOTION_DISPUTES AS SELECT 'clip.mp4' AS path;",
        )?;
        assert!(journal().is_err());
        assert!(reader.disputed("clip.mp4").is_err());
        Ok(())
    }

    #[test]
    fn disputes_cover_both_readings_of_an_absolute_path_under_the_import_prefix() -> Result<()> {
        let db = Connection::open_in_memory()?;
        register_dispute_paths(&db, Path::new("/media/frigate/recordings/store"))?;
        db.execute_batch(
            "CREATE TABLE motion_disputes(path TEXT PRIMARY KEY);
             INSERT INTO motion_disputes VALUES('/media/frigate/recordings/store/clip.mp4');",
        )?;
        assert!(motion_disputed(&db, "clip.mp4", true)?);
        assert!(motion_disputed(&db, "store/clip.mp4", false)?);
        db.execute_batch("UPDATE motion_disputes SET path='./clip.mp4'")?;
        let path = "/media/frigate/recordings/store/clip.mp4";
        assert!(motion_disputed(&db, path, true)?);
        assert!(!motion_disputed(&db, path, false)?);
        Ok(())
    }

    #[test]
    fn continuous_fallback_checks_aliases_without_scanning_indexed_history() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        let root = Path::new("/store");
        register_dispute_paths(&db, root)?;
        db.execute_batch(&format!(
            "CREATE TABLE motion_clips(path TEXT PRIMARY KEY);
             CREATE INDEX aliases ON motion_clips(path) WHERE {POSSIBLE_ALIAS};
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<5000)
             INSERT INTO motion_clips SELECT '/store/'||i||'.mp4' FROM n;"
        ))?;
        let path = "/store/clip.mp4";
        let query = format!("SELECT {}", catalog_alias("motion_clips", root, path));
        let published = format!(
            "SELECT {} FROM motion_clips m WHERE m.path=?1",
            scoped_alias("motion_clips")
        );
        db.progress_handler(10000, Some(|| true))?;
        assert!(!db.query_row(&query, [path], |row| row.get::<_, bool>(0))?);
        db.execute("INSERT INTO motion_clips VALUES(?1)", [path])?;
        assert!(!db.query_row(&query, [path], |row| row.get::<_, bool>(0))?);
        assert!(!db.query_row(&published, [path], |row| row.get::<_, bool>(0))?);
        db.execute("INSERT INTO motion_clips VALUES('./clip.mp4')", [])?;
        assert!(db.query_row(&published, [path], |row| row.get::<_, bool>(0))?);
        assert!(db.query_row(&query, [path], |row| row.get::<_, bool>(0))?);
        db.progress_handler(0, None::<fn() -> bool>)?;
        assert!(db.query_row(&published, ["./clip.mp4"], |row| row.get::<_, bool>(0))?);
        Ok(())
    }

    #[test]
    fn restored_native_catalog_checks_journal_keys_and_revalidates_tables() -> Result<()> {
        for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
            check_restored_journal(encoding)?;
        }
        Ok(())
    }

    fn check_restored_journal(encoding: &str) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        let db = Connection::open(temp.path().join("index.db"))?;
        db.pragma_update(None, "encoding", encoding)?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES ('gate','clip.mp4',1,5);
             CREATE TABLE motion_disputes(path TEXT PRIMARY KEY);
             CREATE TABLE motion_clips(path TEXT PRIMARY KEY,camera,start_time,end_time,
                bytes,inode,modified,state);",
        )?;
        let reader = Archive::footage(&cfg, true)?;
        let path = temp.path().join("clip.mp4");
        fs::write(&path, b"clip")?;
        let key = MotionKey {
            path: "clip.mp4".into(),
            camera: "gate".into(),
            source: None,
        };
        let clip = Clip {
            identity: path.metadata()?,
            path,
            start: 1.,
            end: 5.,
            journal: None,
            stamp: PlaybackStamp::Legacy,
            trigger_ms: Box::default(),
            indexed: Some((true, key.camera.clone(), key.path.clone())),
            imported_rowid: None,
            exact_camera: false,
            exact_index: true,
        };
        let recheck = || reader.check_publication(&clip, &clip.identity, export::Check::Open);
        let publication = || reader.publication(&key, &clip, &clip.identity, false);
        recheck()?;
        assert!(publication()?.is_none());
        db.execute(
            "INSERT INTO motion_disputes VALUES(?1)",
            [key.path.as_bytes()],
        )?;
        assert!(reader.disputed(&key.path)?);
        assert!(recheck().is_err());
        db.execute_batch(
            "DELETE FROM motion_disputes;
             INSERT INTO motion_disputes SELECT CAST(path AS BLOB) FROM recordings;",
        )?;
        assert!(reader.disputed(&key.path)?, "{encoding}");
        assert!(recheck().is_err());
        // A legacy continuous entry may use a different spelling of the
        // same native file. Recheck even on a previously opened reader.
        db.execute(
            "UPDATE motion_disputes SET path=?1",
            [clip.path.to_str().unwrap()],
        )?;
        assert!(recheck().is_err(), "{encoding}");
        db.execute_batch("UPDATE motion_disputes SET path='other/clip.mp4'")?;
        recheck()?;
        // A second name need not have a common lexical path at all.
        let other = temp.path().join("held.mp4");
        fs::hard_link(&clip.path, &other)?;
        db.execute_batch("UPDATE motion_disputes SET path='held.mp4'")?;
        assert!(reader
            .check_publication(&clip, &clip.path.metadata()?, export::Check::Open)
            .is_err());
        fs::remove_file(other)?;
        recheck()?;
        // Even without disputes, a published row under another spelling
        // cannot release the same file for unverified continuous playback.
        db.execute_batch("DROP TABLE motion_disputes")?;
        db.execute_batch(
            "INSERT INTO motion_clips(path,camera,state) VALUES('./clip.mp4','other',1)",
        )?;
        assert!(recheck().is_err());
        assert!(publication()?.unwrap().stamp.is_none());
        db.execute_batch("DELETE FROM motion_clips")?;
        for state in [0, 1, 2] {
            db.execute(
                "INSERT INTO motion_clips(path,state) VALUES(?1,?2)",
                (clip.path.to_str().unwrap(), state),
            )?;
            assert!(recheck().is_err(), "{encoding} {state}");
            assert!(publication()?.unwrap().stamp.is_none());
            db.execute_batch("UPDATE motion_clips SET path=CAST(path AS BLOB)")?;
            assert!(recheck().is_err(), "{encoding} {state} BLOB");
            assert!(publication()?.unwrap().stamp.is_none());
            db.execute_batch("UPDATE motion_clips SET path='elsewhere/clip.mp4'")?;
            recheck()?;
            assert!(publication()?.is_none());
            db.execute_batch("DELETE FROM motion_clips")?;
        }
        db.execute(
            "INSERT INTO motion_clips VALUES(?1,'gate',1,5,4,?2,?3,1)",
            (
                &key.path,
                clip.identity.ino(),
                format!("{}-{}", clip.identity.mtime(), clip.identity.mtime_nsec()),
            ),
        )?;
        assert!(publication()?.unwrap().stamp.is_some());
        let published = || reader.published(&key, &clip, &clip.identity, &PlaybackStamp::Legacy);
        assert!(published()?);
        db.execute_batch(
            "ALTER TABLE motion_clips RENAME TO old_clips;
             CREATE VIEW motion_clips AS SELECT * FROM old_clips;",
        )?;
        assert!(published().is_err());
        db.execute_batch(
            "DROP VIEW motion_clips;
             CREATE TABLE motion_clips AS SELECT * FROM old_clips;
             INSERT INTO motion_clips VALUES('clip.mp4','gate',1,5,4,0,'',2);",
        )?;
        assert!(publication()?.unwrap().stamp.is_none());
        assert!(!published()?);
        db.execute_batch("UPDATE motion_clips SET path=CAST(path AS BLOB) WHERE state=2")?;
        assert!(publication()?.unwrap().stamp.is_none());
        db.execute_batch("DELETE FROM motion_clips WHERE typeof(path)='text'")?;
        assert!(publication()?.unwrap().stamp.is_none());
        assert!(recheck().is_err());
        Ok(())
    }

    #[test]
    fn disputed_recordings_are_never_reinterpreted_as_continuous() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        let db = Connection::open(temp.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
          INSERT INTO recordings VALUES ('gate','clip.mp4',1,5);",
        )?;
        fs::write(temp.path().join("clip.mp4"), b"clip")?;
        let reader = Archive::footage(&cfg, true)?;
        let lookup = || reader.clips(&cfg.camera[0], 0, 10);
        let clip = lookup()?.pop().unwrap();
        reader.open_clip(&clip)?;
        db.execute_batch(
            "CREATE TABLE motion_disputes(path TEXT PRIMARY KEY);
          INSERT INTO motion_disputes VALUES ('held.mp4');",
        )?;
        let held = temp.path().join("held.mp4");
        fs::hard_link(&clip.path, &held)?;
        assert!(lookup()?.is_empty());
        assert!(reader.open_clip(&clip).is_err());
        fs::remove_file(held)?;
        reader.open_clip(&clip)?;
        db.execute_batch("UPDATE motion_disputes SET path='clip.mp4';")?;
        assert!(lookup()?.is_empty());
        assert!(reader.open_clip(&clip).is_err());
        db.execute_batch("CREATE TABLE motion_clips(path PRIMARY KEY,camera,start_time,end_time,bytes,inode,modified,state);")?;
        assert!(lookup()?.is_empty());
        db.execute_batch("DELETE FROM motion_disputes;")?;
        assert_eq!(lookup()?.len(), 1);
        db.execute_batch("DELETE FROM recordings;")?;
        assert!(reader.open_clip(&clip).is_err());
        Ok(())
    }

    #[test]
    fn missing_index_requires_the_same_mount() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        let store = temp.path().join("store");
        fs::create_dir(&store)?;
        cfg.store = Some(store.clone());
        let directory = File::open(&store)?;
        assert!(!cfg.has_recording_index()?);
        fs::rename(&store, temp.path().join("old"))?;
        fs::create_dir(&store)?;
        assert!(cfg.probe_index(&directory, &store).is_err());
        Ok(())
    }

    #[test]
    fn imported_samples_require_a_long_enough_clip_even_at_tied_starts() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.archive_db = Some(temp.path().join("index.db"));
        cfg.recordings = Some(temp.path().to_owned());
        let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES ('gate','short.mp4',100,101),('gate','long.mp4',100,110);",
        )?;
        fs::write(temp.path().join("short.mp4"), b"short")?;
        fs::write(temp.path().join("long.mp4"), b"long")?;
        let reader = Archive::imported_reader(&cfg)?;
        let sample = || reader.sample_file(&cfg.camera[0]);
        assert_eq!(io::read_to_string(sample()?)?, "long");
        fs::remove_file(temp.path().join("long.mp4"))?;
        assert!(sample().is_err());
        Ok(())
    }

    #[test]
    fn sample_selection_bypasses_missing_files_but_bounds_older_probes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.archive_db = Some(temp.path().join("index.db"));
        cfg.recordings = Some(temp.path().to_owned());
        let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
        db.execute_batch(
            "CREATE TABLE recordings(camera NUMERIC COLLATE NOCASE,path,start_time,end_time);
             INSERT INTO recordings VALUES ('gate','older.mp4',100,110),
              ('gate','latest.mp4',200,210);",
        )?;
        let older = temp.path().join("older.mp4");
        let latest = temp.path().join("latest.mp4");
        fs::write(temp.path().join("unrelated.mp4"), b"wrong camera")?;
        fs::write(&older, b"older")?;
        let reader = Archive::imported_reader(&cfg)?;
        let sample = || reader.sample_file(&cfg.camera[0]);
        let pinned = sample()?;
        db.execute_batch(
            "INSERT INTO recordings VALUES ('GATE','unrelated.mp4',300,310),
                ('1','unrelated.mp4',300,310);",
        )?;
        // A numeric column can coerce the distinct ID '01' into the number
        // 1 even under BINARY collation. Never grant a sample on that match.
        let mut numeric = cfg.camera[0].clone();
        numeric.id = "01".into();
        assert!(reader.sample_file(&numeric).is_err());
        assert_eq!(io::read_to_string(sample()?)?, "older");
        fs::remove_file(older)?;
        assert_eq!(io::read_to_string(pinned)?, "older");
        assert!(sample().is_err());
        fs::write(&latest, b"restored")?;
        assert_eq!(io::read_to_string(sample()?)?, "restored");
        db.execute_batch(
            "WITH RECURSIVE more(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM more WHERE i<64)
             INSERT INTO recordings SELECT 'gate','missing',300+i,310+i FROM more;",
        )?;
        assert!(sample().is_err());
        Ok(())
    }

    #[test]
    fn imported_ties_page_in_both_directions_one_detection_at_a_time() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.archive_db = Some(temp.path().join("index.db"));
        cfg.recordings = Some(temp.path().to_owned());
        let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
        db.execute_batch(
            "CREATE TABLE detections(id TEXT COLLATE NOCASE,camera TEXT COLLATE NOCASE,label,start_time,end_time);
             CREATE VIEW event AS SELECT * FROM detections;
             INSERT INTO detections VALUES
              (NULL,'gate','first',10.5,12),(NULL,'gate','second',10.5,12),
              ('A','gate','third',10.5,12),('a','gate','fourth',10.5,12),
              ('a','gate','fifth',10.5,13),('a','gate','fifth',10.5,13),
              ('a','GATE','unrelated',10.5,14);",
        )?;
        let mut page = EventPage::Latest;
        let expected = ["first", "second", "third", "fourth", "fifth", "fifth"];
        for newer in [false, true] {
            let mut labels = Vec::new();
            loop {
                let reader = Archive::camera_event_page(&cfg, false, 0, 1, &page)?;
                let Some(event) = reader.events.first() else {
                    break;
                };
                assert!(labels.len() < expected.len());
                labels.push(event.label.clone());
                let key = EventKey::from(event);
                page = if newer {
                    EventPage::Newer(key)
                } else {
                    EventPage::Older(key)
                };
            }
            if !newer {
                labels.reverse();
                page = EventPage::Newer(EventKey::from(Moment::new(1).unwrap()));
            }
            assert_eq!(labels, expected);
        }
        Ok(())
    }

    #[test]
    fn malformed_bounds_do_not_spend_the_playback_page_budget() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.archive_db = Some(temp.path().join("index.db"));
        cfg.recordings = Some(temp.path().to_owned());
        let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
        db.execute_batch(
            "CREATE TABLE event(id,camera,label,start_time,end_time);
             INSERT INTO event VALUES ('a','gate','person',10,30);
             CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES ('gate','ok.mp4',10,30),('gate','bad',13,12),
                ('gate','bad',14,14),('gate','bad',15,1e999);
             WITH RECURSIVE many(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM many WHERE i<1024)
             INSERT INTO recordings SELECT 'gate','missing.mp4',11,'unknown' FROM many;",
        )?;
        fs::write(temp.path().join("ok.mp4"), b"ok")?;
        let reader = Archive::open(&cfg)?;
        let read = |at| reader.page_clips(&cfg.camera[0], 0, at, 1, || true);
        for at in [None, Moment::new(20)] {
            let page = read(at)?;
            assert_eq!(page.len(), 1);
            assert_eq!(page[0].1.start, 10.);
        }
        db.execute(
            "UPDATE recordings SET end_time=30 WHERE path='missing.mp4'",
            [],
        )?;
        // The same missing key only consumes one slot, even when repeated
        // by an import. Distinct intervals must still exhaust the budget.
        assert_eq!(read(None)?[0].1.start, 10.);
        db.execute(
            "UPDATE recordings SET start_time=11+rowid/1000.0 WHERE path='missing.mp4'",
            [],
        )?;
        assert!(matches!(read(None), Err(e) if e.to_string().contains("Too many unavailable")));
        Ok(())
    }

    #[test]
    fn imported_event_page_keeps_its_camera_after_a_config_reorder() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.archive_db = Some(temp.path().join("index.db"));
        cfg.recordings = Some(temp.path().to_owned());
        let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
        db.execute_batch(
            "CREATE TABLE event(id,camera,label,start_time,end_time);
             INSERT INTO event VALUES ('a','gate','person',10,30);
             CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES ('garage','garage.mp4',10,30);",
        )?;
        let path = temp.path().join("garage.mp4");
        fs::write(&path, b"garage")?;
        let page = Archive::camera_events(&cfg, false, 0, 1)?;
        assert_eq!(page.events.len(), 1);
        cfg.camera.swap(0, 1);
        let other = &cfg.camera[0];
        assert!(page.page_clips(other, 0, None, 1, || true).is_err());
        assert!(page.clip_at(other, 15., || true).is_err());
        assert!(page.clips(other, 10, 30).is_err());
        assert!(page.sample_file_if_indexed(other).is_err());
        assert!(page.sample_versioned(other).is_err());
        assert!(page
            .page_clips(&cfg.camera[1], 0, None, 1, || true)?
            .is_empty());
        let desktop = Archive::imported_reader(&cfg)?;
        desktop.clips(other, 10, 30)?;
        assert!(desktop.sample_file_if_indexed(other)?.is_some());
        desktop.sample_versioned(other)?;
        let cached = Clip {
            identity: path.metadata()?,
            path,
            start: 10.,
            end: 30.,
            journal: None,
            stamp: PlaybackStamp::Legacy,
            trigger_ms: Box::default(),
            indexed: Some((false, other.id.clone(), "garage.mp4".into())),
            imported_rowid: None,
            exact_camera: false,
            exact_index: false,
        };
        assert!(matches!(page.open_clip(&cached), Err(e) if e.to_string().contains("camera")));
        Ok(())
    }

    #[test]
    fn imported_points_respect_both_limits_of_the_search_hour() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.archive_db = Some(temp.path().join("index.db"));
        cfg.recordings = Some(temp.path().to_owned());
        let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
        db.execute_batch(
            "CREATE TABLE event(id,camera,label,start_time,end_time);
             INSERT INTO event VALUES (NULL,'gate','before',99,100),(NULL,'gate','start',100,100),
                (NULL,'gate','after',3700,3700);
             CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES ('gate','clip.mp4',99,3701);",
        )?;
        fs::write(temp.path().join("clip.mp4"), b"clip")?;
        let cam = &cfg.camera[0];
        let at = Moment::new(1900).unwrap();
        let near = Archive::camera_event_page(&cfg, false, 0, 5, &EventPage::Near(at))?;
        assert_eq!(near.events.len(), 1);
        assert_eq!(near.events[0].label, "start");
        let latest = Archive::camera_events(&cfg, false, 0, 5)?;
        assert_eq!(latest.page_clips(cam, 0, None, 10, || true)?.len(), 3);
        let selected = latest.page_clips(cam, 0, Some(at), 10, || true)?;
        assert_eq!(selected.len(), 1);
        assert_eq!(
            io::read_to_string(latest.open_clip(&selected[0].1)?)?,
            "clip"
        );
        assert_eq!(latest.events[selected[0].0].label, "start");
        for event in &latest.events {
            assert_eq!(
                !latest.event_near(cam, event, at)?.is_empty(),
                event.label == "start"
            );
        }
        Ok(())
    }

    #[test]
    fn footage_skips_bad_bounds_before_grouping() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.archive_db = Some(temp.path().join("index.db"));
        cfg.recordings = Some(temp.path().to_owned());
        let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES ('gate','good',10.125,20.375),
              ('gate','text',11,'unknown'),('gate','infinite',12,1e999),
              ('gate','backwards',2,1),('gate','empty',3,3),('gate','missing',NULL,60),
              ('gate','out-of-range',15,253402300801),('gate','early',-0.5,-0.1);",
        )?;
        for camera in [None, Some(0)] {
            let reader = Archive::desktop(&cfg, false, true, camera)?;
            assert_eq!(reader.events.len(), 2);
            let event = &reader.events[0];
            assert_eq!((event.exact_start, event.exact_end), (10.125, 20.375));
            assert_eq!(reader.events[1].start, -1);
        }
        Ok(())
    }

    #[test]
    fn playback_and_comparison_skip_impossible_times_before_the_scan_limit() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.archive_db = Some(temp.path().join("index.db"));
        cfg.recordings = Some(temp.path().to_owned());
        let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES ('gate','good.mp4',100,110),
                 ('gate','bad.mp4',105,253402300801),
                 ('gate','bad.mp4',-62135596801,100),
                 ('gate','early.mp4',-2,-1);",
        )?;
        for name in ["good.mp4", "bad.mp4", "early.mp4"] {
            fs::write(temp.path().join(name), name)?;
        }
        let cam = &cfg.camera[0];
        let reader = Archive::desktop(&cfg, false, true, None)?;
        assert_eq!(reader.events.len(), 2);
        assert_eq!(reader.group(cam, &reader.events[0])?.len(), 1);
        assert_eq!(reader.group(cam, &reader.events[1])?[0].start, -2.);
        assert_eq!(
            reader
                .first_in_hour(cam, 0., 3600., || true)?
                .unwrap()
                .start,
            100.
        );
        assert!(reader.adjacent_clip(cam, 101., false, || true)?.is_none());
        assert_eq!(
            std::io::read_to_string(reader.sample_file(cam)?)?,
            "good.mp4"
        );
        db.execute_batch(
            "WITH RECURSIVE many(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM many WHERE i<513)
             INSERT INTO recordings SELECT 'gate','bad.mp4',95,253402300801 FROM many;",
        )?;
        let compared = reader.comparison_clips(cam, 105., || true)?;
        assert_eq!(compared.len(), 1);
        assert_eq!(compared[0].start, 100.);
        Ok(())
    }

    #[test]
    fn imported_catalog_skips_malformed_rows() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.archive_db = Some(temp.path().join("index.db"));
        cfg.recordings = Some(temp.path().to_owned());
        let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
        db.execute_batch(
            "CREATE TABLE event(id,camera,label,start_time,end_time);
            INSERT INTO event VALUES ('ok','gate','person',10,30),('bad','gate',NULL,1,2);
            CREATE TABLE recordings(camera,path,start_time,end_time);
            INSERT INTO recordings VALUES ('gate','ok.mp4',10,30),('gate','bad.mp4',19,'unknown');",
        )?;
        fs::write(temp.path().join("ok.mp4"), b"good")?;
        let reader = Archive::open(&cfg)?;
        assert_eq!(reader.events.len(), 1);
        db.execute_batch("INSERT INTO event VALUES ('bad','gate',NULL,34,35),('bad','gate',CAST(X'80' AS TEXT),40,45)")?;
        let page = Archive::camera_events(&cfg, false, 0, 1)?;
        assert_eq!(
            page.events.first().and_then(|event| event.id.as_deref()),
            Some("ok")
        );
        let clip = reader.clip_at(&cfg.camera[0], 20., || true)?.unwrap();
        assert!(reader.open_clip_active(&clip, || false).is_err());
        assert_eq!(
            reader.clip_at(&cfg.camera[0], 20., || true)?.unwrap().start,
            10.
        );
        Ok(())
    }

    #[test]
    fn hour_and_jump_skip_failed_content_seals() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        let db = Connection::open(temp.path().join("index.db"))?;
        db.execute_batch("CREATE TABLE recordings(camera,path,start_time,end_time);
            CREATE TABLE motion_clips(path PRIMARY KEY,camera,start_time,end_time,bytes,inode,modified,state);")?;
        for (file, start, end) in [
            ("old.mp4", 10, 30),
            ("bad.mp4", 19, 25),
            ("later.mp4", 35, 40),
        ] {
            let path = temp.path().join(file);
            fs::write(&path, b"good")?;
            let info = path.metadata()?;
            let stamp = seal::create(&File::open(&path)?, &info)?;
            db.execute(
                "INSERT INTO motion_clips VALUES(?1,'gate',?2,?3,4,?4,?5,1)",
                (file, start, end, info.ino(), stamp),
            )?;
            if file == "bad.mp4" {
                fs::write(&path, b"evil")?;
                File::open(&path)?.set_modified(info.modified()?)?;
            }
        }
        db.execute_batch(
            "INSERT INTO recordings SELECT camera,path,start_time,end_time FROM motion_clips",
        )?;
        let reader = Archive::motion_reader(&cfg)?;
        let cam = &cfg.camera[0];
        // Metadata alone admits this candidate, but the final checksum
        // must reject it even on an ordinary, short comparison scan.
        let clips = reader.comparison_clips(cam, 20., || true)?;
        let damaged = clips.iter().find(|clip| clip.start == 19.).unwrap();
        assert!(reader
            .comparison_clips_for(cam, 20., damaged, || true)
            .is_err());
        assert_eq!(
            reader.verified_clip_at(cam, 20., || true)?.unwrap().start,
            10.
        );
        drop(reader);
        db.execute_batch("PRAGMA journal_mode=WAL;")?;
        let reader = Archive::motion_reader(&cfg)?;
        // Retire after the cursor has stepped, with the file still in place.
        for kind in 0..4 {
            db.execute_batch("UPDATE motion_clips SET state=1 WHERE path='old.mp4'")?;
            let calls = std::cell::Cell::new(0);
            let active = || {
                calls.set(calls.get() + 1);
                if calls.get() == 2 {
                    db.execute_batch("UPDATE motion_clips SET state=2 WHERE path='old.mp4'")
                        .unwrap();
                }
                true
            };
            let found = match kind {
                0 => reader.verified_clip_at(cam, 12., active)?,
                1 => reader.adjacent_clip(cam, 32., true, active)?,
                2 => reader.first_in_hour(cam, 12., 31., active)?,
                // A bookmark can also see the next surviving overlap.
                _ => reader
                    .open_bookmark(cam, 12.0..42.0, active)?
                    .map(|(clip, _)| clip),
            };
            assert!(calls.get() >= 2, "search {kind}");
            assert_eq!(
                found.map(|clip| clip.start),
                (kind == 3).then_some(35.),
                "search {kind}"
            );
        }
        db.execute_batch("DELETE FROM recordings WHERE path='old.mp4'")?;
        assert_eq!(
            reader.first_in_hour(cam, 15., 42., || true)?.unwrap().start,
            35.
        );
        assert!(reader.first_in_hour(cam, 15., 34., || true)?.is_none());
        assert!(reader.adjacent_clip(cam, 32., true, || true)?.is_none());
        Ok(())
    }

    #[test]
    fn desktop_filters_before_the_cap_for_motion_recordings_and_imports() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(root.to_owned());
        cfg.recordings = cfg.store.clone();
        cfg.archive_db = Some(root.join("index.db"));
        cfg.thumbnails = Some(root.join("thumbs"));
        let thumb = root.join("thumbs/garage/quiet.webp");
        fs::create_dir_all(thumb.parent().unwrap())?;
        fs::write(&thumb, [])?;
        let db = Connection::open(root.join("index.db"))?;
        db.execute_batch(&format!(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES ('garage','quiet',10,20);
             WITH RECURSIVE busy(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM busy WHERE n<5001)
             INSERT INTO recordings SELECT 'gate',CAST(n AS TEXT),n*300,n*300+10 FROM busy;
             CREATE TABLE motion_clips AS SELECT *,1 AS state FROM recordings;
             CREATE VIEW motion_events AS {};
             CREATE VIEW event AS SELECT path AS id,camera,'person' AS label,start_time,end_time FROM recordings;",
            motion_events_sql(false)
        ))?;
        for native in [true, false] {
            let canceled = Archive::desktop_filtered_active(
                &cfg,
                native,
                false,
                None,
                &DesktopFilter::default(),
                || true,
            )
            .err()
            .unwrap();
            assert_eq!(
                canceled
                    .downcast_ref::<rusqlite::Error>()
                    .and_then(|e| e.sqlite_error_code()),
                Some(rusqlite::ErrorCode::OperationInterrupted)
            );
        }
        for (native, footage) in [(true, false), (true, true), (false, true), (false, false)] {
            let all = Archive::desktop(&cfg, native, footage, None)?;
            assert_eq!(all.events.len(), 5000);
            assert!(all.events.iter().all(|e| e.camera == 0));
            let quiet = Archive::desktop(&cfg, native, footage, Some(1))?;
            assert_eq!(quiet.events.len(), 1);
            let event = &quiet.events[0];
            assert_eq!((event.camera, event.start, event.end), (1, 10, 20));
            assert_eq!(
                event.thumbnail.as_ref(),
                (!native && !footage).then_some(&thumb)
            );
        }
        assert!(Archive::desktop(&cfg, true, false, Some(2)).is_err());
        // This index has no stream bindings. Native web access still fails closed.
        assert!(Archive::camera_events(&cfg, true, 1, 50)?.events.is_empty());
        db.execute_batch(
            "DROP VIEW motion_events; DROP TABLE motion_clips;
            CREATE VIEW motion_events AS SELECT camera,start_time,end_time FROM recordings",
        )?;
        let legacy = Archive::desktop(&cfg, true, false, Some(1))?;
        assert_eq!(legacy.events.len(), 1);
        assert_eq!(legacy.events[0].camera, 1);
        Ok(())
    }

    #[test]
    fn nested_and_tied_motion_uses_the_furthest_end_per_camera_and_scope() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        let db = Connection::open(temp.path().join("index.db"))?;
        // Simulate a journal opened before its stored view has been upgraded.
        db.execute_batch(
            "CREATE TABLE motion_clips(path TEXT PRIMARY KEY,camera,start_time REAL,end_time REAL,state);
             CREATE VIEW motion_events AS SELECT camera,start_time,end_time FROM motion_clips;
             INSERT INTO motion_clips VALUES
               ('long','gate',0.25,20.25,1),('nested','gate',1,2,1),('later','gate',4,5,1),
               ('adjacent','gate',21.25,22.25,1),('pending','gate',20,30,0),
               ('retiring','gate',21,27,2),('other','garage',22,26,1),
               ('short','gate',23.5,25,1),('tied','gate',23.5,35,1),
               ('duplicate','gate',23.5,35,1),('tail','gate',32,37,1);
             CREATE TABLE recordings AS SELECT * FROM motion_clips;
             CREATE TABLE motion_origins(path TEXT PRIMARY KEY, source TEXT NOT NULL);",
        )?;
        db.execute(
            "INSERT INTO motion_origins SELECT path,?1 FROM motion_clips",
            [stream_identity(&cfg.camera[0])],
        )?;
        let bounds = |archive: Archive| {
            archive
                .events
                .iter()
                .map(|e| (e.camera, e.start, e.end))
                .collect::<Vec<_>>()
        };
        let expected = [(0, 23, 37), (0, 0, 23)];
        let web = || Archive::camera_events(&cfg, true, 0, 50).map(bounds);
        assert_eq!(
            bounds(Archive::motion(&cfg)?),
            [(0, 23, 37), (1, 22, 26), (0, 0, 23)]
        );
        assert_eq!(
            bounds(Archive::desktop(&cfg, true, false, Some(0))?),
            expected
        );
        assert_eq!(web()?, expected);
        // A longer enclosing clip from another source can join these events
        // on desktop. Its end must never affect the web running maximum.
        db.execute_batch(
            "INSERT INTO motion_clips VALUES ('previous','gate',1,40,1);
             INSERT INTO recordings SELECT * FROM motion_clips WHERE path='previous';
             INSERT INTO motion_origins VALUES ('previous','old stream');",
        )?;
        assert_eq!(
            bounds(Archive::desktop(&cfg, true, false, Some(0))?),
            [(0, 0, 40)]
        );
        assert_eq!(web()?, expected);
        Ok(())
    }

    #[test]
    fn empty_recordings_cannot_bridge_motion_events() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        let db = Connection::open(temp.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE motion_clips(path,camera,start_time REAL,end_time REAL,state);
             INSERT INTO motion_clips VALUES
              ('a','gate',100,110,1),('gap','gate',111,111,1),
              ('b','gate',112,122,1),('empty','gate',150,150,1);
             CREATE TABLE recordings AS SELECT * FROM motion_clips;
             CREATE TABLE motion_origins(path,source);",
        )?;
        db.execute(
            "INSERT INTO motion_origins SELECT path,? FROM motion_clips",
            [stream_identity(&cfg.camera[0])],
        )?;
        for reader in [
            Archive::motion(&cfg)?,
            Archive::camera_events(&cfg, true, 0, 5)?,
        ] {
            let bounds: Vec<_> = reader.events.iter().map(|e| (e.start, e.end)).collect();
            assert_eq!(bounds, [(112, 122), (100, 110)]);
        }
        Ok(())
    }

    #[test]
    fn invalid_motion_rows_do_not_join_or_hide_valid_intervals() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        let db = Connection::open(temp.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE motion_clips(path,camera,start_time REAL,end_time REAL,state);
             INSERT INTO motion_clips VALUES
              ('a','gate',10,11,1),('b','gate',30,31,1),('bad','gate',12,1e999,1),
              ('text','gate',13,'invalid',1),('backward','gate',33,32,1),('negative','gate',-1,10,1);
             CREATE TABLE recordings AS SELECT * FROM motion_clips;
             CREATE TABLE motion_origins(path,source);",
        )?;
        db.execute(
            "INSERT INTO motion_origins SELECT path,? FROM motion_clips",
            [stream_identity(&cfg.camera[0])],
        )?;
        for reader in [
            Archive::motion(&cfg)?,
            Archive::camera_events(&cfg, true, 0, 5)?,
        ] {
            let bounds = reader
                .events
                .iter()
                .map(|e| (e.start, e.end))
                .collect::<Vec<_>>();
            assert_eq!(bounds, [(30, 31), (10, 11)]);
        }
        Ok(())
    }

    #[test]
    fn scoped_motion_uses_the_same_boundaries_and_filters_before_limiting() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        let db = Connection::open(temp.path().join("index.db"))?;
        db.execute_batch(&format!(
            "CREATE TABLE motion_clips(camera,start_time REAL,end_time REAL,state);
             CREATE VIEW motion_events AS {};
             INSERT INTO motion_clips VALUES
               ('gate',0,1,1),('gate',10.2,20.2,1),('gate',21.2,31.2,1),
               ('gate',31.2,41.2,0),('gate',41.2,51.2,1),('gate',52,62,2),
               ('garage',12,23,1),('garage',55,65,1),('garage',75,85,1);
             ALTER TABLE motion_clips ADD COLUMN path TEXT;
             UPDATE motion_clips SET path=rowid;
             CREATE TABLE recordings AS SELECT * FROM motion_clips;
             CREATE TABLE motion_origins(path TEXT PRIMARY KEY, source TEXT NOT NULL);",
            motion_events_sql(false)
        ))?;
        db.execute(
            "INSERT INTO motion_origins SELECT path,?1 FROM motion_clips",
            [stream_identity(&cfg.camera[0])],
        )?;
        let all = Archive::motion(&cfg)?;
        let each = Archive::camera_events(&cfg, true, 0, 2)?;
        let bounds = |e: &Event| (e.camera, e.start, e.end);
        let expected = all
            .events
            .iter()
            .filter(|e| e.camera == 0)
            .take(2)
            .map(bounds)
            .collect::<Vec<_>>();
        assert_eq!(expected, [(0, 41, 52), (0, 10, 32)]);
        assert_eq!(each.events.iter().map(bounds).collect::<Vec<_>>(), expected);
        assert!(Archive::camera_events(&cfg, true, 2, 1).is_err());
        // The newest event and the end of the preceding event are disputed.
        // Remove both before grouping and applying the two-event page limit.
        db.execute_batch(
            "CREATE TABLE motion_disputes(path TEXT PRIMARY KEY);
             INSERT INTO motion_disputes SELECT path FROM motion_clips
             WHERE camera='gate' AND start_time IN (21.2,41.2);",
        )?;
        let page = Archive::camera_events(&cfg, true, 0, 2)?;
        assert_eq!(
            page.events.iter().map(bounds).collect::<Vec<_>>(),
            [(0, 10, 21), (0, 0, 1)]
        );
        db.execute_batch(
            "DROP TABLE motion_disputes;
             CREATE VIEW motion_disputes AS SELECT path FROM motion_clips WHERE 0;",
        )?;
        assert!(Archive::camera_events(&cfg, true, 0, 2).is_err());
        assert!(each.clips(&cfg.camera[0], 0, 52).is_err());
        Ok(())
    }

    #[test]
    fn imported_incident_rechecks_seek_to_verified_rows_on_unindexed_tables() -> Result<()> {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        fn work(db: &mut Archive, clips: &[Clip], whole: bool) -> Result<usize> {
            let ticks = Arc::new(AtomicUsize::new(0));
            let count = ticks.clone();
            db.db.progress_handler(
                1024,
                Some(move || {
                    count.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            )?;
            if whole {
                db.recheck_export(clips, || true)?;
            } else {
                for clip in clips {
                    db.open_clip(clip)?;
                    db.recheck_publication(clip)?;
                }
            }
            db.db.progress_handler(0, None::<fn() -> bool>)?;
            Ok(ticks.load(Ordering::Relaxed))
        }

        let dir = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.recordings = Some(dir.path().to_owned());
        cfg.archive_db = Some(dir.path().join("index.db"));
        let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<8192)
             INSERT INTO recordings SELECT 'other','unused',i,i+1 FROM n;",
        )?;
        for i in 0..12 {
            let file = format!("clip-{i}.mp4");
            fs::write(dir.path().join(&file), b"sample")?;
            db.execute(
                "INSERT INTO recordings VALUES('gate',?1,?2,?2+1)",
                (file, i),
            )?;
        }
        let cam = &cfg.camera[0];
        let source = Archive::imported_reader(&cfg)?;
        let ordinary = source.clips(cam, 0, 12)?;
        let mut incident = vec![];
        source.visit_recordings(cam, 0.0..12., || true, |c| incident.push(c))?;
        assert_eq!(incident.len(), 12);
        assert_eq!(ordinary.len(), incident.len());
        let mut reader = Archive::imported_reader(&cfg)?;
        let linear = work(&mut reader, &ordinary, false)?;
        let quick = work(&mut reader, &incident, false)?;
        eprintln!("SQLite progress ticks, ordinary {linear}, incident {quick}");
        assert!(
            linear > 100 && quick * 10 < linear,
            "SQLite progress ticks, ordinary {linear}, incident {quick}"
        );

        // A row number by itself never establishes membership. Moving the
        // identical original to a different row must remain compatible.
        let clip = &incident[0];
        for change in [
            "camera='other'",
            "path='other.mp4'",
            "start_time=-1",
            "end_time=2",
        ] {
            let rowid = clip.imported_rowid.unwrap();
            db.execute(
                &format!("UPDATE recordings SET {change} WHERE _rowid_=?1"),
                [rowid],
            )?;
            assert!(reader.open_clip(clip).is_err());
            assert!(reader.recheck_publication(clip).is_err());
            db.execute(
                "UPDATE recordings SET camera='gate',path='clip-0.mp4',
                 start_time=0,end_time=1 WHERE _rowid_=?1",
                [rowid],
            )?;
        }
        db.execute(
            "UPDATE recordings SET _rowid_=50000 WHERE path='clip-0.mp4'",
            [],
        )?;
        reader.recheck_publication(clip)?;
        db.execute("DELETE FROM recordings WHERE path='clip-0.mp4'", [])?;
        assert!(reader.recheck_publication(clip).is_err());

        // Renumber every surviving hint between preparation and copy, then
        // use a new reader with the old selection at the final barrier.
        let remaining = &incident[1..];
        assert!(reader.prepare_export(remaining, || true).is_err());
        reader.prepare_export(remaining, || false)?;
        let direct = work(&mut reader, remaining, true)?;
        db.execute_batch("DELETE FROM recordings WHERE _rowid_=1; VACUUM;")?;
        let moved = work(&mut reader, remaining, false)?;
        let mut latest = Archive::imported_reader(&cfg)?;
        latest.prepare_export(remaining, || false)?;
        let final_pass = work(&mut latest, remaining, true)?;
        eprintln!(
            "SQLite progress ticks, direct {direct}, renumbered opens {moved}, final {final_pass}"
        );
        assert!(direct < 15 && moved < 160 && final_pass < 160);
        db.execute("DELETE FROM recordings WHERE path='clip-1.mp4'", [])?;
        assert!(reader.open_clip(&remaining[0]).is_err());
        assert!(latest.recheck_export(remaining, || true).is_err());
        Ok(())
    }

    #[test]
    fn incident_revalidation_handles_an_import_rebuilt_without_rowids() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.recordings = Some(dir.path().to_owned());
        cfg.archive_db = Some(dir.path().join("index.db"));
        let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES ('gate','clip.mp4',0,1);",
        )?;
        fs::write(dir.path().join("clip.mp4"), b"sample")?;
        let source = Archive::imported_reader(&cfg)?;
        let mut clips = Vec::new();
        source.visit_recordings(&cfg.camera[0], 0.0..1., || true, |c| clips.push(c))?;
        let clip = &clips[0];
        assert!(clip.imported_rowid.is_some());
        source.open_clip(clip)?;
        db.execute_batch(
            "ALTER TABLE recordings RENAME TO old;
             CREATE TABLE recordings(camera,path PRIMARY KEY,start_time,end_time) WITHOUT ROWID;
             INSERT INTO recordings SELECT * FROM old;",
        )?;
        source.recheck_publication(clip)?;
        let reader = Archive::imported_reader(&cfg)?;
        reader.open_clip(clip)?;
        db.execute_batch("UPDATE recordings SET camera='other'")?;
        assert!(reader.recheck_publication(clip).is_err());
        Ok(())
    }

    #[test]
    fn incident_view_membership_can_expire_without_a_commit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.recordings = Some(dir.path().to_owned());
        cfg.archive_db = Some(dir.path().join("index.db"));
        let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
        // Stand in for unixepoch() with a deterministic connection-local value.
        db.execute_batch(
            "CREATE TABLE originals(camera,path,start_time,end_time);
             INSERT INTO originals VALUES ('gate','a.mp4',0,1),('gate','b.mp4',1,2);
             CREATE VIEW recordings AS SELECT * FROM originals
             WHERE path='a.mp4' OR (SELECT cache_size FROM pragma_cache_size)=42;",
        )?;
        for file in ["a.mp4", "b.mp4"] {
            fs::write(dir.path().join(file), b"sample")?;
        }
        let mut reader = Archive::imported_reader(&cfg)?;
        reader.db.pragma_update(None, "cache_size", 42)?;
        let mut clips = Vec::new();
        reader.visit_recordings(&cfg.camera[0], 0.0..2., || true, |c| clips.push(c))?;
        assert_eq!(clips.len(), 2);
        reader.prepare_export(&clips, || false)?;
        reader.open_clip(&clips[0])?;
        reader.recheck_publication(&clips[0])?;
        let version = || {
            reader
                .db
                .query_row("PRAGMA main.data_version", [], |r| r.get::<_, i64>(0))
        };
        let before = version()?;
        reader.db.pragma_update(None, "cache_size", 43)?;
        assert_eq!(before, version()?);
        assert_eq!(
            reader
                .db
                .query_row("SELECT COUNT(*) FROM recordings", [], |r| r
                    .get::<_, i64>(0))?,
            1
        );
        assert!(reader.open_clip(&clips[1]).is_err());
        assert!(reader.recheck_publication(&clips[1]).is_err());
        assert!(reader.recheck_export(&clips, || true).is_err());
        reader.recheck_publication(&clips[0])?;
        reader.db.pragma_update(None, "cache_size", 42)?;
        reader.open_clip(&clips[1])?;
        reader.recheck_export(&clips, || true)?;
        assert!(reader.recheck_export(&clips, || false).is_err());
        fs::write(dir.path().join("b.mp4"), b"altered")?;
        assert!(reader.recheck_export(&clips, || true).is_err());
        Ok(())
    }

    #[test]
    fn incident_metadata_stops_oversized_values_inside_sqlite() -> Result<()> {
        use rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH;
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.recordings = Some(dir.path().to_owned());
        cfg.archive_db = Some(dir.path().join("index.db"));
        let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
        db.execute_batch(
            "CREATE VIEW recordings AS SELECT 'gate' AS camera,
            CAST(zeroblob(16777217) AS TEXT) AS path, 0 AS start_time, 1 AS end_time;",
        )?;
        let mut reader = Archive::imported_reader(&cfg)?;
        let original = reader.db.limit(SQLITE_LIMIT_LENGTH)?;
        for limit in [original, 1024 * 1024] {
            reader.db.set_limit(SQLITE_LIMIT_LENGTH, limit)?;
            let mut charged = false;
            let error = reader
                .desktop_read(
                    || false,
                    |archive| {
                        archive.visit_recordings_bounded(
                            &cfg.camera[0],
                            0.0..1.,
                            || true,
                            |_| {
                                charged = true;
                                false
                            },
                            |_| {},
                        )
                    },
                )
                .unwrap_err();
            assert!(!charged && error.to_string().contains("metadata budget"));
            assert_eq!(
                error
                    .downcast_ref::<rusqlite::Error>()
                    .and_then(|e| e.sqlite_error_code()),
                Some(rusqlite::ErrorCode::TooBig)
            );
            assert_eq!(reader.db.limit(SQLITE_LIMIT_LENGTH)?, limit);
        }
        Ok(())
    }

    #[test]
    fn incident_budget_stops_an_unindexed_import_before_any_sort() -> Result<()> {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.recordings = Some(dir.path().to_owned());
        cfg.archive_db = Some(dir.path().join("index.db"));
        let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
             WITH RECURSIVE n(i) AS (VALUES(8192) UNION ALL SELECT i-1 FROM n WHERE i>1)
             INSERT INTO recordings SELECT 'gate',i||'.mp4',0,1 FROM n;",
        )?;
        let mut reader = Archive::imported_reader(&cfg)?;
        let ticks = Arc::new(AtomicUsize::new(0));
        let counter = ticks.clone();
        reader.db.progress_handler(
            1024,
            Some(move || {
                counter.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )?;
        let err = reader
            .visit_recordings_bounded(&cfg.camera[0], 0.0..1., || true, |_| false, |_| {})
            .unwrap_err();
        assert!(err.to_string().contains("budget"));
        let work = ticks.load(Ordering::Relaxed);
        assert!(
            work < 10,
            "{work} progress ticks before the first budget check"
        );
        Ok(())
    }

    #[test]
    fn browser_membership_stays_exact_across_readers_and_local_export_batches() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.recordings = Some(dir.path().to_owned());
        cfg.archive_db = Some(dir.path().join("index.db"));
        let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
        db.execute_batch(
            "CREATE TABLE originals(camera TEXT COLLATE NOCASE,path TEXT COLLATE RTRIM,start_time,end_time);
             CREATE VIEW recordings AS SELECT * FROM originals;
             INSERT INTO originals VALUES ('gate','one.mp4',0,10), ('GATE','two.mp4',10,20);
             CREATE TABLE event(id,camera,label,start_time,end_time);
             INSERT INTO event VALUES ('event','gate','motion',0,20);",
        )?;
        fs::write(dir.path().join("one.mp4"), b"first")?;
        fs::write(dir.path().join("two.mp4"), b"second")?;
        let cam = &cfg.camera[0];
        let mut local = Archive::imported_reader(&cfg)?;
        let mut clips = Vec::new();
        local.visit_recordings(cam, 0.0..20., || true, |clip| clips.push(clip))?;
        assert_eq!(clips.len(), 2);
        local.prepare_export(&clips, || false)?;
        assert!(local.verified_clip_at(cam, 15., || true)?.is_some());
        assert_eq!(io::read_to_string(local.sample_file(cam)?)?, "first");
        let mut web = Archive::camera_events(&cfg, false, 0, 10)?;
        assert!(web.verified_clip_at(cam, 15., || true)?.is_none());
        let shown = web.timeline_clips(cam, 0, &EventPage::Latest, 10, || true)?;
        assert_eq!(shown.clips.len(), 1);
        let granted = &shown.clips[0].1;
        local.open_clip(granted)?;
        // A valid clip grant does not turn a camera page into a desktop
        // reader or let export preparation replace its query deadline.
        let selection = [granted.clone(), granted.clone()];
        let mut visited = 0;
        let results = [
            web.visit_recordings(cam, 0.0..20., || true, |_| visited += 1),
            web.prepare_export(&selection, || false),
            web.recheck_export(&selection, || true),
        ];
        for result in results {
            assert_eq!(result.unwrap_err().to_string(), "Desktop archive required");
        }
        assert_eq!(visited, 0);
        web.open_clip(granted)?;
        // Both readers point at the same catalog and file. Desktop
        // aliases must never validate a browser handle on a fresh reader.
        for (camera, path) in [("GATE", "one.mp4"), ("gate", "one.mp4 ")] {
            db.execute(
                "UPDATE originals SET camera=?1,path=?2 WHERE start_time=0",
                (camera, path),
            )?;
            local.open_clip(&clips[0])?;
            local.recheck_publication(&clips[0])?;
            assert!(web.open_clip(&clips[0]).is_err());
            assert!(local.open_clip(granted).is_err());
            assert!(local.recheck_publication(granted).is_err());
            assert!(Archive::imported_reader(&cfg)?.open_clip(granted).is_err());
        }
        Ok(())
    }

    #[test]
    fn overflowed_import_ids_cannot_share_a_numeric_recording() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.recordings = Some(dir.path().to_owned());
        cfg.archive_db = Some(dir.path().join("index.db"));
        cfg.camera[0].id = "1e999".into();
        cfg.camera[1].id = "2e999".into();
        let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
        db.execute_batch(
            "CREATE TABLE recordings(camera NUMERIC,path,start_time,end_time);
             INSERT INTO recordings VALUES ('1e999','first.mp4',0,10);",
        )?;
        let reader = Archive::imported_reader(&cfg)?;
        for cam in &cfg.camera[..2] {
            let scan = ClipScan {
                range: 0.0..10.0,
                grouped: false,
                motion: false,
                max_rows: Some(0),
            };
            assert!(!reader.visit_clips(cam, scan, || true, |_| {})?);
        }
        Ok(())
    }

    #[test]
    fn numeric_imports_require_text_before_open() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.recordings = Some(dir.path().to_owned());
        cfg.archive_db = Some(dir.path().join("index.db"));
        let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
        db.execute_batch(
            "CREATE TABLE recordings(camera NUMERIC,path,start_time,end_time);
             INSERT INTO recordings VALUES (1,'one.mp4',0,10);
             CREATE TABLE event(id,camera,label,start_time,end_time);
             INSERT INTO event VALUES ('event','01','motion',0,10);",
        )?;
        let path = dir.path().join("one.mp4");
        fs::write(&path, b"first")?;
        // Count SQL candidates before opening media. A missing or
        // unreadable file must not mask a match under numeric affinity.
        for id in ["01", "1"] {
            cfg.camera[0].id = id.into();
            let cam = &cfg.camera[0];
            let local = Archive::imported_reader(&cfg)?;
            let web = Archive::camera_events(&cfg, false, 0, 10)?;
            for reader in [&local, &web] {
                let scan = ClipScan {
                    range: 0.0..10.0,
                    grouped: false,
                    motion: false,
                    max_rows: Some(0),
                };
                assert!(!reader.visit_clips(cam, scan, || true, |_| {})?);
                assert!(reader.verified_clip_at(cam, 5., || true)?.is_none());
                assert!(reader.sample_file(cam).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn imported_membership_rejects_a_numeric_replacement() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.recordings = Some(dir.path().to_owned());
        cfg.archive_db = Some(dir.path().join("index.db"));
        cfg.camera[0].id = "01".into();
        let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
        db.execute_batch(
            "CREATE TABLE recordings(camera TEXT,path,start_time,end_time);
             INSERT INTO recordings VALUES ('01','one.mp4',0,10);",
        )?;
        let path = dir.path().join("one.mp4");
        fs::write(&path, b"first")?;
        let mut reader = Archive::imported_reader(&cfg)?;
        let mut clip = Clip {
            identity: path.metadata()?,
            path,
            start: 0.,
            end: 10.,
            journal: None,
            stamp: PlaybackStamp::Legacy,
            trigger_ms: Box::default(),
            indexed: Some((false, "01".into(), "one.mp4".into())),
            imported_rowid: Some(1),
            exact_camera: false,
            exact_index: false,
        };
        let member = |reader: &Archive, clip: &Clip| {
            reader.recording_member("01", "one.mp4", clip, export::Check::Open)
        };
        assert!(member(&reader, &clip)?);
        db.execute_batch(
            "DROP TABLE recordings;
             CREATE TABLE recordings(camera NUMERIC,path,start_time,end_time);
             INSERT INTO recordings VALUES (1,'one.mp4',0,10);",
        )?;
        assert!(!member(&reader, &clip)?);
        clip.imported_rowid = None;
        assert!(!member(&reader, &clip)?);
        reader.prepare_export(&[clip.clone(), clip.clone()], || false)?;
        assert!(!member(&reader, &clip)?);
        Ok(())
    }

    #[test]
    fn incident_import_resolves_camera_ownership_before_selection() -> Result<()> {
        for kind in ["TABLE", "VIEW"] {
            let dir = tempfile::tempdir()?;
            let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
            cfg.recordings = Some(dir.path().to_owned());
            cfg.archive_db = Some(dir.path().join("index.db"));
            let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
            db.execute_batch(
                "CREATE TABLE recordings(camera TEXT COLLATE NOCASE,path,start_time,end_time);
                 INSERT INTO recordings VALUES('GATE','one.mp4',1,2),('gate','two.mp4',2,3),('Gate','three.mp4',3,4)"
            )?;
            if kind == "VIEW" {
                db.execute_batch(
                    "ALTER TABLE recordings RENAME TO originals;
                                  CREATE VIEW recordings AS SELECT * FROM originals;",
                )?;
            }
            for name in ["one.mp4", "two.mp4", "three.mp4"] {
                fs::write(dir.path().join(name), b"sample")?;
            }
            let scan = |archive: &Archive, camera: &Camera| -> Result<Vec<Clip>> {
                let mut found = vec![];
                archive.visit_recordings(camera, 0.0..5., || true, |clip| found.push(clip))?;
                Ok(found)
            };
            let only = Archive::imported_reader(&cfg)?;
            assert_eq!(scan(&only, &cfg.camera[0])?.len(), 3);
            cfg.camera.push(Camera {
                id: "GATE".into(),
                ..cfg.camera[0].clone()
            });
            let mut both = Archive::imported_reader(&cfg)?;
            let ambiguous = scan(&only, &cfg.camera[0])?;
            both.prepare_export(&ambiguous, || false)?;
            assert!(both.open_clip(&ambiguous[0]).is_err());
            let mut clips = scan(&both, &cfg.camera[0])?;
            assert_eq!(clips.len(), 1);
            assert_eq!(clips[0].start, 2.);
            clips.extend(scan(&both, cfg.camera.last().unwrap())?);
            assert_eq!(clips.len(), 2);
            assert_eq!(clips[1].start, 1.);
            both.prepare_export(&clips, || false)?;
            both.open_clip(&clips[0])?;
            both.open_clip(&clips[1])?;
            let table = if kind == "TABLE" {
                "recordings"
            } else {
                "originals"
            };
            db.execute(
                &format!("UPDATE {table} SET camera='GATE' WHERE path='two.mp4'"),
                [],
            )?;
            assert!(both.open_clip(&clips[0]).is_err());
            assert!(both.recheck_publication(&clips[0]).is_err());
            both.recheck_publication(&clips[1])?;
        }
        Ok(())
    }

    #[test]
    fn incident_batch_does_not_expand_case_equivalent_path_pairs() -> Result<()> {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        for collation in ["BINARY", "NOCASE"] {
            let dir = tempfile::tempdir()?;
            let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
            cfg.recordings = Some(dir.path().to_owned());
            cfg.archive_db = Some(dir.path().join("index.db"));
            let mut db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
            db.execute_batch(&format!("CREATE TABLE originals(camera TEXT,path TEXT COLLATE {collation},start_time,end_time);
                CREATE VIEW recordings AS SELECT * FROM originals;"))?;
            let tx = db.transaction()?;
            let mut paths = Vec::new();
            for i in 0..1024 {
                let path: String = (0..10)
                    .map(|b| if i & (1 << b) == 0 { 'a' } else { 'A' })
                    .collect();
                tx.execute("INSERT INTO originals VALUES('gate',?1,1,2)", [&path])?;
                paths.push(path);
            }
            tx.execute("INSERT INTO originals VALUES('gate','last.mp4',1,2)", [])?;
            tx.commit()?;
            fs::write(dir.path().join("last.mp4"), b"sample")?;
            let mut reader = Archive::imported_reader(&cfg)?;
            let mut clips = vec![];
            reader.visit_recordings(&cfg.camera[0], 0.0..3., || true, |clip| clips.push(clip))?;
            assert_eq!(clips.len(), 1);
            for path in paths {
                let mut clip = clips[0].clone();
                clip.indexed.as_mut().unwrap().2 = path;
                clips.push(clip);
            }
            reader.prepare_export(&clips, || false)?;
            let ticks = Arc::new(AtomicUsize::new(0));
            let work = ticks.clone();
            reader.db.progress_handler(
                1024,
                Some(move || work.fetch_add(1, Ordering::Relaxed) > 500),
            )?;
            reader.open_clip(&clips[0])?;
            // Only the last.mp4 fixture is on disk. The final query must
            // verify all 1,025 prepared keys without expanding near matches.
            reader.recheck_export(&clips[..1], || true)?;
            eprintln!(
                "{collation} membership ticks {}",
                ticks.load(Ordering::Relaxed)
            );
            // Ordinary tables can also reuse membership across opens.
            db.execute_batch(&format!(
                "DROP VIEW recordings;
                 CREATE TABLE recordings(camera TEXT,path TEXT COLLATE {collation},
                                         start_time,end_time,_rowid_);
                 INSERT INTO recordings SELECT *,NULL FROM originals;"
            ))?;
            for clip in &clips {
                let (_, camera, path) = clip.indexed.as_ref().unwrap();
                assert!(reader.recording_member(camera, path, clip, export::Check::Open)?);
            }
        }
        Ok(())
    }

    #[test]
    fn incident_view_batches_membership_and_rechecks_after_a_catalog_change() -> Result<()> {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.recordings = Some(dir.path().to_owned());
        cfg.archive_db = Some(dir.path().join("index.db"));
        let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
        db.execute_batch(
            "CREATE TABLE originals(camera TEXT COLLATE NOCASE,path TEXT COLLATE RTRIM,start_time,end_time);
             CREATE VIEW recordings AS SELECT * FROM originals;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<8192)
             INSERT INTO originals SELECT 'other','unused',i,i+1 FROM n;",
        )?;
        for i in 0..48 {
            let file = format!("clip-{i}.mp4");
            fs::write(dir.path().join(&file), b"sample")?;
            let camera = if i % 2 == 0 { "GATE" } else { "gate" };
            db.execute(
                "INSERT INTO originals VALUES(?3,?1,?2,?2+1)",
                (file, i, camera),
            )?;
        }
        let mut reader = Archive::imported_reader(&cfg)?;
        let mut clips = Vec::new();
        reader.visit_recordings(&cfg.camera[0], 0.0..48., || true, |c| clips.push(c))?;
        assert_eq!(clips.len(), 48);
        reader.prepare_export(&clips, || false)?;
        let ticks = Arc::new(AtomicUsize::new(0));
        let counter = ticks.clone();
        reader.db.progress_handler(
            1024,
            Some(move || {
                counter.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )?;
        // A view needs a fresh check for every open, even without a commit.
        // Its final membership check can still cover all keys at once.
        for clip in &clips {
            reader.open_clip(clip)?;
        }
        let work = ticks.load(Ordering::Relaxed);
        eprintln!("48 view opens required {work} SQLite progress ticks");
        ticks.store(0, Ordering::Relaxed);
        reader.recheck_export(&clips, || true)?;
        let work = ticks.load(Ordering::Relaxed);
        eprintln!("48 final view checks required {work} SQLite progress ticks");
        assert!(
            work < 180,
            "Repeated final view scans, {work} progress ticks"
        );
        for clip in &clips {
            reader.recheck_publication(clip)?;
        }
        db.execute_batch("INSERT INTO originals VALUES('other','unrelated',5,7)")?;
        reader.recheck_publication(&clips[0])?;
        db.execute_batch("UPDATE originals SET path='clip-1.mp4 ' WHERE path='clip-1.mp4'")?;
        reader.recheck_publication(&clips[1])?;
        db.execute_batch("UPDATE originals SET end_time=1.25 WHERE path='clip-0.mp4'")?;
        assert!(reader.recheck_publication(&clips[0]).is_err());

        // The same selection on a shadowed-rowid table can still reuse a
        // single membership scan for opens and checks, until a real commit.
        db.execute_batch(
            "UPDATE originals SET end_time=1 WHERE path='clip-0.mp4';
             DROP VIEW recordings;
             CREATE TABLE recordings(camera TEXT COLLATE NOCASE,path TEXT COLLATE RTRIM,
                                     start_time,end_time,_rowid_ TEXT);
             INSERT INTO recordings SELECT *,NULL FROM originals;",
        )?;
        ticks.store(0, Ordering::Relaxed);
        for clip in &clips {
            reader.open_clip(clip)?;
        }
        let work = ticks.load(Ordering::Relaxed);
        eprintln!("48 table opens required {work} SQLite progress ticks");
        assert!(work < 180, "Table opens used {work} progress ticks");
        ticks.store(0, Ordering::Relaxed);
        for clip in &clips {
            reader.recheck_publication(clip)?;
        }
        let work = ticks.load(Ordering::Relaxed);
        assert!(work < 180, "Table final checks used {work} progress ticks");
        db.execute_batch("DELETE FROM recordings WHERE path='clip-0.mp4'")?;
        assert!(reader.recheck_publication(&clips[0]).is_err());
        Ok(())
    }

    #[test]
    fn imported_incident_supports_non_rowid_sources_and_shadowed_keys() -> Result<()> {
        for (schema, source) in [
            ("CREATE TABLE data(camera,path,start_time,end_time);
              CREATE VIEW recordings AS SELECT * FROM data", "data"),
            ("CREATE TABLE recordings(camera,path PRIMARY KEY,start_time,end_time) WITHOUT ROWID", "recordings"),
            ("CREATE TABLE recordings(camera,path,start_time,end_time,_RoWiD_ TEXT DEFAULT 'abc')", "recordings"),
            ("CREATE TABLE recordings(camera,path,start_time,end_time,_rowid_ AS (path))", "recordings"),
        ] {
            let dir = tempfile::tempdir()?;
            let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
            cfg.recordings = Some(dir.path().to_owned());
            cfg.archive_db = Some(dir.path().join("index.db"));
            let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
            db.execute_batch(&format!("{schema};
                INSERT INTO {source}(camera,path,start_time,end_time) VALUES('gate','clip.mp4',0,1);"))?;
            fs::write(dir.path().join("clip.mp4"), b"sample")?;
            let archive = Archive::imported_reader(&cfg)?;
            let mut clips = Vec::new();
            archive.visit_recordings(&cfg.camera[0], 0.0..1., || true, |c| clips.push(c))?;
            assert_eq!(clips.len(), 1);
            assert_eq!(clips[0].imported_rowid, None);
            archive.open_clip(&clips[0])?;
            db.execute(&format!("DELETE FROM {source}"), [])?;
            assert!(archive.recheck_publication(&clips[0]).is_err());
        }
        Ok(())
    }

    #[test]
    fn incident_coverage_skips_unreadable_files_but_rechecks_selected_files() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(dir.path().to_owned());
        cfg.recordings = cfg.store.clone();
        cfg.archive_db = Some(dir.path().join("index.db"));
        let db = Connection::open(dir.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES ('gate','hidden.mp4',1,2),('gate','ok.mp4',2,3);",
        )?;
        let hidden = dir.path().join("hidden.mp4");
        let visible = dir.path().join("ok.mp4");
        fs::write(&hidden, "hidden")?;
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000))?;
        // A privileged test runner may be able to read mode-000 files.
        let privileged = File::open(&hidden).is_ok();
        for archive in [
            Archive::motion_reader(&cfg)?,
            Archive::imported_reader(&cfg)?,
        ] {
            fs::write(&visible, "ok")?;
            let mut clips = Vec::new();
            archive.visit_recordings(&cfg.camera[0], 1.0..3., || true, |clip| clips.push(clip))?;
            assert_eq!(clips.len(), 1 + usize::from(privileged));
            let clip = clips.last().unwrap();
            assert_eq!(clip.path, visible);
            archive.open_clip(clip)?;
            fs::write(&visible, "replacement")?;
            assert!(archive.open_clip(clip).is_err());
        }
        Ok(())
    }

    #[test]
    fn motion_scope_requires_exact_paths_and_source_on_restored_catalogs() -> Result<()> {
        for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
            check_restored_origins(encoding)?;
        }
        Ok(())
    }

    fn check_restored_origins(encoding: &str) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        let cam = &cfg.camera[0];
        let db = Connection::open(temp.path().join("index.db"))?;
        db.pragma_update(None, "encoding", encoding)?;
        db.execute_batch(
            "CREATE TABLE motion_clips(path TEXT COLLATE NOCASE PRIMARY KEY,camera TEXT COLLATE NOCASE,start_time,end_time,
                bytes,inode,modified,state);
             CREATE TABLE recordings(path TEXT COLLATE NOCASE PRIMARY KEY,camera TEXT COLLATE NOCASE,start_time,end_time);
             CREATE TABLE motion_origins(path TEXT COLLATE NOCASE PRIMARY KEY,source TEXT COLLATE NOCASE);"
        )?;
        let path = temp.path().join("clip.mp4");
        fs::write(&path, b"clip")?;
        let identity = path.metadata()?;
        let key = MotionKey {
            path: "clip.mp4".into(),
            camera: cam.id.clone(),
            source: Some(stream_identity(cam)),
        };
        db.execute(
            "INSERT INTO motion_clips VALUES(?1,?2,1.,2.,4,?3,?4,1)",
            (
                &key.path,
                &key.camera,
                identity.ino(),
                format!("{}-{}", identity.mtime(), identity.mtime_nsec()),
            ),
        )?;
        db.execute(
            "INSERT INTO recordings VALUES(?1,?2,1.,2.)",
            (&key.path, &key.camera),
        )?;
        db.execute(
            "INSERT INTO motion_origins VALUES(?1,?2)",
            (&key.path, &key.source),
        )?;
        let clip = Clip {
            path,
            start: 1.,
            end: 2.,
            identity,
            journal: Some(key),
            stamp: PlaybackStamp::Legacy,
            trigger_ms: Box::default(),
            indexed: None,
            imported_rowid: None,
            exact_camera: false,
            exact_index: true,
        };
        let check = || -> Result<_> {
            let web = Archive::camera_events(&cfg, true, 0, 50)?;
            // Use the index-only lookahead to check eligibility before opening media.
            let candidate = |reader: &Archive| {
                reader.visit_clips(
                    cam,
                    ClipScan {
                        range: 1.0..2.0,
                        grouped: false,
                        motion: true,
                        max_rows: Some(0),
                    },
                    || true,
                    |_| {},
                )
            };
            Ok((
                web.events.len(),
                candidate(&web)?,
                web.check_publication(&clip, &clip.identity, export::Check::Open)
                    .is_ok(),
                candidate(&Archive::motion_reader(&cfg)?)?,
            ))
        };
        assert_eq!(check()?, (1, true, true, true));
        // An orphaned binding can still claim the same file for another
        // stream, even when only one journal entry survived restoration.
        db.execute_batch("INSERT INTO motion_origins VALUES('./clip.mp4','another stream')")?;
        assert_eq!(check()?, (0, false, false, true), "{encoding}");
        db.execute_batch(
            "UPDATE motion_origins SET path=CAST('./clip.mp4' AS BLOB) WHERE source='another stream'",
        )?;
        assert_eq!(check()?, (0, false, false, true), "{encoding}");
        db.execute(
            "UPDATE motion_origins SET path=?1 WHERE source='another stream'",
            [clip.path.to_str().unwrap()],
        )?;
        assert_eq!(check()?, (0, false, false, true), "{encoding}");
        db.execute_batch("DELETE FROM motion_origins WHERE source='another stream'")?;
        assert_eq!(check()?, (1, true, true, true));
        // A restored second publication can match all file metadata
        // while assigning the same footage to a different camera.
        db.execute_batch(
            "INSERT INTO motion_clips SELECT './clip.mp4','other',start_time,end_time,
                bytes,inode,modified,1 FROM motion_clips;
             INSERT INTO recordings VALUES('./clip.mp4','other',1.,2.);
             INSERT INTO motion_origins VALUES('./clip.mp4','another stream');",
        )?;
        assert_eq!(check()?, (0, false, false, true), "{encoding}");
        db.execute(
            "UPDATE motion_clips SET path=?1 WHERE camera='other'",
            [clip.path.to_str().unwrap()],
        )?;
        assert_eq!(check()?, (0, false, false, true), "{encoding}");
        db.execute_batch(
            "DELETE FROM motion_clips WHERE camera='other';
             DELETE FROM recordings WHERE path='./clip.mp4';
             DELETE FROM motion_origins WHERE path='./clip.mp4';",
        )?;
        assert_eq!(check()?, (1, true, true, true));
        for (change, desktop) in [
            ("UPDATE recordings SET camera=upper(camera)", false),
            ("UPDATE motion_clips SET camera=upper(camera)", false),
            ("UPDATE recordings SET camera=upper(camera); UPDATE motion_clips SET camera=upper(camera)", false),
            ("UPDATE recordings SET path=upper(path)", false),
            ("UPDATE motion_clips SET path=upper(path)", false),
            ("UPDATE motion_origins SET path=upper(path)", true),
            ("UPDATE motion_origins SET source=upper(source)", true),
        ] {
            db.execute_batch(change)?;
            assert_eq!(check()?, (0, false, false, desktop), "{change}");
            db.execute_batch(
                "UPDATE recordings SET path=lower(path), camera=lower(camera);
                 UPDATE motion_clips SET path=lower(path), camera=lower(camera);
                 UPDATE motion_origins SET path=lower(path), source=lower(source);",
            )?;
        }
        db.execute_batch(
            "ALTER TABLE motion_origins RENAME TO original;
             CREATE TABLE motion_origins AS SELECT * FROM original;
             INSERT INTO motion_origins VALUES('clip.mp4','another stream');",
        )?;
        assert_eq!(check()?, (0, false, false, true));
        db.execute_batch(
            "UPDATE motion_origins SET path=CAST(path AS BLOB) WHERE source='another stream';",
        )?;
        assert_eq!(check()?, (0, false, false, true));
        db.execute(
            "UPDATE motion_origins SET path=?1 WHERE source='another stream'",
            [b"clip.mp4".as_slice()],
        )?;
        assert_eq!(check()?, (0, false, false, true), "{encoding}");
        db.execute(
            "UPDATE motion_origins SET path=?1 WHERE source='another stream'",
            [b"other.mp4".as_slice()],
        )?;
        assert_eq!(check()?, (1, true, true, true), "{encoding}");
        db.execute_batch("DELETE FROM motion_origins WHERE typeof(path)='blob'")?;
        assert_eq!(check()?, (1, true, true, true));
        // A pending journal entry can conflict with a published clip even
        // when the single origin still matches. Exercise a restored table
        // without its unique key, keeping the journal's original collation.
        db.execute_batch(
            "ALTER TABLE motion_clips RENAME TO original_clips;
             CREATE TABLE motion_clips(path TEXT COLLATE NOCASE,camera,start_time,end_time,
                bytes,inode,modified,state);
             INSERT INTO motion_clips SELECT * FROM original_clips;
             INSERT INTO motion_clips(path,state) VALUES('clip.mp4',2);",
        )?;
        assert_eq!(check()?, (0, false, false, true), "{encoding}");
        for expression in ["upper(path)", "CAST('clip.mp4' AS BLOB)"] {
            db.execute_batch(&format!(
                "UPDATE motion_clips SET path={expression} WHERE state=2"
            ))?;
            assert_eq!(check()?, (0, false, false, true), "{encoding} {expression}");
        }
        db.execute(
            "UPDATE motion_clips SET path=?1 WHERE state=2",
            [b"clip.mp4".as_slice()],
        )?;
        assert_eq!(check()?, (0, false, false, true), "{encoding}");
        for alias in ["sub/../clip.mp4", "/media/frigate/recordings/clip.mp4"] {
            db.execute("UPDATE motion_clips SET path=?1 WHERE state=2", [alias])?;
            assert_eq!(check()?, (0, false, false, true), "{encoding} {alias}");
            db.execute(
                "UPDATE motion_clips SET path=?1 WHERE state=2",
                [alias.as_bytes()],
            )?;
            assert_eq!(check()?, (0, false, false, true), "{encoding} {alias}");
        }
        db.execute_batch("UPDATE motion_clips SET path='other.mp4' WHERE state=2")?;
        assert_eq!(check()?, (1, true, true, true));
        // A restored catalog can retain a published row alongside a dispute.
        // Exclude it from the scoped list and candidate budget as well as reopen.
        db.execute_batch(
            "CREATE TABLE Motion_Disputes(path TEXT COLLATE NOCASE PRIMARY KEY);
             INSERT INTO motion_disputes VALUES('clip.mp4');",
        )?;
        assert_eq!(check()?, (0, false, false, true), "{encoding}");
        for expression in ["upper(path)", "CAST('clip.mp4' AS BLOB)"] {
            db.execute_batch(&format!("UPDATE motion_disputes SET path={expression}"))?;
            assert_eq!(check()?, (0, false, false, true), "{encoding} {expression}");
        }
        db.execute(
            "UPDATE motion_disputes SET path=?1",
            [b"clip.mp4".as_slice()],
        )?;
        assert_eq!(check()?, (0, false, false, true), "{encoding}");
        for alias in [
            "/media/frigate/recordings/clip.mp4",
            "./clip.mp4",
            "sub/../clip.mp4",
            clip.path.to_str().unwrap(),
        ] {
            db.execute("UPDATE motion_disputes SET path=?1", [alias])?;
            assert_eq!(check()?, (0, false, false, true), "{encoding} {alias}");
            db.execute_batch("UPDATE motion_disputes SET path=CAST(path AS BLOB)")?;
            assert_eq!(check()?, (0, false, false, true), "{encoding} {alias}");
            db.execute("UPDATE motion_disputes SET path=?1", [alias.as_bytes()])?;
            assert_eq!(check()?, (0, false, false, true), "{encoding} {alias}");
        }
        db.execute_batch("UPDATE motion_disputes SET path='/other/clip.mp4'")?;
        assert_eq!(check()?, (1, true, true, true));
        db.execute_batch("UPDATE motion_disputes SET path='other.mp4'")?;
        assert_eq!(check()?, (1, true, true, true));
        Ok(())
    }

    #[test]
    fn web_motion_binds_each_camera_and_source_before_grouping_and_on_reopen() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        let gate = &cfg.camera[0];
        let mut changed = cfg.clone();
        changed.camera[0].url.push_str("?replacement");
        let replacement = &changed.camera[0];
        assert_eq!(
            stream_identity(gate),
            "e23bd7164c8d2a24c54c62b9d8d38d985f7ca658d083104095d06cce05af4530"
        );
        let db = Connection::open(temp.path().join("index.db"))?;
        db.execute_batch(&format!(
            "CREATE TABLE motion_clips(path TEXT PRIMARY KEY,camera TEXT,start_time REAL,end_time REAL,
                bytes INTEGER,inode INTEGER,modified TEXT,state INTEGER);
             CREATE TABLE recordings(camera TEXT,path TEXT PRIMARY KEY,start_time REAL,end_time REAL,bytes);
             CREATE VIEW motion_events AS {};",
            motion_events_sql(false)
        ))?;
        for (name, camera, start) in [
            ("first.mp4", gate, 100),
            ("legacy.mp4", gate, 110),
            ("second.mp4", gate, 120),
            ("other.mp4", replacement, 100),
            ("garage.mp4", &cfg.camera[1], 100),
        ] {
            let path = temp.path().join(name);
            fs::write(&path, name)?;
            let info = path.metadata()?;
            let stamp = format!("{}-{}", info.mtime(), info.mtime_nsec());
            db.execute(
                "INSERT INTO motion_clips VALUES(?1,?2,?3,?3+10,?4,?5,?6,1)",
                (name, &camera.id, start, info.len(), info.ino(), stamp),
            )?;
        }
        db.execute_batch(
            "INSERT INTO recordings SELECT camera,path,start_time,end_time,bytes FROM motion_clips",
        )?;
        let catalog = |cfg: &Config| Archive::camera_events(cfg, true, 0, 50);
        // A pre-migration database and clips without a binding remain desktop-only.
        assert!(catalog(&cfg)?.events.is_empty());
        db.execute_batch(MARKED_ORIGINS)?;
        assert!(catalog(&cfg)?.events.is_empty());
        for (name, camera) in [
            ("first.mp4", gate),
            ("second.mp4", gate),
            ("other.mp4", replacement),
            ("garage.mp4", &cfg.camera[1]),
        ] {
            db.execute(
                "INSERT INTO motion_origins(path,source) VALUES(?1,?2)",
                (name, stream_identity(camera)),
            )?;
        }
        db.execute_batch(
            "UPDATE motion_origins SET kestrel_trigger_ms=X'64000000E8030000' WHERE path='first.mp4';
             UPDATE motion_origins SET kestrel_trigger_ms=X'FFFFFFFF' WHERE path='second.mp4';"
        )?;
        let desktop = Archive::motion(&cfg)?;
        let local = desktop.clips(gate, 100, 130)?;
        let times: Vec<_> = local.iter().flat_map(Clip::motion_times).collect();
        assert_eq!(times, [100.1, 101.]);
        assert_eq!(local.len(), 4);
        let mut incident = Vec::new();
        desktop.visit_recordings(gate, 100.0..130., || true, |c| incident.push(c))?;
        assert_eq!(incident.len(), local.len());
        for (original, exported) in local.iter().zip(incident) {
            assert!(exported.same_recording(original));
            assert!(exported.motion_times().next().is_none());
        }
        for clip in &local {
            let (_, matched) = desktop.open_for_replay(clip, gate)?;
            assert_eq!(
                matched,
                clip.path.ends_with("first.mp4") || clip.path.ends_with("second.mp4")
            );
            assert!(!desktop.open_for_replay(clip, &cfg.camera[1])?.1);
            assert_eq!(
                desktop.open_for_replay(clip, replacement)?.1,
                clip.path.ends_with("other.mp4")
            );
        }
        let web = catalog(&cfg)?;
        assert!(web.open_for_replay(&local[0], gate).is_err());
        let bounds = web
            .events
            .iter()
            .map(|e| (e.start, e.end))
            .collect::<Vec<_>>();
        assert_eq!(bounds, [(120, 130), (100, 110)]);
        let visible = web.event_tail(gate, &web.events[1], 3600)?;
        assert_eq!(visible.len(), 1);
        let clip = &visible[0];
        assert_eq!(clip.motion_times().count(), 0);
        assert!(desktop
            .marked_page_clips(gate, 0, None, 512, || true)
            .is_err());
        assert!(web
            .marked_page_clips(replacement, 0, None, 512, || true)
            .is_err());
        assert!(web
            .page_clips(gate, 0, None, 512, || true)?
            .iter()
            .all(|(_, clip)| clip.motion_times().next().is_none()));
        db.execute_batch(
            "UPDATE motion_origins SET kestrel_trigger_ms=X'B80B0000'
                          WHERE path IN ('other.mp4','garage.mp4')",
        )?;
        let marked = web.marked_page_clips(gate, 0, None, 512, || true)?;
        assert_eq!(marked.len(), 2);
        assert_eq!(
            marked
                .iter()
                .flat_map(|(_, c)| c.motion_times())
                .collect::<Vec<_>>(),
            [100.1, 101.]
        );
        assert_eq!(io::read_to_string(web.open_clip(clip)?)?, "first.mp4");
        assert!(web.open_clip(&local[0]).is_err());
        assert!(web.clips(replacement, 100, 130).is_err());
        let other = catalog(&changed)?;
        assert_eq!(other.events.len(), 1);
        let other_clips = other.clips(replacement, 100, 130)?;
        assert_eq!(other_clips.len(), 1);
        assert_eq!(
            io::read_to_string(other.open_clip(&other_clips[0])?)?,
            "other.mp4"
        );
        assert!(Archive::stream_reader(&changed, 0)?
            .open_clip(clip)
            .is_err());
        assert!(Archive::stream_reader(&cfg, 1)?.open_clip(clip).is_err());
        let reader = Archive::stream_reader(&cfg, 0)?;
        assert!(reader.open_clip(clip).is_ok());
        let found = reader.clip_at(gate, 100.25, || true)?.unwrap();
        assert_eq!(found.motion_times().count(), 0);
        assert_eq!(io::read_to_string(reader.open_clip(&found)?)?, "first.mp4");
        assert!(reader.clip_at(gate, 110., || true)?.is_none());
        assert!(reader.clip_at(replacement, 100., || true).is_err());
        // A legacy journal has no digest. A handle issued before an in-place
        // rewrite must fail even when the writer restores its mtime.
        let path = temp.path().join("first.mp4");
        let modified = path.metadata()?.modified()?;
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&path, "other.mp4")?;
        File::open(path)?.set_modified(modified)?;
        assert!(reader.open_clip(&found).is_err());
        assert!(web
            .follow_page_clips(gate, 0, Moment::new(100).unwrap(), 512, &found, || true)?
            .is_empty());
        let found = reader.clip_at(gate, 100.25, || true)?.unwrap();
        assert!(reader.open_clip(&found).is_ok());
        db.execute(
            "UPDATE motion_origins SET source=?1 WHERE path='first.mp4'",
            [stream_identity(replacement)],
        )?;
        assert!(reader.open_clip(&found).is_err());
        assert!(web
            .marked_page_clips(gate, 0, None, 512, || true)?
            .iter()
            .all(|(_, clip)| clip.motion_times().next().is_none()));
        assert!(reader.clip_at(gate, 100.25, || true)?.is_none());
        assert!(reader.open_clip(clip).is_err());
        assert!(web.clips(gate, 100, 110)?.is_empty());
        assert_eq!(catalog(&cfg)?.events.len(), 1);
        db.execute_batch(
            "DELETE FROM motion_origins WHERE path='other.mp4';
                          UPDATE motion_clips SET state=2 WHERE path='second.mp4'",
        )?;
        assert!(other.open_clip(&other_clips[0]).is_err());
        assert!(catalog(&cfg)?.events.is_empty());
        Ok(())
    }

    #[test]
    fn bounded_motion_window_keeps_verified_rows_and_honors_cancellation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        let cam = &cfg.camera[0];
        let db = Connection::open(temp.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE motion_clips(path TEXT PRIMARY KEY,camera,start_time,end_time,bytes,inode,modified,state);
             WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<512)
             INSERT INTO motion_clips SELECT i||'.mp4','gate',100+i,101+i,4,1,'0-0',1 FROM n;
             CREATE TABLE recordings AS SELECT camera,path,start_time,end_time FROM motion_clips;",
        )?;
        for name in ["0.mp4", "512.mp4"] {
            let path = temp.path().join(name);
            fs::write(&path, b"data")?;
            let info = path.metadata()?;
            db.execute(
                "UPDATE motion_clips SET inode=?1,modified=?2 WHERE path=?3",
                (info.ino(), seal::create(&File::open(&path)?, &info)?, name),
            )?;
        }
        let mut archive = Archive::motion(&cfg)?;
        let read = |archive: &Archive| archive.initial_motion_window(cam, &archive.events[0]);
        let clips = read(&archive)?;
        assert_eq!(clips.len(), 1);
        assert_eq!(clips[0].start, 100.);
        assert!(archive.desktop_read(|| true, read).is_err());
        fs::remove_file(temp.path().join("0.mp4"))?;
        assert!(read(&archive)?.is_empty());
        Ok(())
    }

    #[test]
    fn motion_identity_is_verified_at_lookup_and_when_reopened() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        let db = Connection::open(temp.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path PRIMARY KEY,start_time REAL,end_time REAL,bytes);
             CREATE TABLE motion_clips(path TEXT PRIMARY KEY,camera,start_time REAL,end_time REAL,
                 bytes INTEGER,inode INTEGER,modified TEXT,state INTEGER);
             CREATE VIEW motion_events AS SELECT camera,start_time,end_time FROM motion_clips WHERE state=1;
             INSERT INTO recordings VALUES('gate','continuous.mp4',109.0,119.0,4);"
        )?;
        fs::write(temp.path().join("continuous.mp4"), b"also")?;
        let path = temp.path().join("motion-a.mp4");
        fs::write(&path, b"first")?;
        let meta = path.metadata()?;
        let stamp = format!("{}-{}", meta.mtime(), meta.mtime_nsec());
        db.execute(
            "INSERT INTO motion_clips VALUES(?1,'gate',100.25,110.25,5,?2,?3,1)",
            (path.to_str().unwrap(), meta.ino(), stamp),
        )?;
        db.execute_batch(
            "INSERT INTO recordings SELECT camera,path,start_time,end_time,bytes FROM motion_clips;
             CREATE TEMP TABLE original AS SELECT * FROM motion_clips;",
        )?;
        let motion = Archive::motion(&cfg)?;
        let web = Archive::motion_reader(&cfg)?;
        let footage = Archive::footage(&cfg, true)?;
        let cam = &cfg.camera[0];
        let event = &motion.events[0];
        let lookup = || motion.clips(cam, event.start, event.end);
        let clips = lookup()?;
        // A continuous clip overlapping the same time range belongs only in Recordings.
        assert_eq!(clips.len(), 1);
        assert_eq!(motion.event_tail(cam, event, 3600)?.len(), 1);
        // A time cap cutting across a clip must retain its leading overlap.
        assert_eq!(motion.event_tail(cam, event, 4)?.len(), 1);
        assert_eq!(footage.group(cam, &footage.events[0])?.len(), 2);
        assert_eq!(io::read_to_string(web.open_clip(&clips[0])?)?, "first");
        assert_eq!(io::read_to_string(web.preview(cam, event)?)?, "first");
        db.execute_batch(
            "WITH RECURSIVE extras(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM extras WHERE n<512)
             INSERT INTO recordings SELECT 'gate','other-'||n||'.mp4',100.25,111,4 FROM extras;",
        )?;
        assert_eq!(motion.motion_window(cam, event, 105.)?.len(), 1);
        db.execute_batch("DELETE FROM recordings WHERE path LIKE 'other-%'")?;
        for change in [
            "state=0",
            "state=2",
            "bytes=4",
            "modified='old'",
            "inode=inode+1",
            "camera='garage'",
            "start_time=101",
            "end_time=112",
        ] {
            db.execute_batch(&format!("UPDATE motion_clips SET {change}"))?;
            assert!(lookup()?.is_empty(), "{change}");
            assert!(web.open_clip(&clips[0]).is_err(), "{change}");
            assert!(web.preview(cam, event).is_err(), "{change}");
            assert_eq!(footage.group(cam, &footage.events[0])?.len(), 1);
            db.execute_batch("INSERT OR REPLACE INTO motion_clips SELECT * FROM original")?;
        }
        for change in [
            "DELETE FROM motion_clips",
            "UPDATE recordings SET camera='garage'",
        ] {
            db.execute_batch(change)?;
            assert!(lookup()?.is_empty());
            assert!(web.open_clip(&clips[0]).is_err());
            db.execute_batch(
                "INSERT OR REPLACE INTO motion_clips SELECT * FROM original;
                              UPDATE recordings SET camera='gate'",
            )?;
        }
        // An unrelated file was already present at the first lookup by a new reader.
        fs::rename(&path, temp.path().join("original.mp4"))?;
        fs::write(&path, b"other")?;
        File::open(&path)?.set_modified(meta.modified()?)?;
        let fresh = Archive::motion(&cfg)?;
        assert!(fresh.clips(cam, event.start, event.end)?.is_empty());
        assert!(fresh.preview(cam, event).is_err());
        assert!(web.open_clip(&clips[0]).is_err());
        Ok(())
    }

    #[test]
    fn imported_lookups_follow_only_contained_links_in_the_original_directory() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("recordings");
        fs::create_dir(&root)?;
        fs::write(root.join("first.mp4"), b"first")?;
        fs::write(root.join("second.mp4"), b"wrong")?;
        fs::write(root.join("other.txt"), b"private")?;
        fs::hard_link(root.join("first.mp4"), root.join("backup.mp4"))?;
        symlink("first.mp4", root.join("alias"))?;
        symlink("other.txt", root.join("invalid.mp4"))?;
        symlink(root.join("first.mp4"), root.join("absolute.mp4"))?;
        fs::write(temp.path().join("outside.mp4"), b"outside")?;
        symlink(temp.path().join("outside.mp4"), root.join("outside.mp4"))?;
        symlink(root.join("../outside.mp4"), root.join("up.mp4"))?;
        let index = temp.path().join("import.db");
        Connection::open(&index)?.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
             CREATE TABLE event(id,camera,label,start_time,end_time);
             CREATE TABLE motion_clips(unrelated);
             INSERT INTO recordings VALUES
                 ('gate','/media/frigate/recordings/first.mp4',100,110),
                 ('gate','alias',110,120),
                 ('gate','invalid.mp4',120,130),
                 ('gate','absolute.mp4',130,140),
                 ('gate','outside.mp4',140,150),
                 ('gate','up.mp4',150,160);",
        )?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.recordings = Some(root.clone());
        cfg.archive_db = Some(index);
        let archive = Archive::open(&cfg)?;
        let aliases = archive.clips(&cfg.camera[0], 130, 160)?;
        assert_eq!(aliases.len(), 1);
        assert_eq!(
            io::read_to_string(archive.open_clip(&aliases[0])?)?,
            "first"
        );
        fs::remove_file(root.join("absolute.mp4"))?;
        symlink(root.join("second.mp4"), root.join("absolute.mp4"))?;
        assert!(archive.open_clip(&aliases[0]).is_err());
        fs::rename(&root, temp.path().join("original"))?;
        fs::create_dir(&root)?;
        symlink("second.mp4", root.join("first.mp4"))?;
        fs::write(root.join("second.mp4"), b"wrong")?;
        let clips = archive.clips(&cfg.camera[0], 100, 130)?;
        assert_eq!(clips.len(), 2);
        for clip in clips {
            assert_eq!(io::read_to_string(archive.open_clip(&clip)?)?, "first");
        }
        Ok(())
    }

    #[test]
    fn retained_motion_survives_switching_to_continuous_recording() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("store");
        fs::create_dir(&root)?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(root.clone());
        cfg.motion_only = false;
        let index = root.join("index.db");
        assert!(!Archive::has_motion_index(&cfg)?);
        assert!(!index.exists());
        let db = Connection::open(&index)?;
        db.execute_batch("CREATE TABLE recordings(camera,path,start_time,end_time)")?;
        assert!(!Archive::has_motion_index(&cfg)?);
        db.execute_batch(
            "CREATE VIEW motion_events AS SELECT camera,start_time,end_time FROM recordings;
             INSERT INTO recordings VALUES ('gate','motion-a.mp4',100,110);",
        )?;
        drop(db);
        fs::write(root.join("motion-a.mp4"), "first")?;
        assert!(Archive::has_motion_index(&cfg)?);
        let archive = Archive::motion(&cfg)?;
        assert_eq!(archive.events.len(), 1);
        let clip = &archive.clips(&cfg.camera[0], 100, 110)?[0];
        let pinned = archive.open_clip(clip)?;

        // Replace the entire path between results lookup and playback.
        let original = temp.path().join("original");
        fs::rename(&root, &original)?;
        fs::create_dir(&root)?;
        fs::write(root.join("motion-a.mp4"), "wrong")?;
        assert_eq!(io::read_to_string(archive.open_clip(clip)?)?, "first");
        let fresh = &archive.clips(&cfg.camera[0], 100, 110)?[0];
        assert_eq!(io::read_to_string(archive.open_clip(fresh)?)?, "first");

        // Replacing a single clip under the verified root is also unsafe.
        let path = original.join("motion-a.mp4");
        fs::rename(&path, original.join("retained.mp4"))?;
        fs::write(&path, "wrong")?;
        assert!(archive.open_clip(clip).is_err());
        fs::remove_file(&path)?;
        symlink("retained.mp4", &path)?;
        assert!(archive.open_clip(clip).is_err());
        assert!(archive.clips(&cfg.camera[0], 100, 110)?.is_empty());
        assert_eq!(io::read_to_string(pinned)?, "first");
        Ok(())
    }
    #[test]
    fn wall_fills_without_overlap() {
        for compact in [false, true] {
            let cells = layout(10, compact);
            let mut used = std::collections::HashSet::new();
            assert_eq!(cells.len(), 10);
            for (x, y, w, h) in cells {
                for a in x..x + w {
                    for b in y..y + h {
                        assert!(used.insert((a, b)));
                    }
                }
            }
            assert_eq!(used.len(), if compact { 132 } else { 16 });
        }
    }
    #[test]
    fn no_camera_disappears() {
        for n in 1..=36 {
            assert_eq!(layout(n, false).len(), n);
        }
    }
    #[test]
    fn validate_cameras() {
        let mut c: Config = toml::from_str(
            "[[camera]]\nid='x'\nname='Gate'\nurl='rtsp://device/live'\ncodec='h264'",
        )
        .unwrap();
        assert!(c.validate().is_ok());
        c.camera.push(c.camera[0].clone());
        assert!(c.validate().is_err());
        c.camera.pop();
        c.camera[0].codec = "other".into();
        assert!(c.validate().is_err());
    }
}
