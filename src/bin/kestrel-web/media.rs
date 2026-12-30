//! Opaque, per-camera playback handles. A client never submits a path.
//! Reopen clips through the same verified directory and identity checks as GTK.
use anyhow::{Context, Result};
use axum::{
    body::Body,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use kestrel_wall::model::{
    stream_identity, Archive, Camera, Clip, ClipKey, Config, Event, EventKey, EventPage, Moment,
    PlaybackFile,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    fs::{File, Metadata},
    io::{self, Read, Seek, SeekFrom},
    os::{
        fd::AsRawFd,
        unix::fs::{FileExt, MetadataExt},
    },
    sync::{Arc, Mutex, OnceLock, Weak},
    time::{Duration, Instant},
};
#[path = "media/quota.rs"]
mod quota;
use quota::QUOTA_SIZE;
pub(super) use quota::{Lease, Quota};

const MAX_CLIPS: usize = 512;
const MAX_EVENTS: usize = 50;
const MAX_TABS: usize = 8;
pub(super) const INLINE_ID: usize = 4096;
const SEARCH_EVENTS: usize = 1024;
// More than enough for every possible burst in a 30-second recording.
// Even a pathological page adds less than 400 KiB of integer pairs.
const MAX_INTERVALS: usize = 32;
/// One bounded catalog per active browser session, across all its cameras.
/// Looking up different days in another session cannot evict this page.
#[derive(Default)]
pub struct Catalog {
    salt: OnceLock<[u8; 32]>,
    checksums: kestrel_wall::seal::PlaybackCache,
    handles: Mutex<Handles>,
}

#[derive(Default)]
pub struct Conversions {
    compatible: Mutex<VecDeque<Conversion>>,
    converter: Mutex<()>,
}

#[derive(Clone)]
struct Handle {
    camera: usize,
    clip: Clip,
}

#[derive(Default)]
struct Handles {
    // A tab can inspect several other cameras while paused. Keep these
    // one-clip lookups separate so they never evict either playback page.
    comparisons: VecDeque<(String, Handle)>,
    // A successful page response can still fail the browser's grant
    // recheck. Keep a bounded set of originals through that handoff.
    originals: VecDeque<(String, Handle)>,
    tabs: Vec<History>,
}

#[derive(Default)]
struct History {
    tab: u128,
    current: HashMap<String, Handle>,
    recent: VecDeque<(String, Handle)>,
    // Current and previous displayed pages. An empty turn only advances
    // one edge, leaving both the displayed page and the other edge live.
    cursors: [Vec<Arc<SavedKey>>; 2],
    empty_turns: [Vec<Arc<SavedKey>>; 2],
}

// Imported keys never leave the server. Keep short text in memory,
// spilling larger IDs and labels into anonymous files. Both writing
// and reading run in the bounded archive worker. Preserve the exact bytes
// without their potentially much larger escaped JSON representation.
pub(super) struct SavedKey {
    camera: usize,
    token: String,
    start: f64,
    row: Option<i64>,
    id: Option<SavedText>,
    details: Option<(f64, SavedText)>,
    clip: Option<ClipKey>,
}

enum SavedText {
    Inline(String),
    Large(Arc<Spill>),
}

struct Spill {
    file: File,
    length: usize,
    digest: [u8; 32],
    _slot: tokio::sync::SemaphorePermit<'static>,
}

// Only immutable backing bytes are shared. Tokens, ordering keys and
// authorization stay with the originating tab and session. Weak entries
// release files as soon as the last page or in-flight read drops them.
struct SpillPool {
    slots: tokio::sync::Semaphore,
    files: Mutex<Vec<Weak<Spill>>>,
}

impl SpillPool {
    const fn new(limit: usize) -> Self {
        Self {
            slots: tokio::sync::Semaphore::const_new(limit),
            files: Mutex::new(Vec::new()),
        }
    }

    fn files(&self) -> Result<std::sync::MutexGuard<'_, Vec<Weak<Spill>>>> {
        let mut files = self
            .files
            .lock()
            .map_err(|_| anyhow::anyhow!("Cursor storage unavailable"))?;
        files.retain(|file| file.strong_count() != 0);
        Ok(files)
    }
}

impl SavedText {
    fn save(text: String) -> Result<Self> {
        static POOL: SpillPool = SpillPool::new(128);
        Self::save_with_budget(text, &POOL)
    }

    fn save_with_budget(text: String, pool: &'static SpillPool) -> Result<Self> {
        if text.len() <= INLINE_ID {
            return Ok(Self::Inline(text));
        }
        // Rebuilding an identical boundary must work even when every
        // descriptor is in use. Never hold the shared lock over disk I/O.
        let digest = Sha256::digest(text.as_bytes()).into();
        let existing = pool
            .files()?
            .iter()
            .filter_map(Weak::upgrade)
            .find(|file| file.length == text.len() && file.digest == digest);
        if let Some(file) = existing {
            let saved = Self::Large(file);
            anyhow::ensure!(saved.read()? == text, "Cursor storage changed");
            return Ok(saved);
        }
        let slot = pool
            .slots
            .try_acquire()
            .context("Imported cursor storage is busy")?;
        let file = tempfile::tempfile()?;
        file.write_all_at(text.as_bytes(), 0)?;
        let spill = Arc::new(Spill {
            file,
            length: text.len(),
            digest,
            _slot: slot,
        });
        pool.files()?.push(Arc::downgrade(&spill));
        Ok(Self::Large(spill))
    }

    fn read(&self) -> Result<String> {
        match self {
            Self::Inline(text) => Ok(text.clone()),
            Self::Large(spill) => {
                let mut bytes = vec![0; spill.length];
                spill.file.read_exact_at(&mut bytes, 0)?;
                Ok(String::from_utf8(bytes)?)
            }
        }
    }
}

impl SavedKey {
    fn encode(
        camera: usize,
        imported: bool,
        key: Option<EventKey>,
        saved: &mut Vec<Arc<Self>>,
    ) -> Result<Value> {
        let Some(key) = key else {
            return Ok(Value::Null);
        };
        if !imported && key.clip.is_none() {
            return Ok(serde_json::to_value(key)?);
        }
        let mut random = [0; 32];
        getrandom::fill(&mut random).map_err(|_| anyhow::anyhow!("Cannot initialize cursor"))?;
        let token = format!("{:x}", Sha256::digest(random));
        let boundary = json!({"cursor":token});
        saved.push(Arc::new(Self {
            camera,
            token,
            start: key.start,
            row: key.row,
            clip: key.clip,
            id: key.id.map(SavedText::save).transpose()?,
            details: match key.details {
                Some((end, label)) => Some((end, SavedText::save(label)?)),
                None => None,
            },
        }));
        Ok(boundary)
    }

    pub(super) fn read(&self) -> Result<EventKey> {
        Ok(EventKey {
            start: self.start,
            id: self.id.as_ref().map(SavedText::read).transpose()?,
            details: match &self.details {
                Some((end, label)) => Some((*end, label.read()?)),
                None => None,
            },
            row: self.row,
            clip: self.clip.clone(),
        })
    }
}

impl History {
    // A refresh in this tab can displace one page of in-progress playback.
    // A different tab must never consume that allowance.
    fn publish(&mut self, index: HashMap<String, Handle>) {
        self.recent.retain(|(id, _)| !index.contains_key(id));
        self.recent.extend(
            self.current
                .drain()
                .filter(|(id, _)| !index.contains_key(id)),
        );
        self.recent
            .drain(..self.recent.len().saturating_sub(MAX_CLIPS));
        self.current = index;
    }
}

// Native browser range requests carry no X-Kestrel-Tab header. Resolve
// only within this session, and still require the authorized camera.
impl Handles {
    fn lookup(&self, id: &str) -> Option<&Handle> {
        self.tabs
            .iter()
            .find_map(|tab| tab.current.get(id))
            .or_else(|| {
                self.tabs
                    .iter()
                    .flat_map(|tab| &tab.recent)
                    .chain(&self.comparisons)
                    .chain(&self.originals)
                    .find(|(key, _)| key == id)
                    .map(|(_, entry)| entry)
            })
    }

    fn get(&self, camera: usize, id: &str) -> Option<&Clip> {
        let entry = self.lookup(id)?;
        (entry.camera == camera).then_some(&entry.clip)
    }
}

struct Conversion {
    key: String,
    file: File,
    accessed: Instant,
}

impl Conversions {
    pub fn reap(&self) {
        if let Ok(mut cache) = self.compatible.try_lock() {
            cache.retain(|entry| entry.accessed.elapsed() < Duration::from_secs(90));
        }
    }

    fn key(cam: &Camera, m: &Metadata) -> String {
        format!(
            "{}-{}-{}-{}-{}-{}-{}-{}-{}-{}-{}",
            cam.id,
            stream_identity(cam),
            cam.codec,
            cam.force_square_pixels,
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec()
        )
    }

    pub fn compatible(
        &self,
        cam: &Camera,
        source: PlaybackFile,
        deadline: Instant,
        active: impl Fn() -> bool,
    ) -> Result<Option<File>> {
        // The caller has already verified this session's private handle.
        // Share only an identical source and conversion profile. Never give
        // the decoder a handle that can block on the archive's filesystem.
        let (file, verified) = source.checked_parts()?;
        let key = Self::key(cam, verified);
        if let Some(hit) = self.lookup(&key)? {
            return Ok(Some(hit));
        }
        // Reject a busy miss without reading the source. This is just
        // a probe. The final claim still happens after all archive I/O.
        if self.try_converter()?.is_none() {
            return Ok(None);
        }
        let input = super::compat::snapshot(file, &active)?;
        source.checked_parts()?;
        let waiting = || active() && Instant::now() < deadline;
        self.cached_or_convert(key, waiting, || {
            // The final metadata check can block past cancellation. Only
            // this closure runs under the converter lock on a cache miss.
            anyhow::ensure!(waiting(), "Conversion expired");
            super::compat::convert(&input, cam, deadline, &active)
        })
    }

    fn lookup(&self, key: &str) -> Result<Option<File>> {
        let mut cache = self
            .compatible
            .lock()
            .map_err(|_| anyhow::anyhow!("Unavailable"))?;
        let Some(i) = cache.iter().position(|v| v.key == key) else {
            return Ok(None);
        };
        let mut hit = cache.remove(i).context("Missing entry")?;
        hit.accessed = Instant::now();
        let output = File::open(format!("/proc/self/fd/{}", hit.file.as_raw_fd()))?;
        cache.push_front(hit);
        Ok(Some(output))
    }

