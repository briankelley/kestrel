use anyhow::{ensure, Context, Result};
use nix::fcntl::{openat2, OFlag, OpenHow, ResolveFlag};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use std::{
    fs::{File, Metadata},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

#[derive(Deserialize, Clone)]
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
    #[serde(default)]
    pub motion_only: bool,
    pub retention_hours: Option<u32>,
    pub thumbnails: Option<PathBuf>,
    pub recordings: Option<PathBuf>,
}

#[derive(Deserialize, Clone)]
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

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let data = std::fs::read_to_string(path).context("Cannot open the camera configuration")?;
        Self::parse(&data)
    }
    fn parse(data: &str) -> Result<Self> {
        // Do not include the TOML parser's excerpt. It can expose authentication data.
        let c: Self = toml::from_str(data).map_err(|_| {
            anyhow::anyhow!("Invalid camera configuration. Check the example TOML file.")
        })?;
        c.validate()?;
        Ok(c)
    }
    fn validate(&self) -> Result<()> {
        if let Some(hours) = self.retention_hours {
            ensure!(
                self.motion_only && (1..=8760).contains(&hours),
                "Set motion_only and choose 1 to 8760 hours for event retention"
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

    /// Compare the mounted filesystem with the block device resolved by udev.
    /// A directory left behind on the OS disk must never count as a match.
    pub fn check_store_device(&self, device: u64) -> Result<()> {
        use std::os::unix::fs::FileTypeExt;
        if let Some(uuid) = &self.store_uuid {
            let disk = Path::new("/dev/disk/by-uuid")
                .join(uuid)
                .metadata()
                .context("Recording disk is missing. Check store_uuid and the mount")?;
            ensure!(
                disk.file_type().is_block_device() && disk.rdev() == device,
                "Store is on the wrong filesystem. Check store_uuid and the mount"
            );
        }
        Ok(())
    }

    pub fn native_store(&self) -> Result<&Path> {
        let root = self.store.as_deref().context("No store")?;
        self.check_store_device(root.metadata()?.dev())?;
        Ok(root)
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
    pub camera: usize,
    pub label: String,
    pub thumbnail: Option<PathBuf>,
    pub start: i64,
    pub end: i64,
}

#[derive(Clone)]
pub struct Clip {
    pub path: PathBuf,
    pub start: f64,
    pub end: f64,
    identity: Metadata,
}

pub struct Archive {
    db: Connection,
    root: PathBuf,
    directory: File,
    native: bool,
    pub events: Vec<Event>,
}

enum Listing {
    Imported,
    Motion,
    Footage,
}

impl Archive {
    fn native_index(cfg: &Config) -> Result<(PathBuf, File, Connection)> {
        let root = cfg.native_store()?.canonicalize()?;
        let directory = File::open(&root)?;
        let pinned = directory.metadata()?;
        cfg.check_store_device(pinned.dev())?;
        let index = root.join("index.db");
        let info = index.symlink_metadata()?;
        ensure!(
            info.is_file() && info.dev() == pinned.dev(),
            "Invalid recording index"
        );
        let db = Connection::open_with_flags(
            index,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let current = root.metadata()?;
        ensure!(
            (current.dev(), current.ino()) == (pinned.dev(), pinned.ino()),
            "Recording store changed while opening the index"
        );
        Ok((root, directory, db))
    }

    /// A store may retain playable motion events after switching to continuous recording.
    pub fn has_motion_index(cfg: &Config) -> bool {
        Self::native_index(cfg).is_ok_and(|(_, _, db)| {
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='motion_events' AND type IN ('view','table'))",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(false)
        })
    }

    pub fn motion(cfg: &Config) -> Result<Self> {
        Self::read(cfg, true, Listing::Motion)
    }

    pub fn open(cfg: &Config) -> Result<Self> {
        Self::read(cfg, false, Listing::Imported)
    }
    pub fn footage(cfg: &Config, native: bool) -> Result<Self> {
        Self::read(cfg, native, Listing::Footage)
    }
    fn read(cfg: &Config, native: bool, listing: Listing) -> Result<Self> {
        let (root, directory, db) = if native {
            Self::native_index(cfg)?
        } else {
            let root = cfg
                .recordings
                .as_ref()
                .context("No media directory")?
                .canonicalize()?;
            let directory = File::open(&root)?;
            let index = cfg.archive_db.as_ref().context("No archive")?;
            let db = Connection::open_with_flags(index, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            (root, directory, db)
        };
        let thumbs = cfg.thumbnails.as_ref().and_then(|p| p.canonicalize().ok());
        let sql = match listing {
            Listing::Motion => "SELECT camera,'motion', CAST(start_time AS INTEGER), CAST(end_time + 0.999 AS INTEGER),NULL
                 FROM motion_events ORDER BY start_time DESC LIMIT 5000",
            Listing::Footage =>
            "SELECT camera,'footage',CAST(MIN(start_time) AS INTEGER),CAST(MAX(end_time) AS INTEGER),NULL
             FROM recordings GROUP BY camera, CAST(start_time/300 AS INTEGER)
             ORDER BY MIN(start_time) DESC LIMIT 5000",
            Listing::Imported => "SELECT camera,label,CAST(start_time AS INTEGER),CAST(COALESCE(end_time,start_time+10) AS INTEGER),id
             FROM event ORDER BY start_time DESC LIMIT 5000"
        };
        let mut events = Vec::new();
        {
            let mut stmt = db.prepare(sql)?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let key: String = r.get(0)?;
                if let Some(camera) = cfg.camera.iter().position(|c| c.id == key) {
                    let id: Option<String> = r.get(4)?;
                    let thumbnail = thumbs.as_ref().zip(id).and_then(|(base, id)| {
                        let path = base
                            .join(&key)
                            .join(format!("{id}.webp"))
                            .canonicalize()
                            .ok()?;
                        path.starts_with(base).then_some(path)
                    });
                    events.push(Event {
                        camera,
                        label: r.get(1)?,
                        start: r.get(2)?,
                        end: r.get(3)?,
                        thumbnail,
                    });
                }
            }
        }
        Ok(Self {
            db,
            root,
            directory,
            native,
            events,
        })
    }
    /// Use the same pinned directory for listing, playback and later seeks.
    fn open_media(&self, path: &Path, flags: OFlag) -> Result<File> {
        let relative = path.strip_prefix(&self.root)?;
        let mut resolve = ResolveFlag::RESOLVE_BENEATH | ResolveFlag::RESOLVE_NO_SYMLINKS;
        if self.native {
            resolve |= ResolveFlag::RESOLVE_NO_XDEV;
        }
        let how = OpenHow::new()
            .flags(flags | OFlag::O_CLOEXEC)
            .resolve(resolve);
        Ok(File::from(openat2(&self.directory, relative, how)?))
    }

    /// A later mount or file replacement cannot redirect a cached result.
    pub fn open_clip(&self, clip: &Clip) -> Result<File> {
        let file = self.open_media(&clip.path, OFlag::O_RDONLY | OFlag::O_NONBLOCK)?;
        let now = file.metadata()?;
        let original = &clip.identity;
        ensure!(
            now.is_file()
                && now.dev() == original.dev()
                && now.ino() == original.ino()
                && now.len() == original.len()
                && now.modified()? == original.modified()?,
            "Recording changed after lookup"
        );
        Ok(file)
    }
    pub fn clips(&self, cam: &Camera, from: i64, to: i64) -> Result<Vec<Clip>> {
        self.query_clips(cam, from, to, false)
    }
    pub fn group(&self, cam: &Camera, event: &Event) -> Result<Vec<Clip>> {
        let from = event.start.div_euclid(300) * 300;
        self.query_clips(cam, from, from + 300, true)
    }
    fn query_clips(&self, cam: &Camera, from: i64, to: i64, grouped: bool) -> Result<Vec<Clip>> {
        // In the library each segment belongs to exactly one five-minute group.
        // Events need every overlapping segment, including one already in progress.
        let sql = if grouped {
            "SELECT path,start_time,end_time FROM recordings
             WHERE camera=?1 AND start_time>=?2 AND start_time<?3 ORDER BY start_time"
        } else {
            "SELECT path,start_time,end_time FROM recordings
             WHERE camera=?1 AND end_time>?2 AND start_time<?3 ORDER BY start_time"
        };
        let mut query = self.db.prepare(sql)?;
        let mut rows = query.query((&cam.id, from, to))?;
        let mut clips = Vec::new();
        while let Some(row) = rows.next()? {
            let path: String = row.get(0)?;
            let rel = Path::new(&path)
                .strip_prefix("/media/frigate/recordings")
                .unwrap_or(Path::new(&path));
            let mut path = self.root.join(rel);
            if !self.native {
                let Ok(resolved) = path.canonicalize() else {
                    continue;
                };
                path = resolved;
            }
            let start: f64 = row.get(1)?;
            let end: f64 = row.get(2)?;
            if !start.is_finite()
                || !end.is_finite()
                || start >= end
                || !path.extension().is_some_and(|e| e == "mp4")
            {
                continue;
            }
            let Ok(file) = self.open_media(&path, OFlag::O_PATH) else {
                continue;
            };
            let identity = file.metadata()?;
            if identity.is_file() {
                clips.push(Clip {
                    path,
                    start,
                    end,
                    identity,
                });
            }
        }
        Ok(clips)
    }
    pub fn sample(&self, cam: &Camera) -> Result<PathBuf> {
        let t: i64 = self.db.query_row(
            "SELECT CAST(MAX(start_time) AS INTEGER) FROM recordings
             WHERE camera=? AND end_time-start_time>8",
            [&cam.id],
            |r| r.get(0),
        )?;
        Ok(self
            .clips(cam, t, t + 2)?
            .pop()
            .context("Sample missing")?
            .path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io, os::unix::fs::symlink};

    #[test]
    fn retained_motion_survives_switching_to_continuous_recording() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("store");
        fs::create_dir(&root)?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(root.clone());
        cfg.motion_only = false;
        let index = root.join("index.db");
        assert!(!Archive::has_motion_index(&cfg));
        assert!(!index.exists());
        let db = Connection::open(&index)?;
        db.execute_batch("CREATE TABLE recordings(camera,path,start_time,end_time)")?;
        assert!(!Archive::has_motion_index(&cfg));
        db.execute_batch(
            "CREATE VIEW motion_events AS SELECT camera,start_time,end_time FROM recordings;
             INSERT INTO recordings VALUES ('gate','motion-a.mp4',100,110);",
        )?;
        drop(db);
        fs::write(root.join("motion-a.mp4"), "first")?;
        assert!(Archive::has_motion_index(&cfg));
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
