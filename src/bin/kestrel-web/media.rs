//! Opaque, per-camera playback handles. A client never submits a path.
//! Reopen clips through the same verified directory and identity checks as GTK.
use anyhow::{Context, Result};
use axum::{
    body::Body,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use kestrel_wall::model::{stream_identity, Archive, Camera, Clip, Config, Moment};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

// A slow client must leave room for another account to seek and download.
// Grants are immutable until restart. Never key the map by client input.
const DOWNLOADS: usize = 4;
pub(super) struct Downloads {
    shared: Arc<Semaphore>,
    accounts: HashMap<String, Arc<Semaphore>>,
}

pub(super) struct Lease {
    _shared: OwnedSemaphorePermit,
    _account: OwnedSemaphorePermit,
}

impl Downloads {
    pub(super) fn new<'a>(names: impl ExactSizeIterator<Item = &'a String>) -> Self {
        let limit = if names.len() == 1 {
            DOWNLOADS
        } else {
            DOWNLOADS / 2
        };
        Self {
            shared: Arc::new(Semaphore::new(DOWNLOADS)),
            accounts: names
                .map(|name| (name.clone(), Arc::new(Semaphore::new(limit))))
                .collect(),
        }
    }

    pub(super) fn acquire(&self, name: &str) -> Result<Lease, StatusCode> {
        let take = |slots: &Arc<Semaphore>| {
            slots
                .clone()
                .try_acquire_owned()
                .map_err(|_| StatusCode::TOO_MANY_REQUESTS)
        };
        Ok(Lease {
            _account: take(self.accounts.get(name).ok_or(StatusCode::UNAUTHORIZED)?)?,
            _shared: take(&self.shared)?,
        })
    }
}

const MAX_CLIPS: usize = 512;
const MAX_EVENTS: usize = 50;
/// One bounded catalog per active browser session, across all its cameras.
/// Looking up different days in another session cannot evict this page.
#[derive(Default)]
pub struct Catalog {
    handles: Mutex<Handles>,
}

#[derive(Default)]
pub struct Conversions {
    compatible: Mutex<VecDeque<Conversion>>,
    converter: Mutex<()>,
}

struct Handle {
    camera: usize,
    clip: Clip,
}

#[derive(Default)]
struct Handles {
    current: HashMap<String, Handle>,
    recent: VecDeque<(String, Handle)>,
}

impl Handles {
    // Retain one more page's worth of displaced handles for in-progress
    // playback while a refresh or a second tab replaces this page.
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

    fn get(&self, camera: usize, id: &str) -> Option<&Clip> {
        let entry = self.current.get(id).or_else(|| {
            self.recent
                .iter()
                .find(|(key, _)| key == id)
                .map(|(_, entry)| entry)
        })?;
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

    pub fn compatible(
        &self,
        cam: &Camera,
        id: &str,
        source: File,
        deadline: Instant,
    ) -> Result<Option<File>> {
        // Called only after access and file identity are checked, even on
        // cache hits. Serialize fallbacks off the HTTP runtime. A browser can
        // then seek with byte ranges without repeating a costly conversion.
        let m = source.metadata()?;
        let key = format!(
            "{}-{}-{id}-{}-{}-{}-{}-{}",
            cam.id,
            stream_identity(cam),
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime(),
            m.mtime_nsec()
        );
        self.cached_or_convert(key, || super::compat::convert(&source, cam, deadline))
    }

    // A conversion can take seconds. Keep cached seeks and original clips
    // responsive, and leave other readers available for ordinary playback.
    fn cached_or_convert(
        &self,
        key: String,
        convert: impl FnOnce() -> Result<File>,
    ) -> Result<Option<File>> {
        let mut cache = self
            .compatible
            .lock()
            .map_err(|_| anyhow::anyhow!("Unavailable"))?;
        let entry = if let Some(i) = cache.iter().position(|v| v.key == key) {
            let mut hit = cache.remove(i).context("Missing entry")?;
            hit.accessed = Instant::now();
            hit
        } else {
            let _guard = match self.converter.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::WouldBlock) => return Ok(None),
                Err(_) => anyhow::bail!("Conversion unavailable"),
            };
            drop(cache);
            let file = convert()?;
            cache = self
                .compatible
                .lock()
                .map_err(|_| anyhow::anyhow!("Unavailable"))?;
            Conversion {
                key,
                file,
                accessed: Instant::now(),
            }
        };
        // Reopen instead of sharing offsets between simultaneous range reads.
        let output = File::open(format!("/proc/self/fd/{}", entry.file.as_raw_fd()))?;
        cache.push_front(entry);
        cache.truncate(3);
        Ok(Some(output))
    }
}