    fn try_converter(&self) -> Result<Option<std::sync::MutexGuard<'_, ()>>> {
        match self.converter.try_lock() {
            Ok(guard) => Ok(Some(guard)),
            Err(std::sync::TryLockError::WouldBlock) => Ok(None),
            Err(_) => anyhow::bail!("Conversion unavailable"),
        }
    }

    // A conversion can take seconds. Keep cached seeks and original clips
    // responsive, and leave other readers available for ordinary playback.
    fn cached_or_convert(
        &self,
        key: String,
        waiting: impl FnOnce() -> bool,
        convert: impl FnOnce() -> Result<File>,
    ) -> Result<Option<File>> {
        if let Some(hit) = self.lookup(&key)? {
            return Ok(Some(hit));
        }
        let Some(_guard) = self.try_converter()? else {
            return Ok(None);
        };
        if let Some(hit) = self.lookup(&key)? {
            return Ok(Some(hit));
        }
        let file = convert()?;
        // Reopen instead of sharing offsets between simultaneous range reads.
        let output = File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
        let mut cache = self
            .compatible
            .lock()
            .map_err(|_| anyhow::anyhow!("Unavailable"))?;
        // Even reopening the result or waiting for the cache lock may
        // outlast the request. Do not evict another viewer's useful hit.
        anyhow::ensure!(waiting(), "Conversion expired");
        cache.push_front(Conversion {
            key,
            file,
            accessed: Instant::now(),
        });
        cache.truncate(3);
        Ok(Some(output))
    }
}

enum Turn {
    Older,
    Newer,
}

pub(super) struct Follow {
    pub id: String,
    pub at: f64,
    pub keep: Option<String>,
}

pub(super) struct Page {
    turn: Option<Turn>,
    events: Vec<PendingEvent>,
    older: Value,
    newer: Value,
    pub(super) cursors: Vec<Arc<SavedKey>>,
}

struct PendingEvent {
    identity: Option<[u8; 32]>,
    row: Value,
    clips: Vec<PendingClip>,
}

struct PendingClip {
    fingerprint: [u8; 32],
    row: Value,
    handle: Handle,
}

// File identity is internal. Only the owning session can turn it into a URL.
fn fingerprint(cam: &Camera, clip: &Clip) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(cam.id.as_bytes());
    hash.update(clip.start.to_be_bytes());
    hash.update(clip.end.to_be_bytes());
    let m = clip.metadata();
    hash.update(m.dev().to_be_bytes());
    hash.update(m.ino().to_be_bytes());
    hash.update(m.len().to_be_bytes());
    hash.update(m.mtime().to_be_bytes());
    hash.update(m.mtime_nsec().to_be_bytes());
    hash.update(m.ctime().to_be_bytes());
    hash.update(m.ctime_nsec().to_be_bytes());
    hash.update(clip.path.as_os_str().as_encoded_bytes());
    hash.finalize().into()
}

// Use the archive's full imported ordering key. A camera may reuse an ID
// across starts, and even the same exact start and ID can occur twice.
fn event_fingerprint(event: &Event) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"kestrel-event-v2");
    hash.update(event.camera.to_be_bytes());
    hash.update(event.exact_start.to_be_bytes());
    hash.update(event.exact_end.to_be_bytes());
    hash.update(event.row.unwrap_or(1).to_be_bytes());
    hash.update(event.label.len().to_be_bytes());
    hash.update(event.label.as_bytes());
    hash.update([u8::from(event.id.is_some())]);
    if let Some(id) = &event.id {
        hash.update(id.as_bytes());
    }
    hash.finalize().into()
}

fn session_id(salt: &[u8; 32], fingerprint: &[u8; 32]) -> String {
    let mut hash = Sha256::new();
    hash.update(fingerprint);
    hash.update(salt);
    format!("{:x}", hash.finalize())
}

fn clip_row(clip: &Clip) -> Value {
    json!({"start":clip.start,"end":clip.end})
}

impl Page {
    #[cfg(test)]
    fn build(
        cfg: &Config,
        camera: usize,
        sample: bool,
        page: &EventPage,
        active: &dyn Fn() -> bool,
    ) -> Result<Self> {
        Self::ranked(cfg, camera, sample, page, None, active)
    }

    pub(super) fn ranked(
        cfg: &Config,
        camera: usize,
        sample: bool,
        page: &EventPage,
        target: Option<&Clip>,
        active: &dyn Fn() -> bool,
    ) -> Result<Self> {
        anyhow::ensure!(active(), "Search canceled");
        let cam = cfg.camera.get(camera).context("Missing camera")?;
        let at = page.moment();
        let budget = if at.is_some() {
            SEARCH_EVENTS
        } else {
            MAX_EVENTS
        };
        let follow;
        let lookup = if let (Some(when), Some(target)) = (at, target) {
            follow = EventPage::Near(when.following(target));
            &follow
        } else {
            page
        };
        let mut archive = Archive::camera_event_page(cfg, !sample, camera, budget + 1, lookup)?;
        let mut more = archive.events.len() > budget;
        archive.events.truncate(budget);
        // Rank on the index, then verify in priority order so a dense
        // hour does not require opening every file to build one page.
        let timeline = if let Some(when) = at {
            archive.jump_clips(cam, camera, when, MAX_CLIPS, target, active)?
        } else {
            anyhow::ensure!(target.is_none(), "Missing comparison time");
            archive.timeline_clips(cam, camera, page, MAX_CLIPS, active)?
        };
        let selected = timeline.clips;
        let previous = timeline.previous;
        let mut next = timeline.next;
        more |= next.is_some();
        anyhow::ensure!(
            target.is_some() || at.is_none() || !more || !selected.is_empty(),
            "Too many unavailable recordings in this search"
        );
        let limited = more || selected.len() == MAX_CLIPS || archive.events.len() > MAX_EVENTS;
        // Untimed pages fill in request order. Don't skip an event that
        // wasn't examined because the preceding ones hit the clip limit.
        if at.is_none() && selected.len() == MAX_CLIPS {
            let examined = selected[MAX_CLIPS - 1].0 + 1;
            more |= examined < archive.events.len();
            archive.events.truncate(examined);
        }
        let mut selected = selected.into_iter().peekable();
        let mut events = Vec::new();
        for (i, event) in archive.events.iter().enumerate() {
            let mut clips = Vec::new();
            while let Some((_, mut clip)) = selected.next_if(|(j, _)| *j == i) {
                let mut row = clip_row(&clip);
                let motion = clip.take_motion_intervals(MAX_INTERVALS);
                if !motion.is_empty() {
                    row["motion"] = json!(motion);
                }
                clips.push(PendingClip {
                    fingerprint: fingerprint(cam, &clip),
                    row,
                    handle: Handle { camera, clip },
                });
            }
            if !clips.is_empty() {
                events.push((
                    event,
                    PendingEvent {
                        identity: sample.then(|| event_fingerprint(event)),
                        row: json!({
                            "duration": event.duration,
                            "start": event.start, "end": event.end,
                        }),
                        clips,
                    },
                ));
            }
        }
        // A proximity ranking can omit a playable middle event. When
        // bounded, scan both directions from the same selected event so
        // every omitted start remains reachable, even across overlaps.
        // Following an exact target can also stop at the candidate
        // budget. Keep unvisited events reachable in either direction.
        let limited = limited || (target.is_some() && events.len() < archive.events.len());
        let pivot = events.first().map(|e| e.0);
        // Jump ranks by proximity and Newer scans forwards. Both still
        // display newest first, including ties within one second.
        events.sort_by(|(a, _), (b, _)| a.browse_order(b));
        // Advance over unavailable recordings, even across a whole page.
        let mut first = archive.events.first().map(EventKey::from);
        let mut last = archive.events.last().filter(|_| more).map(EventKey::from);
        if let Some(first) = &mut first {
            first.clip = previous;
        }
        if at.is_none() {
            if let Some(last) = &mut last {
                last.clip = next.take();
            }
        }
        let (older, newer) = match page {
            EventPage::Latest => (last, None),
            EventPage::Older(_) => (last, first),
            EventPage::Newer(_) => (first, last),
            // A Jump into a gap can explicitly browse either side. Never
            // start playback outside the requested half-hour automatically.
            EventPage::Near(at) if limited => {
                let boundary = || pivot.map_or_else(|| EventKey::from(*at), EventKey::from);
                let mut older = boundary();
                // Re-enter a split pivot from its newest edge. Newer
                // remains strict so callers can skip it in either case.
                older.clip = next;
                (Some(older), Some(boundary()))
            }
            EventPage::Near(at) => (
                Some(
                    events
                        .last()
                        .map_or_else(|| EventKey::from(*at), |e| EventKey::from(e.0)),
                ),
                Some(
                    events
                        .first()
                        .map_or_else(|| EventKey::from(*at), |e| EventKey::from(e.0)),
                ),
            ),
        };
        let mut cursors = Vec::new();
        Ok(Self {
            turn: match page {
                EventPage::Older(_) => Some(Turn::Older),
                EventPage::Newer(_) => Some(Turn::Newer),
                _ => None,
            },
            events: events.into_iter().map(|(_, row)| row).collect(),
            older: SavedKey::encode(camera, sample, older, &mut cursors)?,
            newer: SavedKey::encode(camera, sample, newer, &mut cursors)?,
            cursors,
        })
    }
}

impl Catalog {
    fn salt(&self) -> Result<&[u8; 32]> {
        if let Some(salt) = self.salt.get() {
            return Ok(salt);
        }
        let mut salt = [0u8; 32];
        getrandom::fill(&mut salt)
            .map_err(|_| anyhow::anyhow!("Cannot initialize clip handles"))?;
        // Concurrent first requests must use the same winning value. On a
        // random source failure, never publish a predictable fallback.
        Ok(self.salt.get_or_init(|| salt))
    }

    pub(super) fn cursor(
        &self,
        tab: u128,
        camera: usize,
        token: &str,
    ) -> Result<Arc<SavedKey>, StatusCode> {
        let handles = self
            .handles
            .lock()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let history = handles
            .tabs
            .iter()
            .find(|history| history.tab == tab)
            .ok_or(StatusCode::GONE)?;
        history
            .cursors
            .iter()
            .chain(&history.empty_turns)
            .flatten()
            .find(|key| key.camera == camera && key.token == token)
            .cloned()
            .ok_or(StatusCode::GONE)
    }

    pub(super) fn follow_target(
        &self,
        camera: usize,
        id: &str,
        at: f64,
    ) -> Result<Clip, StatusCode> {
        self.handles
            .lock()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            .get(camera, id)
            .filter(|clip| clip.start <= at && at < clip.end)
            .cloned()
            .ok_or(StatusCode::CONFLICT)
    }

