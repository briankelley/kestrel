//! Read only desktop annotations on the same native recording disk.
use super::{stream_identity, Archive, ArchiveIdentity, Camera, Clip, ClipQuery};
use anyhow::{ensure, Result};
use rusqlite::OptionalExtension;
use std::{fs::File, ops::Range, os::unix::fs::MetadataExt};

/// Even a byte-for-byte copy of the catalog is a different source.
/// Older stores have no recorder generation but still bind both files.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BookmarkSource {
    archive: ArchiveIdentity,
    generation: Option<[u8; 16]>,
}

impl ArchiveIdentity {
    pub fn is_native(self) -> bool {
        self.native
    }
}

impl BookmarkSource {
    pub fn generation(self) -> Option<[u8; 16]> {
        self.generation
    }
}

#[derive(Clone, Debug)]
pub struct Bookmark {
    archive: ArchiveIdentity,
    pub id: i64,
    pub generation: Option<[u8; 16]>,
    pub camera: Option<usize>,
    pub camera_id: String,
    pub pinned: usize,
    pub start: f64,
    pub end: f64,
    pub title: String,
    pub protected: bool,
    /// Specific hold shown in this snapshot. Older archives stay readable.
    pub activation: Option<[u8; 16]>,
    /// Matching index rows. Only opening the media verifies availability.
    pub clips: usize,
}

