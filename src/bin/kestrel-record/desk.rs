//! The recording writer remains the only owner of changes to the native index.
//! A bookmark describes a time range. A hold protects the exact files already
//! published in that range, never a future replacement or synthetic gap.
use super::{objects::Objects, Config, Store};
use anyhow::{ensure, Result};
use kestrel_wall::{
    activity::desk::{Action, Answer, Desk},
    model::stream_identity,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior};

pub(super) fn tables(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS kestrel_bookmarks(
            id INTEGER PRIMARY KEY AUTOINCREMENT, camera TEXT NOT NULL, title TEXT NOT NULL,
            start_time REAL NOT NULL, end_time REAL NOT NULL, protected INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS kestrel_protected(
            path TEXT NOT NULL, bookmark_id INTEGER NOT NULL,
            PRIMARY KEY(path,bookmark_id)) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS kestrel_by_bookmark ON kestrel_protected(bookmark_id);
         CREATE TABLE IF NOT EXISTS kestrel_classifiers(
            camera TEXT PRIMARY KEY, source TEXT NOT NULL, threshold INTEGER NOT NULL,
            status TEXT, last_seen REAL);
         CREATE TABLE IF NOT EXISTS kestrel_objects(
            path TEXT PRIMARY KEY REFERENCES recordings(path) ON DELETE CASCADE,
            camera TEXT NOT NULL, stamp TEXT NOT NULL, start_time REAL NOT NULL,
            person INTEGER NOT NULL, vehicle INTEGER NOT NULL, animal INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS kestrel_by_time ON kestrel_objects(camera,start_time);",
    )?;
    Ok(())
}

fn clips(tx: &Transaction<'_>, id: i64, protect: bool) -> Result<bool> {
    let range = " FROM recordings r JOIN kestrel_bookmarks b ON b.camera=r.camera
               WHERE b.id=?1 AND r.end_time>b.start_time AND r.start_time<b.end_time";
    let count: usize = tx.query_row(&format!("SELECT COUNT(*){range}"), [id], |r| r.get(0))?;
    if count == 0 || count > 10000 {
        return Ok(false);
    }
    if protect {
        for table in ["motion_clips", "kestrel_continuous_clips"] {
            if tx.table_exists(Some("main"), table)? {
                let busy: bool = tx.query_row(
                    &format!(
                        "SELECT EXISTS(SELECT 1 {range} AND EXISTS(
                        SELECT 1 FROM {table} m WHERE m.path=r.path AND m.state!=1))"
                    ),
                    [id],
                    |r| r.get(0),
                )?;
                if busy {
                    return Ok(false);
                }
            }
        }
        let inserted = tx.execute(
            &format!(
                "INSERT INTO kestrel_protected(path,bookmark_id)
                           SELECT r.path,b.id {range}"
            ),
            [id],
        )?;
        ensure!(inserted == count, "Could not protect all files");
    }
    Ok(true)
}