    fn publish(&self, tab: u128, page: Page, target: Option<Follow>) -> Result<Value, StatusCode> {
        let salt = self.salt().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let mut index = HashMap::new();
        let mut events = Vec::with_capacity(page.events.len());
        for mut event in page.events {
            let mut clips = Vec::with_capacity(event.clips.len());
            for mut clip in event.clips {
                let id = session_id(salt, &clip.fingerprint);
                clip.row["id"] = Value::String(id.clone());
                index.insert(id, clip.handle);
                clips.push(clip.row);
            }
            event.row["id"] = json!(event.identity.map(|id| session_id(salt, &id)));
            event.row["clips"] = Value::Array(clips);
            events.push(event.row);
        }
        // Following a comparison must not evict the original clip if
        // retention or another writer removed the target in the meantime.
        if let Some(Follow { id, at, .. }) = &target {
            if !index
                .get(id)
                .is_some_and(|handle| handle.clip.start <= *at && *at < handle.clip.end)
            {
                return Err(StatusCode::CONFLICT);
            }
        }
        let mut handles = self
            .handles
            .lock()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        // Commit both changes under the same lock. A canceled lookup, a
        // vanished target or a missing original must leave every tab intact.
        if let Some(id) = target.and_then(|follow| follow.keep) {
            let original = handles.lookup(&id).cloned().ok_or(StatusCode::CONFLICT)?;
            handles.originals.retain(|(other, _)| other != &id);
            handles.originals.push_front((id, original));
            handles.originals.truncate(QUOTA_SIZE);
        }
        // Rotate only the requesting document's clips and cursors. Evict
        // the least recently used tab above the session limit.
        let mut history = handles
            .tabs
            .iter()
            .position(|entry| entry.tab == tab)
            .map(|i| handles.tabs.remove(i))
            .unwrap_or_else(|| History {
                tab,
                ..Default::default()
            });
        if let Some(turn) = page.turn.filter(|_| events.is_empty()) {
            // Keep at most the last response and its query per direction.
            // This is bounded even across arbitrarily many missing pages.
            history.empty_turns[turn as usize] = page.cursors;
        } else {
            history.publish(index);
            history.cursors.rotate_right(1);
            history.cursors[0] = page.cursors;
            history.empty_turns = Default::default();
        }
        handles.tabs.insert(0, history);
        let retired = if handles.tabs.len() > MAX_TABS {
            handles.tabs.pop()
        } else {
            None
        };
        drop(handles);
        drop(retired);
        let mut body = json!({"older":page.older,"newer":page.newer});
        body["events"] = Value::Array(events);
        Ok(body)
    }

    async fn read_before<T: Send + 'static>(
        deadline: Instant,
        build: impl FnOnce(&dyn Fn() -> bool) -> Result<T> + Send + 'static,
    ) -> Result<T, StatusCode> {
        // The blocking task may outlive the request. It never owns the
        // catalog, so a canceled read cannot displace a playing clip.
        let (watch, waiting) = tokio::sync::oneshot::channel::<()>();
        let result = super::open_before(deadline, move || {
            build(&|| !watch.is_closed() && Instant::now() < deadline)
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        })
        .await?;
        drop(waiting);
        Ok(result)
    }

    pub(super) async fn list_before(
        &self,
        tab: u128,
        deadline: Instant,
        build: impl FnOnce(&dyn Fn() -> bool) -> Result<Page> + Send + 'static,
        target: Option<Follow>,
    ) -> Result<Value, StatusCode> {
        let page = Self::read_before(deadline, build).await?;
        self.publish(tab, page, target)
    }

    pub(super) async fn comparison(
        &self,
        cfg: Arc<Config>,
        camera: usize,
        sample: bool,
        at: f64,
        permit: Lease,
    ) -> Result<Value, StatusCode> {
        let anchor = Moment::playhead(at, sample).ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let found = Self::read_before(deadline, move |active| {
            let _permit = permit;
            let cam = cfg.camera.get(camera).context("Missing camera")?;
            let clip = if sample {
                // Imports can have recordings without events. Only compare
                // clips the ordinary timed event page could have returned.
                let mut archive =
                    Archive::imported_comparison_events(&cfg, camera, SEARCH_EVENTS + 1, anchor)?;
                let more = archive.events.len() > SEARCH_EVENTS;
                archive.events.truncate(SEARCH_EVENTS);
                let best = archive.imported_comparison(cam, camera, anchor, active)?;
                anyhow::ensure!(!more || best.is_some(), "Too many comparison candidates");
                best
            } else {
                Archive::stream_reader(&cfg, camera)?.verified_clip_at(cam, at, active)?
            };
            Ok(clip.map(|clip| (fingerprint(cam, &clip), clip)))
        })
        .await?;
        let Some((identity, clip)) = found else {
            return Ok(Value::Null);
        };
        let id = session_id(
            self.salt().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
            &identity,
        );
        let mut value = clip_row(&clip);
        value["id"] = Value::String(id.clone());
        let mut handles = self
            .handles
            .lock()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        handles.comparisons.retain(|(other, _)| other != &id);
        handles
            .comparisons
            .push_front((id, Handle { camera, clip }));
        handles.comparisons.truncate(QUOTA_SIZE);
        Ok(value)
    }

    #[cfg(test)]
    fn list(&self, cfg: &Config, camera: usize, sample: bool, at: Option<Moment>) -> Result<Value> {
        let page = at.map_or(EventPage::Latest, EventPage::Near);
        self.publish(0, Page::build(cfg, camera, sample, &page, &|| true)?, None)
            .map_err(|_| anyhow::anyhow!("Archive unavailable"))
    }

    #[cfg(test)]
    fn file(&self, cfg: &Config, camera: usize, sample: bool, id: &str) -> Result<(File, String)> {
        let (source, name) = self.file_active(cfg, camera, sample, id, || true)?;
        Ok((source.into_file(), name))
    }

    pub fn file_active(
        &self,
        cfg: &Config,
        camera: usize,
        sample: bool,
        id: &str,
        active: impl Fn() -> bool,
    ) -> Result<(PlaybackFile, String)> {
        let clip = self
            .handles
            .lock()
            .ok()
            .and_then(|idx| idx.get(camera, id).cloned())
            .context("Unknown clip")?;
        let archive = if sample {
            Archive::imported_reader(cfg)?
        } else {
            Archive::stream_reader(cfg, camera)?
        };
        let file = archive.open_clip_versioned(&clip, &self.checksums, active)?;
        let millis = (clip.start * 1000.).round() as i64;
        let stamp = glib::DateTime::from_unix_utc(millis.div_euclid(1000))
            .and_then(|when| when.format("%Y%m%dT%H%M%S"))
            .map(|when| format!("{when}.{:03}Z", millis.rem_euclid(1000)))
            .unwrap_or_else(|_| format!("unix-{millis}ms"));
        let name = format!("kestrel-{}-{stamp}.mp4", cfg.camera[camera].id);
        Ok((file, name))
    }
}

fn span(range: &str, len: u64) -> Option<(u64, u64)> {
    if len == 0 {
        return None;
    }
    let (first, last) = range.strip_prefix("bytes=")?.split_once('-')?;
    let parse = |n: &str| {
        if n.bytes().all(|b| b.is_ascii_digit()) {
            n.parse::<u64>().ok()
        } else {
            None
        }
    };
    if first.is_empty() {
        let tail = parse(last)?;
        return (tail > 0).then_some((len.saturating_sub(tail), len - 1));
    }
    let first = parse(first)?;
    let last = if last.is_empty() {
        len - 1
    } else {
        parse(last)?.min(len - 1)
    };
    (first <= last).then_some((first, last))
}

/// Read only on demand. Each blocking read owns the file and the slot together.
/// If the client disconnects mid-read, the task keeps both until the I/O
/// finishes. An idle or never-polled response releases them immediately.
pub(super) fn download_body<R: Read + Send + 'static>(file: R, bytes: u64, permit: Lease) -> Body {
    body_with_timeout(file, bytes, permit, Duration::from_secs(10))
}

fn body_with_timeout<R: Read + Send + 'static>(
    file: R,
    bytes: u64,
    permit: Lease,
    timeout: Duration,
) -> Body {
    let state = (file, bytes, permit);
    Body::from_stream(futures_util::stream::try_unfold(
        state,
        move |(mut file, remaining, permit)| async move {
            if remaining == 0 {
                return Ok::<_, io::Error>(None);
            }
            // Apply the timeout only while the client is awaiting disk I/O.
            // Dropping the join handle leaves both limits with the worker.
            let read = tokio::task::spawn_blocking(move || {
                // A worker can sit queued past sign-out. Also discard a
                // chunk whose blocking read completed after retirement.
                let check = || {
                    if permit
                        .terminal
                        .as_ref()
                        .is_some_and(|grant| !grant.current())
                    {
                        Err(io::Error::from(io::ErrorKind::PermissionDenied))
                    } else {
                        Ok(())
                    }
                };
                check()?;
                let n = remaining.min(64 * 1024);
                let mut data = vec![0; n as usize];
                file.read_exact(&mut data)?;
                check()?;
                Ok(Some((data, (file, remaining - n, permit))))
            });
            tokio::time::timeout(timeout, read)
                .await
                .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??
        },
    ))
}

pub(super) enum StreamFile {
    Original(PlaybackFile),
    Compatible(File),
}

// A pinned descriptor survives path replacement, but an in-place edit
// can change the bytes during a read. Check before publishing each block,
// inside the same blocking job that owns the file and download lease.
struct Versioned {
    file: File,
    version: Metadata,
}

impl Read for Versioned {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(out)?;
        if !kestrel_wall::seal::unchanged(&self.version, &self.file.metadata()?) {
            return Err(io::Error::other("Recording changed during playback"));
        }
        Ok(n)
    }
}