impl Catalog {
    pub fn list(
        &self,
        cfg: &Config,
        camera: usize,
        sample: bool,
        at: Option<Moment>,
    ) -> Result<Value> {
        let cam = cfg.camera.get(camera).context("Missing camera")?;
        let archive = Archive::camera_events_near(cfg, !sample, camera, MAX_EVENTS, at)?;
        let mut events = Vec::new();
        let mut index = HashMap::new();
        let mut remaining = MAX_CLIPS;
        for event in archive
            .events
            .iter()
            .filter(|e| e.camera == camera)
            .take(MAX_EVENTS)
        {
            if remaining == 0 {
                break;
            }
            let mut clips = Vec::new();
            // Bound the amount of work for a continuously moving camera.
            let mut selected = if let Some(at) = at {
                let mut nearby = archive.event_near(cam, event, at)?;
                if nearby.len() > remaining {
                    nearby.sort_by(|a, b| {
                        at.distance(a)
                            .total_cmp(&at.distance(b))
                            .then_with(|| b.start.total_cmp(&a.start))
                    });
                    nearby.truncate(remaining);
                    nearby.sort_by(|a, b| a.start.total_cmp(&b.start));
                }
                nearby
            } else {
                archive.event_tail(cam, event, 3600)?
            };
            let skip = selected.len().saturating_sub(remaining);
            for clip in selected.drain(skip..) {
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
                hash.update(clip.path.as_os_str().as_encoded_bytes());
                let id = format!("{:x}", hash.finalize());
                clips.push(json!({"id":id,"start":clip.start,"end":clip.end}));
                index.insert(id, Handle { camera, clip });
                remaining -= 1;
            }
            if !clips.is_empty() {
                events.push(json!({
                    "id": event.id, "duration": event.duration,
                    "start": event.start, "end": event.end, "clips": clips,
                }));
            }
        }
        if at.is_some() {
            // The index prioritized proximity before applying the limit.
            // Retain the wall's usual newest-first presentation.
            events.sort_by_key(|event| std::cmp::Reverse(event["start"].as_i64()));
        }
        self.handles
            .lock()
            .map_err(|_| anyhow::anyhow!("Archive unavailable"))?
            .publish(index);
        Ok(json!({"events":events}))
    }

    pub fn file(
        &self,
        cfg: &Config,
        camera: usize,
        sample: bool,
        id: &str,
    ) -> Result<(File, String)> {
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
        let file = archive.open_clip(&clip)?;
        let millis = (clip.start * 1000.).round() as i64;
        let when =
            glib::DateTime::from_unix_utc(millis.div_euclid(1000))?.format("%Y%m%dT%H%M%S")?;
        let name = format!(
            "kestrel-{}-{when}.{:03}Z.mp4",
            cfg.camera[camera].id,
            millis.rem_euclid(1000)
        );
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
fn download_body<R: Read + Send + 'static>(file: R, bytes: u64, permit: Lease) -> Body {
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
                let n = remaining.min(64 * 1024);
                let mut data = vec![0; n as usize];
                file.read_exact(&mut data)?;
                Ok(Some((data, (file, remaining - n, permit))))
            });
            tokio::time::timeout(timeout, read)
                .await
                .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??
        },
    ))
}