impl Bookmark {
    pub fn source(&self) -> BookmarkSource {
        BookmarkSource {
            archive: self.archive,
            generation: self.generation,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Classifier {
    pub threshold: u8,
    pub status: String,
    pub last_seen: Option<i64>,
}

impl Classifier {
    pub const NO_SAMPLES: &'static str =
        "Object labels unavailable. This archive cannot supply motion samples.";

    pub fn supports_samples(db: &rusqlite::Connection) -> bool {
        super::marks::available(db)
    }
}

impl Archive {
    pub fn classifier(&self, camera: &Camera) -> Result<Option<Classifier>> {
        ensure!(
            self.identity.native && self.stream.is_none(),
            "Native desktop required"
        );
        let supported = Classifier::supports_samples(&self.db);
        Ok(self
            .db
            .query_row(
                "SELECT threshold,substr(status,1,100),CAST(last_seen AS INTEGER)
             FROM main.kestrel_classifiers WHERE camera=?1 AND source=?2",
                (&camera.id, stream_identity(camera)),
                |r| {
                    Ok(Classifier {
                        threshold: r.get(0)?,
                        status: if supported {
                            r.get(1)?
                        } else {
                            Classifier::NO_SAMPLES.into()
                        },
                        last_seen: if supported { r.get(2)? } else { None },
                    })
                },
            )
            .optional()?)
    }
    pub fn bookmarks(&self, cameras: &[Camera]) -> Result<Vec<Bookmark>> {
        Ok(self.bookmark_snapshot(cameras)?.1)
    }

    pub fn bookmark_source(&self) -> Result<BookmarkSource> {
        ensure!(
            self.identity.native && self.stream.is_none(),
            "Native desktop required"
        );
        let generation = if self.db.table_exists(Some("main"), "kestrel_notebook")? {
            self.db
                .query_row(
                    "SELECT generation FROM main.kestrel_notebook WHERE id=1",
                    [],
                    |row| row.get(0),
                )
                .optional()?
        } else {
            None
        };
        // A renamed SQLite handle can still read the old generation and
        // recordings. Recheck both names at the configured location after
        // reading generation, including a profile directory link retarget.
        let directory = self.configured_root.metadata()?;
        ensure!(
            (directory.dev(), directory.ino()) == self.identity.directory,
            super::LookupFailure::ArchiveChanged
        );
        let catalog = self.configured_root.join("index.db").symlink_metadata()?;
        ensure!(
            (catalog.dev(), catalog.ino()) == self.identity.catalog,
            super::LookupFailure::ArchiveChanged
        );
        Ok(BookmarkSource {
            archive: self.identity,
            generation,
        })
    }

    /// Creation needs the same catalog binding even when the list is empty.
    pub fn bookmark_snapshot(
        &self,
        cameras: &[Camera],
    ) -> Result<(Option<[u8; 16]>, Vec<Bookmark>)> {
        let (source, items) = self.bound_bookmarks(cameras)?;
        Ok((source.generation, items))
    }

    /// Return both catalog identity and recorder generation, even for an empty list.
    pub fn bound_bookmarks(&self, cameras: &[Camera]) -> Result<(BookmarkSource, Vec<Bookmark>)> {
        // Keep the generation and the rows in one snapshot. Older catalogs
        // remain readable but cannot supply a bound protection or removal.
        let snapshot = self.db.unchecked_transaction()?;
        let source = self.bookmark_source()?;
        let activation = if snapshot.table_exists(Some("main"), "kestrel_hold_tokens")? {
            "(SELECT activation FROM main.kestrel_hold_tokens
              WHERE bookmark_id=b.id AND typeof(activation)='blob' AND length(activation)=16)"
        } else {
            "NULL"
        };
        let mut statement = snapshot.prepare(&format!(
            "SELECT id,camera,start_time,end_time,substr(title,1,120),protected,
            (SELECT COUNT(*) FROM recordings r
               WHERE r.camera COLLATE BINARY=b.camera AND typeof(r.camera)='text'
                AND r.end_time>b.start_time AND r.start_time<b.end_time),
            (SELECT COUNT(*) FROM kestrel_protected WHERE bookmark_id=b.id), {activation}
            FROM kestrel_bookmarks b ORDER BY id DESC",
        ))?;
        let mut rows = statement.query([])?;
        let mut list = Vec::new();
        while let Some(r) = rows.next()? {
            let name = r.get_ref(1)?.as_str()?;
            let camera = cameras.iter().position(|c| c.id == name);
            list.push(Bookmark {
                archive: source.archive,
                id: r.get(0)?,
                generation: source.generation,
                camera,
                start: r.get(2)?,
                end: r.get(3)?,
                title: r.get(4)?,
                protected: r.get(5)?,
                clips: r.get(6)?,
                pinned: r.get(7)?,
                activation: r.get(8)?,
                camera_id: name.to_owned(),
            });
        }
        Ok((source, list))
    }

    /// Resolve the saved interval at playback time. Retention can remove a
    /// file or its row while the notebook is open. Check candidates in order
    /// without hashing every recording while merely listing bookmarks.
    pub fn open_bookmark(
        &self,
        camera: &Camera,
        window: Range<f64>,
        active: impl Fn() -> bool,
    ) -> Result<Option<(Clip, File)>> {
        self.select_bookmark(camera, window, active, |clip, file| Ok(Some((clip, file))))
    }

    /// Check each opened overlap against the caller's live context while
    /// preserving the original candidate cursor. None advances to the next.
    pub fn select_bookmark<T>(
        &self,
        camera: &Camera,
        window: Range<f64>,
        active: impl Fn() -> bool,
        mut select: impl FnMut(Clip, File) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        ensure!(
            self.identity.native && self.stream.is_none(),
            "Native desktop required"
        );
        ensure!(
            window.start.is_finite() && window.end.is_finite() && window.start < window.end,
            "Invalid bookmark window"
        );
        self.scan_clips(
            camera,
            window,
            ClipQuery::Bookmark,
            false,
            &active,
            |journal, row| {
                let Some(clip) = self.checked_media(camera, journal, false, row, false)? else {
                    return Ok(None);
                };
                if clip.metadata().len() == 0 {
                    return Ok(None);
                }
                let file = self.open_clip_active(&clip, &active);
                ensure!(active(), "Bookmark lookup canceled");
                match file {
                    Ok(file) => select(clip, file),
                    Err(error) if error.is::<rusqlite::Error>() => Err(error),
                    Err(_) => Ok(None),
                }
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Config;
    use std::path::Path;

    #[test]
    fn bookmark_counts_exclude_other_camera_spellings_and_numeric_keys() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(dir.path().to_owned());
        cfg.camera[1].id = "01".into();
        let db = rusqlite::Connection::open(dir.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE recordings(camera NUMERIC COLLATE NOCASE,start_time,end_time);
             CREATE TABLE kestrel_protected(path,bookmark_id);
             CREATE TABLE kestrel_bookmarks(id,camera TEXT,title,start_time,end_time,protected);
             INSERT INTO recordings VALUES ('gate',1,2),('GATE',2,3),(1,3,4);
             INSERT INTO kestrel_bookmarks VALUES
                (1,'gate','Exact',1,4,0),(2,'01','Numeric alias',1,4,0);",
        )?;
        let archive = Archive::motion_reader(&cfg)?;
        let items = archive.bookmarks(&cfg.camera)?;
        assert_eq!(items[0].clips, 0);
        assert_eq!(items[1].clips, 1);
        Ok(())
    }

    #[test]
    fn keep_retired_holds_visible_and_resolve_overlap_only_when_opened() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(dir.path().to_owned());
        let db = rusqlite::Connection::open(dir.path().join("index.db"))?;
        db.execute_batch("CREATE TABLE recordings(camera,start_time,end_time,path);
            CREATE TABLE kestrel_protected(path,bookmark_id);
            CREATE TABLE kestrel_bookmarks(id,camera,title,start_time,end_time,protected);
            INSERT INTO recordings VALUES ('gate',11.25,15,'a.mp4'),('gate',15,16,'b.mp4'),('gate',19,21,'c.mp4'),
                ('old',11,14,'d');
            INSERT INTO kestrel_protected VALUES ('d',2);
            INSERT INTO kestrel_bookmarks VALUES (1,'gate','Arrived',10,15,0),
                (2,'old','Old camera',11,12,1),(3,'gate','Left',15.5,19,0),(4,'gate','Expired',16,19,0);")?;
        for name in ["a.mp4", "b.mp4", "c.mp4"] {
            std::fs::write(dir.path().join(name), name)?;
        }
        let archive = Archive::motion_reader(&cfg)?;
        let items = archive.bookmarks(&cfg.camera)?;
        let first = |entry: &Bookmark| -> Result<Option<f64>> {
            Ok(archive
                .open_bookmark(&cfg.camera[0], entry.start..entry.end, || true)?
                .map(|(clip, _)| entry.start.max(clip.start)))
        };
        assert_eq!(items.len(), 4);
        assert!(items.iter().all(|b| b.activation.is_none()));
        assert_eq!(items[0].clips, 0);
        assert_eq!(first(&items[0])?, None);
        assert_eq!(first(&items[1])?, Some(15.5));
        assert_eq!(
            (items[2].camera, items[2].pinned, items[2].protected),
            (None, 1, true)
        );
        assert_eq!((first(&items[3])?, items[3].clips), (Some(11.25), 1));
        std::fs::remove_file(dir.path().join("a.mp4"))?;
        let missing = archive.bookmarks(&cfg.camera)?.remove(3);
        assert_eq!(missing.clips, 1);
        assert_eq!(first(&missing)?, None);
        db.execute("DELETE FROM recordings WHERE path='a.mp4'", [])?;
        assert_eq!(first(&items[3])?, None);
        let camera = &cfg.camera[0];
        assert!(archive.open_bookmark(camera, 10.0..19., || false).is_err());
        assert!(Archive::stream_reader(&cfg, 0)?
            .open_bookmark(camera, 10.0..19., || true)
            .is_err());
        Ok(())
    }
}