pub(super) fn stream(
    source: StreamFile,
    filename: &str,
    headers: &HeaderMap,
    permit: Lease,
) -> Result<Response, StatusCode> {
    let (mut file, version) = match source {
        StreamFile::Original(original) => {
            let (_, version) = original
                .checked_parts()
                .map_err(|_| StatusCode::NOT_FOUND)?;
            let version = version.clone();
            (original.into_file(), version)
        }
        StreamFile::Compatible(file) => {
            // Derivatives are sealed before they leave the converter.
            let version = file.metadata().map_err(|_| StatusCode::NOT_FOUND)?;
            (file, version)
        }
    };
    let len = version.len();
    if len == 0 {
        return Err(StatusCode::NOT_FOUND);
    }
    let mut builder = Response::builder()
        .header(header::CONTENT_TYPE, "video/mp4")
        .header(
            header::CONTENT_DISPOSITION,
            format!("inline; filename=\"{filename}\""),
        )
        .header(header::ACCEPT_RANGES, "bytes");
    let mut size = len;
    if let Some(range) = headers.get(header::RANGE) {
        let Some((first, last)) = range.to_str().ok().and_then(|v| span(v, len)) else {
            return Ok((
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{len}"))],
            )
                .into_response());
        };
        file.seek(SeekFrom::Start(first))
            .map_err(|_| StatusCode::NOT_FOUND)?;
        size = last - first + 1;
        builder = builder
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {first}-{last}/{len}"));
    }
    builder
        .header(header::CONTENT_LENGTH, size)
        .body(download_body(Versioned { file, version }, size, permit))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn solo() -> Quota {
        Quota::new(["reader".to_owned()].iter())
    }

    #[tokio::test]
    async fn abandoned_listing_keeps_its_account_slot_until_the_worker_returns() -> Result<()> {
        let names = ["first".into(), "second".into()];
        let readers = Quota::new(names.iter());
        let downloads = Quota::new(names.iter());
        let _held = readers.acquire("first").unwrap();
        let permit = readers.acquire("first").unwrap();
        let (started, wait) = tokio::sync::oneshot::channel();
        let (release, block) = std::sync::mpsc::channel();
        let job = tokio::spawn(async move {
            Catalog::default()
                .list_before(
                    0,
                    Instant::now() + Duration::from_secs(5),
                    move |_| {
                        let _permit = permit;
                        let _ = started.send(());
                        block.recv_timeout(Duration::from_secs(5))?;
                        anyhow::bail!("Synthetic read stopped")
                    },
                    None,
                )
                .await
        });
        wait.await?;
        job.abort();
        assert!(job.await.unwrap_err().is_cancelled());
        assert!(matches!(
            readers.acquire("first"),
            Err(StatusCode::TOO_MANY_REQUESTS)
        ));
        assert!(readers.acquire("second").is_ok());
        assert!(downloads.acquire("first").is_ok());
        release.send(())?;
        let _slot = tokio::time::timeout(
            Duration::from_secs(2),
            readers.accounts["first"].acquire_many(3),
        )
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn downloads_hold_a_slot_until_eof_or_disconnect() -> Result<()> {
        let slots = solo();
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), b"bytes")?;
        let open = |headers: &HeaderMap| {
            stream(
                StreamFile::Compatible(file.reopen().unwrap()),
                "clip.mp4",
                headers,
                slots.acquire("reader").unwrap(),
            )
            .unwrap()
        };
        let response = open(&HeaderMap::new());
        assert_eq!(slots.shared.available_permits(), QUOTA_SIZE - 1);
        assert_eq!(slots.accounts["reader"].available_permits(), QUOTA_SIZE - 1);
        drop(response);
        assert_eq!(slots.shared.available_permits(), QUOTA_SIZE);
        assert_eq!(slots.accounts["reader"].available_permits(), QUOTA_SIZE);

        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, "bytes=2-".parse()?);
        let body = open(&headers).into_body();
        assert_eq!(slots.shared.available_permits(), QUOTA_SIZE - 1);
        assert_eq!(slots.accounts["reader"].available_permits(), QUOTA_SIZE - 1);
        assert_eq!(axum::body::to_bytes(body, 16).await?.as_ref(), b"tes");
        assert_eq!(slots.shared.available_permits(), QUOTA_SIZE);
        assert_eq!(slots.accounts["reader"].available_permits(), QUOTA_SIZE);
        headers.insert(header::RANGE, "bytes=99-".parse()?);
        let response = open(&headers);
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(slots.shared.available_permits(), QUOTA_SIZE);
        assert_eq!(slots.accounts["reader"].available_permits(), QUOTA_SIZE);
        Ok(())
    }

    #[tokio::test]
    async fn original_range_rejects_changes_before_headers_and_between_blocks() -> Result<()> {
        use futures_util::StreamExt;
        let (root, cfg) = playback_fixture()?;
        let writer = File::options()
            .write(true)
            .open(root.path().join("fixture.mp4"))?;
        writer.set_len(2 * 65536)?;
        let catalog = Catalog::default();
        let list = catalog.list(&cfg, 0, true, None)?;
        let id = list["events"][0]["clips"][0]["id"].as_str().unwrap();
        let (during, name) = catalog.file_active(&cfg, 0, true, id, || true)?;
        let (before, _) = catalog.file_active(&cfg, 0, true, id, || true)?;
        let slots = solo();
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, "bytes=1-".parse()?);
        let response = stream(
            StreamFile::Original(during),
            &name,
            &headers,
            slots.acquire("reader").unwrap(),
        )
        .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response.headers()[header::CONTENT_RANGE],
            "bytes 1-131071/131072"
        );
        let mut blocks = response.into_body().into_data_stream();
        assert_eq!(blocks.next().await.unwrap()?.len(), 65536);
        writer.write_all_at(b"edited", 65537)?;
        writer.set_modified(std::time::SystemTime::UNIX_EPOCH)?;
        assert!(blocks.next().await.unwrap().is_err());
        assert_eq!(slots.shared.available_permits(), QUOTA_SIZE);
        writer.set_len(180_000)?;
        assert_eq!(
            stream(
                StreamFile::Original(before),
                &name,
                &headers,
                slots.acquire("reader").unwrap()
            )
            .unwrap_err(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(slots.shared.available_permits(), QUOTA_SIZE);
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_body_holds_slot_only_until_blocking_read_returns() -> Result<()> {
        stalled_read(false).await
    }

    #[tokio::test]
    async fn each_read_wait_is_bounded_without_releasing_disk_slots_early() -> Result<()> {
        stalled_read(true).await
    }

    async fn stalled_read(expire: bool) -> Result<()> {
        struct Stalled {
            started: Option<tokio::sync::oneshot::Sender<()>>,
            release: std::sync::mpsc::Receiver<()>,
        }
        impl Read for Stalled {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                self.started.take().unwrap().send(()).unwrap();
                self.release.recv_timeout(Duration::from_secs(5)).unwrap();
                out.fill(1);
                Ok(out.len())
            }
        }

        let slots = solo();
        let (started, wait) = tokio::sync::oneshot::channel();
        let (release, block) = std::sync::mpsc::channel();
        let body = body_with_timeout(
            Stalled {
                started: Some(started),
                release: block,
            },
            256_000,
            slots.acquire("reader").unwrap(),
            if expire {
                Duration::from_millis(200)
            } else {
                Duration::from_secs(10)
            },
        );
        let client = tokio::spawn(axum::body::to_bytes(body, 256_000));
        tokio::time::timeout(Duration::from_secs(2), wait).await??;
        if expire {
            let result = tokio::time::timeout(Duration::from_secs(2), client).await??;
            assert!(result.is_err());
        } else {
            client.abort();
            assert!(client.await.unwrap_err().is_cancelled());
        }
        assert_eq!(slots.shared.available_permits(), QUOTA_SIZE - 1);
        assert_eq!(slots.accounts["reader"].available_permits(), QUOTA_SIZE - 1);
        release.send(())?;
        for pool in [&slots.shared, &slots.accounts["reader"]] {
            let _all =
                tokio::time::timeout(Duration::from_secs(2), pool.acquire_many(QUOTA_SIZE as u32))
                    .await??;
        }
        Ok(())
    }

    #[tokio::test]
    async fn downloads_stop_at_the_requested_size_and_report_premature_eof() -> Result<()> {
        let slots = solo();
        let full = vec![123; 150_000];
        for length in [110_000, 150_001] {
            let body = download_body(
                io::Cursor::new(full.clone()),
                length,
                slots.acquire("reader").unwrap(),
            );
            let bytes = axum::body::to_bytes(body, 160_000).await;
            if length <= full.len() as u64 {
                assert_eq!(bytes?.as_ref(), &full[..length as usize]);
            } else {
                assert!(bytes.is_err());
            }
            assert_eq!(slots.shared.available_permits(), QUOTA_SIZE);
            assert_eq!(slots.accounts["reader"].available_permits(), QUOTA_SIZE);
        }
        Ok(())
    }

    #[tokio::test]
    async fn stalled_conversion_expires_the_request_but_keeps_its_slot() -> Result<()> {
        let catalog = Arc::new(Conversions::default());
        let worker = catalog.clone();
        let (started, start) = tokio::sync::oneshot::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let (finished, done) = tokio::sync::oneshot::channel();
        let result = crate::open_before(Instant::now() + Duration::from_millis(20), move || {
            let result = worker.cached_or_convert(
                "slow".into(),
                || true,
                || {
                    let _ = started.send(());
                    resume.recv_timeout(Duration::from_secs(5))?;
                    Ok(tempfile::tempfile()?)
                },
            );
            let _ = finished.send(());
            result.map_err(|_| StatusCode::UNSUPPORTED_MEDIA_TYPE)
        })
        .await;
        assert_eq!(result.unwrap_err(), StatusCode::GATEWAY_TIMEOUT);
        start.await?;
        assert!(catalog
            .cached_or_convert(
                "other".into(),
                || true,
                || panic!("converter over capacity")
            )?
            .is_none());
        release.send(())?;
        done.await?;
        assert!(catalog
            .cached_or_convert("other".into(), || true, || Ok(tempfile::tempfile()?))?
            .is_some());
        Ok(())
    }

    #[test]
    fn converter_uses_a_verified_source_snapshot_without_holding_the_slot_during_reads(
    ) -> Result<()> {
        let (root, mut cfg) = playback_fixture()?;
        let source = File::options()
            .read(true)
            .write(true)
            .open(root.path().join("fixture.mp4"))?;
        source.set_len(131072)?;
        let catalog = Catalog::default();
        let list = catalog.list(&cfg, 0, true, None)?;
        let id = list["events"][0]["clips"][0]["id"].as_str().unwrap();
        let (verified, _) = catalog.file_active(&cfg, 0, true, id, || true)?;
        let cam = &mut cfg.camera[0];
        let key = Conversions::key(cam, &source.metadata()?);
        assert_eq!(key, Conversions::key(cam, verified.checked_parts()?.1));
        cam.force_square_pixels = !cam.force_square_pixels;
        assert_ne!(key, Conversions::key(cam, &source.metadata()?));
        let conversions = Conversions::default();
        let calls = std::cell::Cell::new(0);
        let canceled = conversions.compatible(
            cam,
            verified,
            Instant::now() + Duration::from_secs(5),
            || {
                assert!(conversions.converter.try_lock().is_ok());
                calls.set(calls.get() + 1);
                calls.get() < 2
            },
        );
        assert!(canceled.is_err());
        assert_eq!(calls.get(), 2);
        let snapshot = crate::compat::snapshot(&source, || true)?;
        assert_eq!(snapshot.metadata()?.len(), 131072);
        assert!(snapshot.set_len(0).is_err());
        assert!(conversions.compatible.lock().unwrap().is_empty());
        Ok(())
    }

    #[test]
    fn canceled_output_cannot_displace_a_cached_conversion() -> Result<()> {
        let conversions = Conversions::default();
        let make = || Ok(tempfile::tempfile()?);
        for key in ["a", "b", "c"] {
            conversions.cached_or_convert(key.into(), || true, make)?;
        }
        let pending = std::cell::Cell::new(true);
        let converted = conversions.cached_or_convert(
            "late".into(),
            || pending.get(),
            || {
                assert!(conversions.converter.try_lock().is_err());
                pending.set(false);
                make()
            },
        );
        assert!(converted.is_err());
        assert!(conversions.lookup("late")?.is_none());
        assert!(conversions.lookup("a")?.is_some());
        Ok(())
    }

    #[test]
    fn busy_converter_skips_uncached_reads_and_still_serves_cached_clips() -> Result<()> {
        let (_root, cfg) = playback_fixture()?;
        let catalog = Catalog::default();
        let list = catalog.list(&cfg, 0, true, None)?;
        let id = list["events"][0]["clips"][0]["id"].as_str().unwrap();
        let open = || catalog.file_active(&cfg, 0, true, id, || true);
        let deadline = Instant::now() + Duration::from_secs(3);
        let cam = &cfg.camera[0];
        let conversions = Conversions::default();
        let (source, _) = open()?;
        let key = Conversions::key(cam, source.checked_parts()?.1);
        let held = conversions.converter.lock().unwrap();
        assert!(conversions
            .compatible(cam, source, deadline, || panic!("staged a busy miss"))?
            .is_none());
        drop(held);
        conversions
            .cached_or_convert(key, || true, || Ok(tempfile::tempfile()?))?
            .unwrap();
        let _held = conversions.converter.lock().unwrap();
        assert!(conversions
            .compatible(cam, open()?.0, deadline, || panic!("staged a hit"))?
            .is_some());
        Ok(())
    }

    #[test]
    fn a_canceled_final_source_check_cannot_start_an_uncached_conversion() -> Result<()> {
        let (_root, cfg) = playback_fixture()?;
        let catalog = Catalog::default();
        let page = catalog.list(&cfg, 0, true, None)?;
        let id = page["events"][0]["clips"][0]["id"].as_str().unwrap();
        let (source, _) = catalog.file_active(&cfg, 0, true, id, || true)?;
        let conversions = Conversions::default();
        let checked = std::cell::Cell::new(false);
        let err = conversions
            .compatible(
                &cfg.camera[0],
                source,
                Instant::now() + Duration::from_secs(3),
                || {
                    let reading = conversions.converter.try_lock().is_ok();
                    checked.set(!reading);
                    reading
                },
            )
            .unwrap_err();
        assert!(
            checked.get(),
            "missing cancellation check under converter lock"
        );
        assert!(err.to_string().contains("expired"));
        assert!(conversions.compatible.lock().unwrap().is_empty());
        assert!(conversions.converter.try_lock().is_ok());
        Ok(())
    }

    #[test]
    fn one_slow_conversion_does_not_hold_cached_seeks_or_queue_other_readers() -> Result<()> {
        use std::io::{Read, Write};
        let catalog = Conversions::default();
        let make = || -> Result<File> {
            let mut f = tempfile::tempfile()?;
            f.write_all(b"fixture")?;
            Ok(f)
        };
        let mut first = catalog
            .cached_or_convert("first".into(), || true, make)?
            .unwrap();
        let mut b = [0; 1];
        first.read_exact(&mut b)?;
        assert_eq!(&b, b"f");
        let result = catalog.cached_or_convert(
            "second".into(),
            || true,
            || {
                assert!(catalog
                    .cached_or_convert(
                        "third".into(),
                        || true,
                        || panic!("two concurrent conversions")
                    )?
                    .is_none());
                let mut seek = catalog
                    .cached_or_convert("first".into(), || true, || panic!("lost cache"))?
                    .unwrap();
                seek.read_exact(&mut b)?;
                assert_eq!(&b, b"f");
                make()
            },
        )?;
        assert!(result.is_some());
        first.read_exact(&mut b)?;
        assert_eq!(&b, b"i");
        Ok(())
    }

    #[test]
    fn quiet_cameras_keep_their_history_and_imported_clips_can_overlap() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut cfg = Config::load(std::path::Path::new("cameras.example.toml"))?;
        cfg.store = Some(root.to_owned());
        cfg.recordings = cfg.store.clone();
        cfg.archive_db = Some(root.join("index.db"));
        let db = rusqlite::Connection::open(root.join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path TEXT PRIMARY KEY,start_time REAL,end_time REAL);
             CREATE TABLE motion_clips(path TEXT PRIMARY KEY,camera TEXT,start_time REAL,end_time REAL,
                 bytes INTEGER,inode INTEGER,modified TEXT,state INTEGER);
             CREATE TABLE motion_origins(path TEXT PRIMARY KEY,source TEXT NOT NULL);
             CREATE TABLE motion_events(camera,start_time,end_time);
             CREATE VIEW event AS SELECT camera AS id,camera,'test' AS label,start_time + 3 AS start_time,end_time FROM motion_events;
             INSERT INTO recordings VALUES ('gate','quiet.mp4',100,110);
             INSERT INTO motion_events VALUES ('gate',100,110);
             WITH RECURSIVE busy(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM busy WHERE n<5001)
             INSERT INTO motion_events SELECT 'garage',200+n*20,210+n*20 FROM busy;
             INSERT INTO recordings SELECT camera,start_time||'.mp4',start_time,end_time FROM motion_events WHERE camera='garage';",
        )?;
        std::fs::write(root.join("quiet.mp4"), b"sample")?;
        let info = root.join("quiet.mp4").metadata()?;
        let stamp = format!("{}-{}", info.mtime(), info.mtime_nsec());
        db.execute("INSERT INTO motion_clips SELECT path,camera,start_time,end_time,?1,?2,?3,1 FROM recordings",
            (info.len(), info.ino(), stamp))?;
        for cam in &cfg.camera {
            db.execute(
                "INSERT INTO motion_origins SELECT path,?1 FROM recordings WHERE camera=?2",
                (stream_identity(cam), &cam.id),
            )?;
        }
        let catalog = Catalog::default();
        let mut changed = cfg.clone();
        changed.camera[0].url.push_str("?other");
        for sample in [false, true] {
            let list = catalog.list(&cfg, 0, sample, None)?;
            let event = &list["events"][0];
            if sample {
                assert_eq!(event["id"].as_str().unwrap().len(), 64);
            } else {
                assert_eq!(event.get("id"), Some(&Value::Null));
            }
            assert_eq!(event["duration"], if sample { 7.0 } else { 10.0 });
            assert_eq!(event["start"], if sample { 103 } else { 100 });
            assert_eq!(event["clips"][0]["start"], 100.0);
            let id = event["clips"][0]["id"].as_str().unwrap();
            assert_eq!(catalog.file(&cfg, 0, sample, id)?.0.metadata()?.len(), 6);
            assert!(catalog.file(&cfg, 1, sample, id).is_err());
            assert_eq!(catalog.file(&changed, 0, sample, id).is_ok(), sample);
            assert_eq!(
                catalog.list(&changed, 0, sample, None)?["events"]
                    .as_array()
                    .unwrap()
                    .len(),
                usize::from(sample)
            );
        }
        let path = root.join("quiet.mp4");
        std::fs::write(&path, vec![5; 3 * 65536])?;
        let file = File::open(&path)?;
        let info = file.metadata()?;
        let stamp = kestrel_wall::seal::create(&file, &info)?;
        db.execute(
            "UPDATE motion_clips SET bytes=?1,modified=?2 WHERE camera='gate'",
            (info.len(), stamp),
        )?;
        let listing = catalog.list(&cfg, 0, false, None)?;
        let handle = listing["events"][0]["clips"][0]["id"].as_str().unwrap();
        // Every open now checks cancellation before opening the path,
        // at cache entry, on a cache hit and again after publication.
        // A three-block cold hash needs additional read checks.
        let blocks = std::cell::Cell::new(0);
        let check = || {
            blocks.set(blocks.get() + 1);
            blocks.get() <= 4
        };
        assert!(catalog.file_active(&cfg, 0, false, handle, check).is_err());
        blocks.set(0);
        assert!(catalog.file_active(&cfg, 0, false, handle, check).is_err());
        catalog.file(&cfg, 0, false, handle)?;
        blocks.set(0);
        catalog.file_active(&cfg, 0, false, handle, check)?;
        db.execute("UPDATE motion_clips SET state=2 WHERE camera='gate'", [])?;
        assert!(catalog.file(&cfg, 0, false, handle).is_err());
        Ok(())
    }

    #[test]
    fn only_verified_event_rows_publish_compact_motion_intervals() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut cfg = Config::load(std::path::Path::new("cameras.example.toml"))?;
        cfg.store = Some(root.to_owned());
        cfg.recordings = cfg.store.clone();
        cfg.archive_db = Some(root.join("index.db"));
        let db = rusqlite::Connection::open(root.join("index.db"))?;
        db.execute_batch(kestrel_wall::model::MARKED_ORIGINS)?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path TEXT PRIMARY KEY,start_time REAL,end_time REAL);
             CREATE VIEW event AS SELECT path AS id,camera,'test' AS label,start_time,end_time FROM recordings;
             CREATE TABLE motion_clips(path TEXT PRIMARY KEY,camera TEXT,start_time REAL,end_time REAL,
                 bytes INTEGER,inode INTEGER,modified TEXT,state INTEGER);",
        )?;
        let source = stream_identity(&cfg.camera[0]);
        for (i, name) in [
            "marked.mp4",
            "damaged.mp4",
            "other.mp4",
            "pending.mp4",
            "replaced.mp4",
        ]
        .iter()
        .enumerate()
        {
            let path = root.join(name);
            std::fs::write(&path, b"test")?;
            let m = path.metadata()?;
            let start = 100.125 + 8. * i as f64;
            db.execute(
                "INSERT INTO recordings VALUES('gate',?1,?2,?2+8)",
                (name, start),
            )?;
            db.execute(
                "INSERT INTO motion_clips VALUES(?1,'gate',?2,?2+8,4,?3,?4,?5)",
                (
                    name,
                    start,
                    m.ino(),
                    format!("{}-{}", m.mtime(), m.mtime_nsec()),
                    i != 3,
                ),
            )?;
            let offsets = match i {
                0 => vec![0u32, 1000, 1500, 2501],
                1 => vec![8000],
                _ => vec![7654],
            };
            let bytes: Vec<_> = offsets.into_iter().flat_map(u32::to_le_bytes).collect();
            db.execute(
                "INSERT INTO motion_origins VALUES(?1,?2,?3)",
                (name, if i == 2 { "another" } else { &source }, bytes),
            )?;
            if i == 4 {
                std::fs::write(&path, b"replacement")?;
            }
        }
        let catalog = Catalog::default();
        for at in [None, Moment::new(101)] {
            let data = catalog.list(&cfg, 0, false, at)?;
            let clips = data["events"][0]["clips"].as_array().unwrap();
            assert_eq!(clips.len(), 2);
            assert_eq!(clips[0]["motion"], json!([[0, 1500], [2501, 2501]]));
            assert!(clips[1].get("motion").is_none());
            assert!(!data.to_string().contains("[7654"));
            let handles = catalog.handles.lock().unwrap();
            assert!(handles.tabs[0].current.values().all(|h| h
                .clip
                .motion_times()
                .next()
                .is_none()));
        }
        let imported = catalog.list(&cfg, 0, true, None)?;
        assert!(imported["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["clips"][0].get("motion").is_none()));
        Ok(())
    }

    #[tokio::test]
    async fn imported_pages_reach_ties_and_search_past_missing_candidates() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut cfg = Config::load(std::path::Path::new("cameras.example.toml"))?;
        cfg.recordings = Some(root.to_owned());
        cfg.archive_db = Some(root.join("index.db"));
        let db = rusqlite::Connection::open(root.join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path TEXT PRIMARY KEY,start_time REAL,end_time REAL);
             CREATE TABLE event(id,camera,label,start_time REAL,end_time REAL);
             INSERT INTO recordings VALUES ('gate','only.mp4',110.4,110.6);
             INSERT INTO event VALUES(NULL,'gate','one',110.4,110.6);
             INSERT INTO event VALUES(NULL,'gate','two',110.4,110.6);
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<49)
             INSERT INTO event SELECT 'missing','gate','none',200+i,201+i FROM n;",
        )?;
        std::fs::write(root.join("only.mp4"), b"sample")?;
        let catalog = Catalog::default();
        let first = catalog.list(&cfg, 0, true, None)?;
        assert_eq!(first["events"].as_array().unwrap().len(), 1);
        let key = |cursor: &Value| {
            catalog
                .cursor(0, 0, cursor["cursor"].as_str().unwrap())
                .unwrap()
                .read()
        };
        let other = Page::build(
            &cfg,
            0,
            true,
            &EventPage::Older(key(&first["older"])?),
            &|| true,
        )?;
        assert_eq!(other.events.len(), 1);
        let other = catalog.publish(0, other, None).unwrap();
        assert_ne!(first["events"][0]["id"], other["events"][0]["id"]);
        let back = Page::build(
            &cfg,
            0,
            true,
            &EventPage::Newer(key(&other["newer"])?),
            &|| true,
        )?;
        assert_eq!(
            catalog.publish(0, back, None).unwrap()["events"],
            first["events"]
        );
        db.execute(
            "INSERT INTO event VALUES('missing','gate','none',250,251)",
            [],
        )?;
        let timed = catalog.list(&cfg, 0, true, Moment::new(240))?;
        assert_eq!(timed["events"].as_array().unwrap().len(), 2);
        db.execute(
            "UPDATE event SET start_time=110,end_time=110.1 WHERE id='missing'",
            [],
        )?;
        let lease = solo().acquire("reader").unwrap();
        let row = catalog
            .comparison(Arc::new(cfg), 0, true, 110.5, lease)
            .await
            .unwrap();
        assert_eq!(row["start"], 110.4);
        Ok(())
    }

    #[test]
    fn navigation_from_a_full_jump_reaches_intermediate_detections() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut cfg = Config::load(std::path::Path::new("cameras.example.toml"))?;
        cfg.recordings = Some(root.to_owned());
        cfg.archive_db = Some(root.join("index.db"));
        let db = rusqlite::Connection::open(root.join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path TEXT PRIMARY KEY,start_time REAL,end_time REAL);
             CREATE TABLE event(id,camera,label,start_time REAL,end_time REAL);
             INSERT INTO event VALUES('old','gate','first',50,300);
             INSERT INTO event VALUES('middle','gate','gap',100,101);
             INSERT INTO event VALUES('new','gate','last',150,300);
             INSERT INTO recordings VALUES ('gate','mid.mp4',100,101);",
        )?;
        std::fs::write(root.join("mid.mp4"), b"middle")?;
        for i in 0..MAX_CLIPS / 2 {
            let path = format!("{i}.mp4");
            std::fs::write(root.join(&path), b"clip")?;
            db.execute("INSERT INTO recordings VALUES('gate',?1,200,201)", [path])?;
        }
        let page = Page::build(
            &cfg,
            0,
            true,
            &EventPage::Near(Moment::new(200).unwrap()),
            &|| true,
        )?;
        assert_eq!(page.events.len(), 2);
        let mut reached = false;
        let catalog = Catalog::default();
        let page = catalog.publish(0, page, None).unwrap();
        let key = |direction: &str| {
            catalog
                .cursor(0, 0, page[direction]["cursor"].as_str().unwrap())
                .unwrap()
                .read()
        };
        for cursor in [
            EventPage::Older(key("older")?),
            EventPage::Newer(key("newer")?),
        ] {
            let next = Page::build(&cfg, 0, true, &cursor, &|| true)?;
            reached |= next.events.iter().any(|e| e.row["start"] == 100);
        }
        assert!(reached);
        Ok(())
    }

    #[test]
    fn timed_search_ranks_verified_clips_across_events_before_limiting() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut cfg = Config::load(std::path::Path::new("cameras.example.toml"))?;
        cfg.store = Some(root.to_owned());
        cfg.recordings = cfg.store.clone();
        cfg.archive_db = Some(root.join("index.db"));
        let db = rusqlite::Connection::open(root.join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path TEXT PRIMARY KEY,start_time REAL,end_time REAL);
             CREATE TABLE motion_clips(path TEXT PRIMARY KEY,camera TEXT,start_time REAL,end_time REAL,
                 bytes INTEGER,inode INTEGER,modified TEXT,state INTEGER);
             CREATE TABLE motion_origins(path TEXT PRIMARY KEY,source TEXT NOT NULL);
             CREATE TABLE event(id,camera,label,start_time REAL,end_time REAL);
             BEGIN;",
        )?;
        // The first event appears one second away, but the last minute is
        // missing. Its 540 playable clips end 61 seconds before the target.
        for (name, start, end) in [
            ("old", 1400, 2000),
            ("near", 2003, 2006),
            ("far", 3300, 3301),
        ] {
            db.execute(
                "INSERT INTO event VALUES(?1,'gate','test',?2,?3)",
                (name, start, end),
            )?;
            for time in start..end {
                let path = format!("clip-{time}.mp4");
                let file = root.join(&path);
                std::fs::write(&file, b"clip")?;
                let m = file.metadata()?;
                let stamp = format!("{}-{}", m.mtime(), m.mtime_nsec());
                db.execute(
                    "INSERT INTO recordings VALUES('gate',?1,?2,?2+1)",
                    (&path, time),
                )?;
                db.execute(
                    "INSERT INTO motion_clips VALUES(?1,'gate',?2,?2+1,4,?3,?4,1)",
                    (&path, time, m.ino(), stamp),
                )?;
                if (1940..2000).contains(&time) {
                    std::fs::remove_file(file)?;
                }
            }
        }
        db.execute(
            "INSERT INTO motion_origins SELECT path,?1 FROM recordings",
            [stream_identity(&cfg.camera[0])],
        )?;
        db.execute_batch("COMMIT;")?;
        for sample in [false, true] {
            let catalog = Catalog::default();
            let list = catalog.list(&cfg, 0, sample, Moment::new(2001))?;
            let events = list["events"].as_array().unwrap();
            assert_eq!(events.len(), 2);
            assert_eq!(events[0]["start"], 2003);
            assert_eq!(events[1]["start"], 1400);
            let near = events[0]["clips"].as_array().unwrap();
            let old = events[1]["clips"].as_array().unwrap();
            assert_eq!((near.len(), old.len()), (3, MAX_CLIPS - 3));
            for (clips, first) in [(near, 2003), (old, 1431)] {
                for (offset, clip) in clips.iter().enumerate() {
                    assert_eq!(clip["start"], (first + offset) as f64);
                }
            }
            let id = near[0]["id"].as_str().unwrap();
            assert_eq!(catalog.file(&cfg, 0, sample, id)?.0.metadata()?.len(), 4);
            assert_eq!(
                catalog.handles.lock().unwrap().tabs[0].current.len(),
                MAX_CLIPS
            );
            // The ordinary recent page still prioritizes new events.
            let latest = catalog.list(&cfg, 0, sample, None)?;
            let latest = latest["events"].as_array().unwrap();
            assert_eq!(latest.len(), 3);
            assert_eq!(latest[0]["start"], 3300);
            assert_eq!(latest[2]["clips"][0]["start"], 1432.);
        }
        // Overlapping imported detections may share the same footage. Force
        // an intermediate trim before processing the nearest event.
        db.execute_batch("INSERT INTO event VALUES ('overlap','gate','test',1400,2000);")?;
        let list = Catalog::default().list(&cfg, 0, true, Moment::new(2001))?;
        let events = list["events"].as_array().unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0]["start"], 2003);
        assert_eq!(events[0]["clips"].as_array().unwrap().len(), 3);
        assert_eq!(
            events
                .iter()
                .map(|e| e["clips"].as_array().unwrap().len())
                .sum::<usize>(),
            MAX_CLIPS
        );
        Ok(())
    }

    #[test]
    fn cursor_files_hold_a_shared_permit_for_their_entire_lifetime() -> Result<()> {
        static ONE: SpillPool = SpillPool::new(1);
        let long = "ü".repeat(INLINE_ID);
        let save = || SavedText::save_with_budget(long.clone(), &ONE);
        let saved = save()?;
        let replacement = save()?;
        assert!(SavedText::save_with_budget(format!("{long}x"), &ONE).is_err());
        assert_eq!(
            SavedText::save_with_budget("ok".into(), &ONE)?.read()?,
            "ok"
        );
        assert_eq!(saved.read()?, long);
        drop(saved);
        assert_eq!(replacement.read()?, long);
        drop(replacement);
        assert_eq!(ONE.slots.available_permits(), 1);
        assert_eq!(save()?.read()?, long);
        Ok(())
    }

    #[test]
    fn full_spill_pool_still_refreshes_distinct_session_boundaries() -> Result<()> {
        static FULL: SpillPool = SpillPool::new(128);
        let save = |i| SavedText::save_with_budget(format!("{i:04097}"), &FULL);
        let pages = (0..128).map(save).collect::<Result<Vec<_>>>()?;
        assert_eq!(FULL.slots.available_permits(), 0);
        assert!(save(128).is_err());
        for (i, original) in pages.iter().enumerate() {
            assert_eq!(save(i)?.read()?, original.read()?);
        }
        drop(pages);
        assert_eq!(FULL.slots.available_permits(), 128);
        Ok(())
    }

    #[test]
    fn imported_handle_rejects_rewrites_even_if_mtime_was_restored() -> Result<()> {
        let (root, cfg) = playback_fixture()?;
        let catalog = Catalog::default();
        let page = catalog.list(&cfg, 0, true, None)?;
        let old = &page["events"][0]["clips"][0]["id"];
        let path = root.path().join("fixture.mp4");
        let file = File::options().write(true).open(path)?;
        let stamp = file.metadata()?.modified()?;
        std::thread::sleep(Duration::from_millis(20));
        file.write_all_at(b"edit", 0)?;
        file.set_modified(stamp)?;
        assert!(catalog.file(&cfg, 0, true, old.as_str().unwrap()).is_err());
        let page = catalog.list(&cfg, 0, true, None)?;
        let new = &page["events"][0]["clips"][0]["id"];
        assert_ne!(old, new);
        catalog.file(&cfg, 0, true, new.as_str().unwrap())?;
        Ok(())
    }

    #[test]
    fn imported_playback_outside_glib_calendar_uses_a_numeric_filename() -> Result<()> {
        let (root, cfg) = playback_fixture()?;
        rusqlite::Connection::open(root.path().join("index.db"))?
            .execute_batch("UPDATE recordings SET start_time=253402300800,end_time=253402300802")?;
        let catalog = Catalog::default();
        let page = catalog.list(&cfg, 0, true, None)?;
        let id = page["events"][0]["clips"][0]["id"]
            .as_str()
            .context("missing imported clip")?;
        let (_, name) = catalog.file(&cfg, 0, true, id)?;
        assert_eq!(name, "kestrel-gate-unix-253402300800000ms.mp4");
        Ok(())
    }

    #[test]
    fn disjoint_pages_in_another_tab_cannot_evict_playback() -> Result<()> {
        let (_root, cfg) = playback_fixture()?;
        let catalog = Catalog::default();
        let build = || Page::build(&cfg, 0, true, &EventPage::Latest, &|| true);
        let current = catalog.publish(1, build()?, None).unwrap();
        let id = current["events"][0]["clips"][0]["id"].as_str().unwrap();
        for turn in 1..=2 {
            let mut page = build()?;
            let clips = &mut page.events[0].clips;
            let first = clips.pop().unwrap();
            for i in 0..MAX_CLIPS {
                clips.push(PendingClip {
                    fingerprint: Sha256::digest((turn * MAX_CLIPS + i).to_be_bytes()).into(),
                    row: first.row.clone(),
                    handle: first.handle.clone(),
                });
            }
            catalog.publish(2, page, None).unwrap();
        }
        // A browser range request has the cookie and URL, not the tab header.
        catalog.file(&cfg, 0, true, id)?;
        assert!(catalog.file(&cfg, 1, true, id).is_err());
        assert!(Catalog::default().file(&cfg, 0, true, id).is_err());
        for tab in 3..=MAX_TABS + 1 {
            let mut empty = build()?;
            empty.events.clear();
            catalog.publish(tab as u128, empty, None).unwrap();
        }
        assert_eq!(catalog.handles.lock().unwrap().tabs.len(), MAX_TABS);
        assert!(catalog.file(&cfg, 0, true, id).is_err());
        Ok(())
    }

    #[test]
    fn comparison_original_survives_displacement_but_stays_scoped() -> Result<()> {
        let (_root, cfg) = playback_fixture()?;
        let catalog = Catalog::default();
        let page = catalog.list(&cfg, 0, true, None)?;
        let id = page["events"][0]["clips"][0]["id"].as_str().unwrap();
        let follow = || {
            Some(Follow {
                id: id.into(),
                at: 2.,
                keep: Some(id.into()),
            })
        };
        let page = || Page::build(&cfg, 0, true, &EventPage::Latest, &|| true);
        {
            let mut index = catalog.handles.lock().unwrap();
            let handle = index.tabs[0].current[id].clone();
            index
                .originals
                .extend((0..QUOTA_SIZE).map(|i| (i.to_string(), handle.clone())));
        }
        // Retention removed the target after the original was nominated.
        let mut gone = page()?;
        gone.events.clear();
        assert_eq!(
            catalog.publish(0, gone, follow()),
            Err(StatusCode::CONFLICT)
        );
        assert!(catalog.file(&cfg, 0, true, "0").is_ok());
        let unknown = Some(Follow {
            id: id.into(),
            at: 2.,
            keep: Some("absent".into()),
        });
        assert_eq!(
            catalog.publish(0, page()?, unknown),
            Err(StatusCode::CONFLICT)
        );
        assert_eq!(
            catalog.handles.lock().unwrap().originals.back().unwrap().0,
            (QUOTA_SIZE - 1).to_string()
        );
        catalog.publish(0, page()?, follow()).unwrap();
        {
            let mut index = catalog.handles.lock().unwrap();
            assert_eq!(index.originals.front().unwrap().0, id);
            assert_eq!(index.originals.len(), QUOTA_SIZE);
            let handle = index.tabs[0].current[id].clone();
            index.tabs[0].publish(
                (0..MAX_CLIPS)
                    .map(|i| (i.to_string(), handle.clone()))
                    .collect(),
            );
        }
        catalog.handles.lock().unwrap().tabs[0].publish(HashMap::new());
        assert!(catalog.file(&cfg, 0, true, id).is_ok());
        assert!(catalog.file(&cfg, 1, true, id).is_err());
        assert!(Catalog::default().file(&cfg, 0, true, id).is_err());
        Ok(())
    }

    fn playback_fixture() -> Result<(tempfile::TempDir, Config)> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut cfg = Config::load(std::path::Path::new("cameras.example.toml"))?;
        cfg.recordings = Some(root.to_owned());
        cfg.archive_db = Some(root.join("index.db"));
        std::fs::write(root.join("fixture.mp4"), b"clip")?;
        rusqlite::Connection::open(root.join("index.db"))?.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES('gate','fixture.mp4',1,3);
             CREATE VIEW event AS SELECT 'e' AS id,'test' AS label,* FROM recordings;",
        )?;
        Ok((temp, cfg))
    }

    #[test]
    fn imported_event_bounds_are_checked_before_ranking_and_cursor_creation() -> Result<()> {
        let (root, cfg) = playback_fixture()?;
        rusqlite::Connection::open(root.path().join("index.db"))?.execute_batch(
            "DROP VIEW event;
             CREATE TABLE event(id,camera,label,start_time,end_time);
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<51)
             INSERT INTO event SELECT 'bad','gate','rounded integer',9007199254740995,NULL FROM n;
             INSERT INTO event VALUES('good','gate','test',1.25,3),
                ('hidden','gate','would overlap',-8640000000001,3),
                ('hidden','gate','bad end',1,8640000000001);",
        )?;
        let page = Catalog::default().list(&cfg, 0, true, None)?;
        assert_eq!(page["events"].as_array().unwrap().len(), 1);
        assert_eq!(page["events"][0]["start"], 1);
        assert_eq!(page["older"], Value::Null);
        Ok(())
    }

    #[test]
    fn imported_jump_ranks_by_seekable_position_before_the_clip_cutoff() -> Result<()> {
        let (root, cfg) = playback_fixture()?;
        rusqlite::Connection::open(root.path().join("index.db"))?.execute_batch(
            "DROP VIEW event;
             CREATE VIEW event AS SELECT 'e' id,'gate' camera,'test' label,1 start_time,112 end_time;
             UPDATE recordings SET start_time=110.05,end_time=111;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<512)
             INSERT INTO recordings SELECT 'gate','fixture.mp4',i/10.0,110 FROM n;",
        )?;
        let page = Catalog::default().list(&cfg, 0, true, Moment::new(110))?;
        let clips = page["events"][0]["clips"].as_array().unwrap();
        assert_eq!(clips.len(), MAX_CLIPS);
        assert_eq!(clips.last().unwrap()["start"], 110.05);
        Ok(())
    }

    #[test]
    fn jump_limits_imported_metadata_before_collecting_all_candidates() -> Result<()> {
        let (root, cfg) = playback_fixture()?;
        let db = rusqlite::Connection::open(root.path().join("index.db"))?;
        // Build a small catalog whose view expands to over 8 MiB of IDs.
        db.execute_batch(
            "DROP VIEW event;
             CREATE VIEW event AS
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<9)
             SELECT printf('%01048576d',i) AS id,'gate' AS camera,'test' AS label,
                 1 AS start_time,3 AS end_time FROM n;",
        )?;
        let page = Catalog::default().list(&cfg, 0, true, Moment::new(2));
        assert!(matches!(page, Err(error) if error.to_string().contains("metadata")));
        Ok(())
    }

    #[test]
    fn malformed_imported_rows_do_not_hide_the_next_page() -> Result<()> {
        let (root, cfg) = playback_fixture()?;
        let db = rusqlite::Connection::open(root.path().join("index.db"))?;
        db.execute_batch(
            "DROP VIEW event;
             CREATE TABLE event(id,camera,label,start_time,end_time);
             INSERT INTO event VALUES('ok','gate','test',1,3);
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<55)
             INSERT INTO event SELECT 'bad','gate',NULL,2,3 FROM n;
             INSERT INTO event VALUES('bad','gate',CAST(x'ff' AS TEXT),2,3),
                 (CAST(x'ff' AS TEXT),'gate','invalid',2,3), ('bad','gate','invalid',5,4);",
        )?;
        let page = Catalog::default().list(&cfg, 0, true, None)?;
        assert_eq!(page["events"][0]["start"], 1);
        assert_eq!(page["older"], Value::Null);
        db.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1025)
             INSERT INTO event SELECT 'bad','gate',CAST(x'ff' AS TEXT),2,3 FROM n;",
        )?;
        let result = Catalog::default().list(&cfg, 0, true, None);
        assert!(matches!(result, Err(error) if error.to_string().contains("scan budget")));
        Ok(())
    }

    #[test]
    fn tied_detection_keeps_its_identity_and_boundary_when_peers_change() -> Result<()> {
        let (root, cfg) = playback_fixture()?;
        let db = rusqlite::Connection::open(root.path().join("index.db"))?;
        db.execute_batch(
            "DROP VIEW event;
             CREATE TABLE event(id,camera,label,start_time,end_time);
             INSERT INTO event VALUES('same','gate','test',1,2),('same','gate','test',1,3);",
        )?;
        let catalog = Catalog::default();
        let label = "long private label".repeat(5000);
        db.execute("UPDATE event SET label=?1 WHERE end_time=3", [&label])?;
        let before = catalog.list(&cfg, 0, true, Moment::new(2))?;
        assert!(!before.to_string().contains("private label"));
        let boundary = catalog
            .cursor(0, 0, before["newer"]["cursor"].as_str().unwrap())
            .unwrap();
        db.execute_batch(
            "INSERT INTO event VALUES('same','gate','test',1,1.5),('same','gate','early',1,3);",
        )?;
        let after = catalog.list(&cfg, 0, true, None)?;
        assert_eq!(after["events"][0], before["events"][0]);
        assert_eq!(after["events"][2], before["events"][1]);
        let key = boundary.read()?;
        assert_eq!(key.details, Some((3., label)));
        let older = Page::build(&cfg, 0, true, &EventPage::Older(key), &|| true)?;
        assert_eq!(older.events.len(), 3);
        assert_eq!(older.events[0].row["end"], 3);
        assert_eq!(older.events[1].row["end"], 2);
        Ok(())
    }

    #[test]
    fn jump_checks_the_first_playback_candidate_before_accepting_an_overlap() -> Result<()> {
        let (root, mut cfg) = playback_fixture()?;
        cfg.store = cfg.recordings.clone();
        let db = rusqlite::Connection::open(root.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE motion_clips(path TEXT PRIMARY KEY,camera TEXT,start_time REAL,end_time REAL,
                bytes INTEGER,inode INTEGER,modified TEXT,state INTEGER);
             CREATE TABLE motion_origins(path TEXT PRIMARY KEY,source TEXT NOT NULL);
             INSERT INTO recordings VALUES('gate','later.mp4',2,4);",
        )?;
        std::fs::write(root.path().join("later.mp4"), b"good")?;
        for name in ["fixture.mp4", "later.mp4"] {
            let path = root.path().join(name);
            let info = path.metadata()?;
            let stamp = kestrel_wall::seal::create(&File::open(&path)?, &info)?;
            db.execute(
                "INSERT INTO motion_clips SELECT path,camera,start_time,end_time,4,?1,?2,1
                 FROM recordings WHERE path=?3",
                (info.ino(), stamp, name),
            )?;
            if name == "fixture.mp4" {
                std::fs::write(&path, b"edit")?;
                File::open(&path)?.set_modified(info.modified()?)?;
            }
        }
        db.execute(
            "INSERT INTO motion_origins SELECT path,?1 FROM recordings",
            [stream_identity(&cfg.camera[0])],
        )?;
        // Both clips cover t=2. The browser opens the earlier start in
        // a tie, even if SQL visited the later start first.
        let catalog = Catalog::default();
        let page = catalog.list(&cfg, 0, false, Moment::new(2))?;
        let clip = &page["events"][0]["clips"][0];
        assert_eq!(clip["start"], 2.);
        catalog.file(&cfg, 0, false, clip["id"].as_str().unwrap())?;
        Ok(())
    }

    #[test]
    fn conversions_only_share_the_file_version_verified_by_each_session() -> Result<()> {
        let (root, mut cfg) = playback_fixture()?;
        cfg.store = cfg.recordings.clone();
        let cam = &cfg.camera[0];
        let path = root.path().join("fixture.mp4");
        let writer = File::options().read(true).write(true).open(&path)?;
        writer.set_len(3 * 65536)?;
        let info = writer.metadata()?;
        let stamp = kestrel_wall::seal::create(&writer, &info)?;
        let db = rusqlite::Connection::open(root.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE motion_clips(path TEXT PRIMARY KEY,camera TEXT,start_time REAL,end_time REAL,
                 bytes INTEGER,inode INTEGER,modified TEXT,state INTEGER);
             CREATE TABLE motion_origins(path TEXT PRIMARY KEY,source TEXT NOT NULL);",
        )?;
        db.execute(
            "INSERT INTO motion_clips SELECT path,camera,start_time,end_time,?1,?2,?3,1 FROM recordings",
            (info.len(), info.ino(), stamp),
        )?;
        db.execute(
            "INSERT INTO motion_origins SELECT path,?1 FROM recordings",
            [stream_identity(cam)],
        )?;
        let open = || -> Result<PlaybackFile> {
            let catalog = Catalog::default();
            let list = catalog.list(&cfg, 0, false, None)?;
            let id = list["events"][0]["clips"][0]["id"].as_str().unwrap();
            Ok(catalog.file_active(&cfg, 0, false, id, || true)?.0)
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let conversions = Conversions::default();
        let cache = || -> Result<()> {
            let key = Conversions::key(cam, &writer.metadata()?);
            conversions
                .cached_or_convert(key, || true, || Ok(tempfile::tempfile()?))?
                .unwrap();
            Ok(())
        };
        cache()?;
        for _ in 0..2 {
            assert!(conversions
                .compatible(cam, open()?, deadline, || panic!("cache hit staged bytes"))?
                .is_some());
        }

        let before = open()?;
        let fresh_request = open()?;
        let during = open()?;
        let cold = Conversions::default();
        // A competing conversion wins after the initial availability
        // probe. If staging accepts the edit, this would return Ok(None)
        // instead of failing the final identity check.
        let busy = std::cell::OnceCell::new();
        let blocks = std::cell::Cell::new(0);
        let staged = cold.compatible(cam, during, deadline, || {
            blocks.set(blocks.get() + 1);
            if blocks.get() == 2 {
                busy.set(cold.converter.try_lock().unwrap()).unwrap();
                writer.write_all_at(b"changed", 65536).unwrap();
                writer.set_modified(info.modified().unwrap()).unwrap();
            }
            true
        });
        assert!(staged.is_err() && blocks.get() >= 2);
        assert!(cold.compatible.lock().unwrap().is_empty());
        assert!(open().is_err());
        assert!(cold
            .compatible(cam, fresh_request, deadline, || panic!("staged an edit"))
            .is_err());

        // A newer version can already have its own cached rendition. The
        // older verified descriptor must not silently switch to that version.
        cache()?;
        assert!(conversions
            .compatible(cam, before, deadline, || true)
            .is_err());
        Ok(())
    }

    #[tokio::test]
    async fn handles_are_stable_within_one_session_and_private_across_sessions() -> Result<()> {
        let (_archive, cfg) = playback_fixture()?;
        let cfg = Arc::new(cfg);
        let first = Catalog::default();
        let second = Catalog::default();
        let page = first.list(&cfg, 0, true, None)?;
        let a = page["events"][0]["clips"][0]["id"].as_str().unwrap();
        let comparison = second
            .comparison(cfg.clone(), 0, true, 2.0, solo().acquire("reader").unwrap())
            .await
            .unwrap();
        let b = comparison["id"].as_str().unwrap();
        assert_ne!(a, b);
        assert_eq!(
            first
                .comparison(cfg.clone(), 0, true, 2.0, solo().acquire("reader").unwrap())
                .await
                .unwrap()["id"],
            a
        );
        for (catalog, own, other) in [(&first, a, b), (&second, b, a)] {
            for at in [None, Moment::new(2)] {
                let page = catalog.list(&cfg, 0, true, at)?;
                assert_eq!(page["events"][0]["clips"][0]["id"], own);
                assert!(catalog.file(&cfg, 0, true, own).is_ok());
                assert!(catalog.file(&cfg, 0, true, other).is_err());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn canceled_or_timed_out_pages_cannot_evict_the_current_page() -> Result<()> {
        let (_archive, cfg) = playback_fixture()?;
        let catalog = Arc::new(Catalog::default());
        let initial = cfg.clone();
        let page = catalog
            .list_before(
                0,
                Instant::now() + Duration::from_secs(3),
                move |active| Page::build(&initial, 0, true, &EventPage::Latest, active),
                None,
            )
            .await
            .unwrap();
        let id = page["events"][0]["clips"][0]["id"].as_str().unwrap();
        // Even a full, successfully built page must not publish until a
        // requested comparison target is found. Current and recent stay put.
        let empty = Page {
            turn: None,
            events: vec![],
            older: Value::Null,
            newer: Value::Null,
            cursors: vec![],
        };
        assert_eq!(
            catalog.publish(
                0,
                empty,
                Some(Follow {
                    id: id.to_owned(),
                    at: 2.,
                    keep: None
                })
            ),
            Err(StatusCode::CONFLICT)
        );
        assert!(catalog.handles.lock().unwrap().tabs[0]
            .current
            .contains_key(id));
        assert!(catalog.handles.lock().unwrap().tabs[0].recent.is_empty());
        for cancel in [true, false] {
            let worker = catalog.clone();
            let (entered, started) = tokio::sync::oneshot::channel();
            let (release, blocked) = std::sync::mpsc::channel();
            let (finished, done) = tokio::sync::oneshot::channel();
            let wait = if cancel {
                Duration::from_secs(5)
            } else {
                Duration::from_millis(100)
            };
            let task = tokio::spawn(async move {
                worker
                    .list_before(
                        0,
                        Instant::now() + wait,
                        move |active| {
                            let _ = entered.send(());
                            blocked.recv_timeout(Duration::from_secs(3))?;
                            let _ = finished.send(active());
                            Ok(Page {
                                turn: None,
                                events: Vec::new(),
                                older: Value::Null,
                                newer: Value::Null,
                                cursors: Vec::new(),
                            })
                        },
                        None,
                    )
                    .await
            });
            started.await?;
            if cancel {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
            } else {
                assert_eq!(task.await?.unwrap_err(), StatusCode::GATEWAY_TIMEOUT);
            }
            release.send(())?;
            assert!(!done.await?);
            let handles = catalog.handles.lock().unwrap();
            assert!(handles.tabs[0].current.contains_key(id));
            assert!(handles.tabs[0].recent.is_empty());
        }
        assert!(catalog.file(&cfg, 0, true, id).is_ok());
        Ok(())
    }

    #[test]
    fn byte_range_bounds() {
        for (range, result) in [
            ("bytes=0-0", Some((0, 0))),
            ("bytes=2-", Some((2, 7))),
            ("bytes=-2", Some((6, 7))),
            ("bytes=3-10", Some((3, 7))),
            ("bytes=-20", Some((0, 7))),
            ("bytes=8-", None),
            ("bytes=6-3", None),
            ("bytes=0-1,3-5", None),
            ("bytes=-0", None),
            ("bytes=+1-3", None),
            ("bytes=-", None),
            ("other=1-2", None),
        ] {
            assert_eq!(span(range, 8), result);
        }
        assert_eq!(span("bytes=0-", 0), None);
    }
}
