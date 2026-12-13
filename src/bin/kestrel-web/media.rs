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
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

const MAX_CLIPS: usize = 512;
const MAX_EVENTS: usize = 50;
#[derive(Default)]
pub struct Catalog {
    by_camera: Mutex<HashMap<usize, HashMap<String, Clip>>>,
    compatible: Mutex<VecDeque<Conversion>>,
    converter: Mutex<()>,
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

    pub fn compatible(&self, cam: &Camera, id: &str, source: File) -> Result<Option<File>> {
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
        self.cached_or_convert(key, || super::compat::convert(&source, cam))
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
                hash.update(clip.path.as_os_str().as_encoded_bytes());
                let id = format!("{:x}", hash.finalize());
                clips.push(json!({"id":id,"start":clip.start,"end":clip.end}));
                index.insert(id, clip);
                remaining -= 1;
            }
            if !clips.is_empty() {
                clips.reverse();
                events.push(json!({"start":event.start,"end":event.end,"clips":clips}));
            }
        }
        self.by_camera
            .lock()
            .map_err(|_| anyhow::anyhow!("Archive unavailable"))?
            .insert(camera, index);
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

pub async fn stream(
    file: File,
    filename: &str,
    headers: &HeaderMap,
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
            file.take(size),
            64 * 1024,
        )))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;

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
