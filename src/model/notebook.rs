//! Read only desktop annotations on the same native recording disk.
use super::{stream_identity, Archive, Camera};
use anyhow::{ensure, Result};
use rusqlite::OptionalExtension;

#[derive(Clone, Debug)]
pub struct Bookmark {
    pub id: i64,
    pub camera: usize,
    pub start: f64,
    pub end: f64,
    pub title: String,
    pub protected: bool,
    pub clips: usize,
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
        ensure!(
            self.identity.native && self.stream.is_none(),
            "Native desktop required"
        );
        let mut statement = self.db.prepare(
            "SELECT id,camera,start_time,end_time,substr(title,1,120),protected,
            (SELECT COUNT(*) FROM recordings r
               WHERE r.camera COLLATE BINARY=b.camera AND typeof(r.camera)='text'
                AND r.end_time>b.start_time AND r.start_time<b.end_time)
            FROM kestrel_bookmarks b ORDER BY id DESC",
        )?;
        let mut rows = statement.query([])?;
        let mut list = Vec::new();
        while let Some(r) = rows.next()? {
            let name = r.get_ref(1)?.as_str()?;
            let Some(camera) = cameras.iter().position(|c| c.id == name) else {
                continue;
            };
            list.push(Bookmark {
                id: r.get(0)?,
                camera,
                start: r.get(2)?,
                end: r.get(3)?,
                title: r.get(4)?,
                protected: r.get(5)?,
                clips: r.get(6)?,
            });
        }
        Ok(list)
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
}