pub fn stream(
    mut file: File,
    filename: &str,
    headers: &HeaderMap,
    permit: Lease,
) -> Result<Response, StatusCode> {
    let len = file.metadata().map_err(|_| StatusCode::NOT_FOUND)?.len();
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
        .body(download_body(file, size, permit))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn solo() -> Downloads {
        Downloads::new(["reader".to_owned()].iter())
    }

    #[test]
    fn one_account_cannot_exhaust_a_shared_server() {
        let slots = Downloads::new(["first".into(), "second".into(), "third".into()].iter());
        let one = slots.acquire("first").unwrap();
        let _two = slots.acquire("first").unwrap();
        assert!(matches!(
            slots.acquire("first"),
            Err(StatusCode::TOO_MANY_REQUESTS)
        ));
        let _three = slots.acquire("second").unwrap();
        let _four = slots.acquire("second").unwrap();
        assert!(matches!(
            slots.acquire("third"),
            Err(StatusCode::TOO_MANY_REQUESTS)
        ));
        assert!(matches!(
            slots.acquire("unknown"),
            Err(StatusCode::UNAUTHORIZED)
        ));
        drop(one);
        let _next = slots.acquire("third").unwrap();
        assert_eq!(slots.shared.available_permits(), 0);
        assert_eq!(slots.accounts["third"].available_permits(), 1);
    }

    #[tokio::test]
    async fn downloads_hold_a_slot_until_eof_or_disconnect() -> Result<()> {
        let slots = solo();
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), b"bytes")?;
        let open = |headers: &HeaderMap| {
            stream(
                file.reopen().unwrap(),
                "clip.mp4",
                headers,
                slots.acquire("reader").unwrap(),
            )
            .unwrap()
        };
        let response = open(&HeaderMap::new());
        assert_eq!(slots.shared.available_permits(), DOWNLOADS - 1);
        assert_eq!(slots.accounts["reader"].available_permits(), DOWNLOADS - 1);
        drop(response);
        assert_eq!(slots.shared.available_permits(), DOWNLOADS);
        assert_eq!(slots.accounts["reader"].available_permits(), DOWNLOADS);

        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, "bytes=2-".parse()?);
        let body = open(&headers).into_body();
        assert_eq!(slots.shared.available_permits(), DOWNLOADS - 1);
        assert_eq!(slots.accounts["reader"].available_permits(), DOWNLOADS - 1);
        assert_eq!(axum::body::to_bytes(body, 16).await?.as_ref(), b"tes");
        assert_eq!(slots.shared.available_permits(), DOWNLOADS);
        assert_eq!(slots.accounts["reader"].available_permits(), DOWNLOADS);
        headers.insert(header::RANGE, "bytes=99-".parse()?);
        let response = open(&headers);
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(slots.shared.available_permits(), DOWNLOADS);
        assert_eq!(slots.accounts["reader"].available_permits(), DOWNLOADS);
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
        assert_eq!(slots.shared.available_permits(), DOWNLOADS - 1);
        assert_eq!(slots.accounts["reader"].available_permits(), DOWNLOADS - 1);
        release.send(())?;
        for pool in [&slots.shared, &slots.accounts["reader"]] {
            let _all =
                tokio::time::timeout(Duration::from_secs(2), pool.acquire_many(DOWNLOADS as u32))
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
            assert_eq!(slots.shared.available_permits(), DOWNLOADS);
            assert_eq!(slots.accounts["reader"].available_permits(), DOWNLOADS);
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
            let result = worker.cached_or_convert("slow".into(), || {
                let _ = started.send(());
                resume.recv_timeout(Duration::from_secs(5))?;
                Ok(tempfile::tempfile()?)
            });
            let _ = finished.send(());
            result.map_err(|_| StatusCode::UNSUPPORTED_MEDIA_TYPE)
        })
        .await;
        assert_eq!(result.unwrap_err(), StatusCode::GATEWAY_TIMEOUT);
        start.await?;
        assert!(catalog
            .cached_or_convert("other".into(), || panic!("converter over capacity"))?
            .is_none());
        release.send(())?;
        done.await?;
        assert!(catalog
            .cached_or_convert("other".into(), || Ok(tempfile::tempfile()?))?
            .is_some());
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
        let mut first = catalog.cached_or_convert("first".into(), make)?.unwrap();
        let mut b = [0; 1];
        first.read_exact(&mut b)?;
        assert_eq!(&b, b"f");
        let result = catalog.cached_or_convert("second".into(), || {
            assert!(catalog
                .cached_or_convert("third".into(), || panic!("two concurrent conversions"))?
                .is_none());
            let mut seek = catalog
                .cached_or_convert("first".into(), || panic!("lost cache"))?
                .unwrap();
            seek.read_exact(&mut b)?;
            assert_eq!(&b, b"f");
            make()
        })?;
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
            assert_eq!(
                event.get("id"),
                Some(&if sample { json!("gate") } else { Value::Null })
            );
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
