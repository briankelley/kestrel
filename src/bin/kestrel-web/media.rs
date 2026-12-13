//! Opaque, per-camera playback handles. A client never submits a path.
//! Reopen clips through the same verified directory and identity checks as GTK.
use anyhow::{Context, Result};
use axum::{
    body::Body,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use kestrel_wall::model::{stream_identity, Archive, Camera, Clip, Config};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io::SeekFrom,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    pin::Pin,
    sync::Mutex,
    task::{Context as TaskContext, Poll},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncSeekExt, ReadBuf},
    sync::OwnedSemaphorePermit,
};
use tokio_util::io::ReaderStream;

const MAX_CLIPS: usize = 512;
const MAX_EVENTS: usize = 50;
#[derive(Default)]
pub struct Catalog {
    by_camera: Mutex<HashMap<usize, Handles>>,
    compatible: Mutex<VecDeque<Conversion>>,
    converter: Mutex<()>,
}

#[derive(Default)]
struct Handles {
    current: HashMap<String, Clip>,
    recent: VecDeque<(String, Clip)>,
}

impl Handles {
    // Retain one more page's worth of displaced handles. Repeated refreshes
    // of the same page must not evict another viewer's in-progress playback.
    fn publish(&mut self, index: HashMap<String, Clip>) {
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

    fn get(&self, id: &str) -> Option<&Clip> {
        self.current.get(id).or_else(|| {
            self.recent
                .iter()
                .find(|(key, _)| key == id)
                .map(|(_, clip)| clip)
        })
    }
}

struct Conversion {
    key: String,
    file: File,
    accessed: Instant,
}

impl Catalog {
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

    pub fn list(&self, cfg: &Config, camera: usize, sample: bool) -> Result<Value> {
        let cam = cfg.camera.get(camera).context("Missing camera")?;
        let archive = Archive::camera_events(cfg, !sample, camera, MAX_EVENTS)?;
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
            for clip in archive
                .event_tail(cam, event, 3600)?
                .into_iter()
                .rev()
                .take(remaining)
            {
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
                index.insert(id, clip);
                remaining -= 1;
            }
            if !clips.is_empty() {
                clips.reverse();
                events.push(json!({
                    "id": event.id, "duration": event.duration,
                    "start": event.start, "end": event.end, "clips": clips,
                }));
            }
        }
        self.by_camera
            .lock()
            .map_err(|_| anyhow::anyhow!("Archive unavailable"))?
            .entry(camera)
            .or_default()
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
            .by_camera
            .lock()
            .ok()
            .and_then(|idx| idx.get(&camera)?.get(id).cloned())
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

// ReaderStream drops this on EOF, read error or client disconnect, even
// when the client cancels without polling the body once.
struct Download {
    file: tokio::fs::File,
    _permit: OwnedSemaphorePermit,
}

impl AsyncRead for Download {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.file).poll_read(cx, buf)
    }
}

pub async fn stream(
    file: File,
    filename: &str,
    headers: &HeaderMap,
    permit: OwnedSemaphorePermit,
) -> Result<Response, StatusCode> {
    let mut file = tokio::fs::File::from_std(file);
    let len = file
        .metadata()
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?
        .len();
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
            .await
            .map_err(|_| StatusCode::NOT_FOUND)?;
        size = last - first + 1;
        builder = builder
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {first}-{last}/{len}"));
    }
    builder
        .header(header::CONTENT_LENGTH, size)
        .body(Body::from_stream(ReaderStream::with_capacity(
            Download {
                file,
                _permit: permit,
            }
            .take(size),
            64 * 1024,
        )))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn downloads_hold_a_slot_until_eof_or_disconnect() -> Result<()> {
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), b"bytes")?;
        let open = async |headers: &HeaderMap| {
            stream(
                file.reopen().unwrap(),
                "clip.mp4",
                headers,
                slots.clone().try_acquire_owned().unwrap(),
            )
            .await
            .unwrap()
        };
        let response = open(&HeaderMap::new()).await;
        assert_eq!(slots.available_permits(), 0);
        drop(response);
        assert_eq!(slots.available_permits(), 1);

        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, "bytes=2-".parse()?);
        let body = open(&headers).await.into_body();
        assert_eq!(slots.available_permits(), 0);
        assert_eq!(axum::body::to_bytes(body, 16).await?.as_ref(), b"tes");
        assert_eq!(slots.available_permits(), 1);
        headers.insert(header::RANGE, "bytes=99-".parse()?);
        let response = open(&headers).await;
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(slots.available_permits(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn stalled_conversion_expires_the_request_but_keeps_its_slot() -> Result<()> {
        let catalog = Arc::new(Catalog::default());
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
        let catalog = Catalog::default();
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
            let list = catalog.list(&cfg, 0, sample)?;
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
                catalog.list(&changed, 0, sample)?["events"]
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