fn edit(db: &Connection, cfg: &Config, action: Action, available: bool) -> Result<Answer> {
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    match action {
        Action::Bookmark {
            camera,
            start,
            end,
            title,
            protect,
        } => {
            let Some(cam) = cfg.camera.get(camera) else {
                return Ok(Answer::Invalid);
            };
            let title = title.trim();
            if title.is_empty()
                || title.chars().any(char::is_control)
                || title.chars().count() > 120
                || !start.is_finite()
                || !end.is_finite()
                || start < 0.
                || end <= start
                || end - start > 86400.
            {
                return Ok(Answer::Invalid);
            }
            let id:i64=tx.query_row("INSERT INTO kestrel_bookmarks(camera,title,start_time,end_time,protected) VALUES(?1,?2,?3,?4,?5) RETURNING id",
                (&cam.id,title,start,end,protect),|r|r.get(0))?;
            if !clips(&tx, id, protect)? {
                return Ok(Answer::Missing);
            }
        }
        Action::Protect { id, protect } => {
            let current: Option<bool> = tx
                .query_row(
                    "SELECT protected FROM kestrel_bookmarks WHERE id=?1",
                    [id],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(old) = current else {
                return Ok(Answer::Missing);
            };
            if old != protect {
                if protect {
                    if !clips(&tx, id, true)? {
                        return Ok(Answer::Missing);
                    }
                } else {
                    tx.execute("DELETE FROM kestrel_protected WHERE bookmark_id=?1", [id])?;
                }
                tx.execute(
                    "UPDATE kestrel_bookmarks SET protected=?1 WHERE id=?2",
                    (protect, id),
                )?;
            }
        }
        Action::Remove { id } => {
            // Protected footage must be explicitly released before deletion.
            if tx.execute("DELETE FROM kestrel_bookmarks WHERE id=?1 AND protected=0 AND NOT EXISTS(SELECT 1 FROM kestrel_protected WHERE bookmark_id=?1)",[id])?!=1 {
                return Ok(Answer::Missing);
            }
        }
        Action::Classify { camera, threshold } => {
            let Some(cam) = cfg.camera.get(camera) else {
                return Ok(Answer::Invalid);
            };
            if let Some(value) = threshold {
                if !cfg.is_motion(&cam.id) {
                    return Ok(Answer::Invalid);
                }
                if !(10..=99).contains(&value) {
                    return Ok(Answer::Invalid);
                }
                if !available {
                    return Ok(Answer::Unavailable);
                }
                tx.execute("INSERT OR REPLACE INTO kestrel_classifiers(camera,source,threshold,status) VALUES(?1,?2,?3,'Waiting for motion')",(&cam.id,stream_identity(cam),value))?;
            } else {
                tx.execute("DELETE FROM kestrel_classifiers WHERE camera=?1", [&cam.id])?;
            }
        }
    }
    tx.commit()?;
    Ok(Answer::Saved)
}

pub(super) struct Control {
    pub objects: Objects,
    desk: Option<Desk>,
}
impl Control {
    pub fn new(db: &Connection, cfg: &Config) -> Self {
        let desk = Desk::listen(cfg).ok();
        if desk.is_none() {
            eprintln!("Desktop archive changes unavailable");
        }
        Self {
            objects: Objects::new(db, cfg),
            desk,
        }
    }

    pub fn tick(&mut self, db: &Connection, store: &Store, cfg: &Config) -> bool {
        self.objects.receive(db, store, cfg);
        let mut changed = false;
        if let Some(desk) = &mut self.desk {
            desk.next_edit(|action| {
                let classifier = matches!(action, Action::Classify { .. });
                let reply = store
                    .verify_catalog(cfg, db)
                    .and_then(|()| edit(db, cfg, action, !classifier || self.objects.available()))
                    .unwrap_or(Answer::Failed);
                if reply == Answer::Saved {
                    if classifier {
                        self.objects.reload(db, cfg);
                    }
                    changed = true;
                }
                reply
            });
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Result<(Connection, Config)> {
        let cfg =
            Config::parse("[[camera]]\nid='a'\nname='a'\nurl='rtsp://127.0.0.1/1'\ncodec='h264'")?;
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE recordings(path TEXT PRIMARY KEY,camera,start_time,end_time);
          INSERT INTO recordings VALUES('a1','a',1,10),('a2','a',10,20),('a3','a',20,30),('other','b',1,9);
          CREATE TABLE motion_clips(path,state);")?;
        tables(&db)?;
        Ok((db, cfg))
    }
    fn pin() -> Action {
        Action::Bookmark {
            camera: 0,
            start: 7.,
            end: 20.,
            title: "Door".into(),
            protect: true,
        }
    }
    #[test]
    fn ranges_are_half_open_and_each_bookmark_holds_its_own_files() -> Result<()> {
        let (db, cfg) = fixture()?;
        for _ in 0..2 {
            assert_eq!(edit(&db, &cfg, pin(), false)?, Answer::Saved);
        }
        let count = || {
            db.query_row("SELECT COUNT(*) FROM kestrel_protected", [], |r| {
                r.get::<_, u32>(0)
            })
        };
        assert_eq!(count()?, 4);
        assert_eq!(
            edit(&db, &cfg, Action::Remove { id: 1 }, false)?,
            Answer::Missing
        );
        assert_eq!(
            edit(
                &db,
                &cfg,
                Action::Protect {
                    id: 1,
                    protect: false
                },
                false
            )?,
            Answer::Saved
        );
        assert_eq!(
            edit(&db, &cfg, Action::Remove { id: 1 }, false)?,
            Answer::Saved
        );
        assert_eq!(count()?, 2);
        Ok(())
    }
    #[test]
    fn no_partial_hold_of_retiring_clips() -> Result<()> {
        let (db, cfg) = fixture()?;
        db.execute("INSERT INTO motion_clips VALUES('a1',2)", [])?;
        assert_eq!(edit(&db, &cfg, pin(), false)?, Answer::Missing);
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM kestrel_bookmarks", [], |r| r
                .get::<_, i32>(0))?,
            0
        );
        Ok(())
    }
}
