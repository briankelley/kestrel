//! Read only desktop annotations on the same native recording disk.
use super::{stream_identity, Archive, Camera};
use anyhow::{ensure, Result};
use rusqlite::OptionalExtension;

#[derive(Clone, Debug)]
pub struct Bookmark {
    pub id: i64,
    pub generation: Option<[u8; 16]>,
    pub camera: Option<usize>,
    pub camera_id: String,
    pub pinned: usize,
    pub playable: Option<f64>,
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

impl Archive {
    pub fn classifier(&self, camera: &Camera) -> Result<Option<Classifier>> {
        ensure!(
            self.identity.native && self.stream.is_none(),
            "Native desktop required"
        );
        Ok(self.db.query_row(
            "SELECT threshold,substr(status,1,100),CAST(last_seen AS INTEGER) FROM kestrel_classifiers
             WHERE camera=?1 AND source=?2",(&camera.id,stream_identity(camera)),|r|Ok(Classifier{
              threshold:r.get(0)?,status:r.get(1)?,last_seen:r.get(2)?
            })).optional()?)
    }
    pub fn bookmarks(&self, cameras: &[Camera]) -> Result<Vec<Bookmark>> {
        ensure!(
            self.identity.native && self.stream.is_none(),
            "Native desktop required"
        );
        // Keep the generation and the rows in one snapshot. Older catalogs
        // remain readable but cannot supply a bound protection or removal.
        let snapshot = self.db.unchecked_transaction()?;
        let generation = if snapshot.table_exists(Some("main"), "kestrel_notebook")? {
            snapshot
                .query_row(
                    "SELECT generation FROM main.kestrel_notebook WHERE id=1",
                    [],
                    |row| row.get(0),
                )
                .optional()?
        } else {
            None
        };
        let mut statement = snapshot.prepare(
            "SELECT id,camera,start_time,end_time,substr(title,1,120),protected,
            (SELECT COUNT(*) FROM recordings r WHERE r.camera=b.camera AND
                r.end_time>b.start_time AND r.start_time<b.end_time),
            (SELECT COUNT(*) FROM kestrel_protected WHERE bookmark_id=b.id),
            (SELECT MIN(MAX(r.start_time,b.start_time)) FROM recordings r WHERE r.camera=b.camera AND
                r.end_time>b.start_time AND r.start_time<b.end_time)
            FROM kestrel_bookmarks b ORDER BY id DESC",
        )?;
        let mut rows = statement.query([])?;
        let mut list = Vec::new();
        while let Some(r) = rows.next()? {
            let name = r.get_ref(1)?.as_str()?;
            let camera = cameras.iter().position(|c| c.id == name);
            list.push(Bookmark {
                id: r.get(0)?,
                generation,
                camera,
                start: r.get(2)?,
                end: r.get(3)?,
                title: r.get(4)?,
                protected: r.get(5)?,
                clips: r.get(6)?,
                pinned: r.get(7)?,
                playable: r.get(8)?,
                camera_id: name.to_owned(),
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
    fn keep_retired_holds_visible_and_jump_to_first_actual_overlap() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(dir.path().to_owned());
        let db = rusqlite::Connection::open(dir.path().join("index.db"))?;
        db.execute_batch("CREATE TABLE recordings(camera,start_time,end_time,path);
            CREATE TABLE kestrel_protected(path,bookmark_id);
            CREATE TABLE kestrel_bookmarks(id,camera,title,start_time,end_time,protected);
            INSERT INTO recordings VALUES ('gate',11.25,15,'a'),('gate',15,16,'b'),('gate',19,21,'c'),
                ('old',11,14,'d');
            INSERT INTO kestrel_protected VALUES ('d',2);
            INSERT INTO kestrel_bookmarks VALUES (1,'gate','Arrived',10,15,0),
                (2,'old','Old camera',11,12,1),(3,'gate','Left',15.5,19,0),(4,'gate','Expired',16,19,0);")?;
        let items = Archive::motion_reader(&cfg)?.bookmarks(&cfg.camera)?;
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].playable, None);
        assert_eq!(items[1].playable, Some(15.5));
        assert_eq!(
            (items[2].camera, items[2].pinned, items[2].protected),
            (None, 1, true)
        );
        assert_eq!((items[3].playable, items[3].clips), (Some(11.25), 1));
        Ok(())
    }
}
