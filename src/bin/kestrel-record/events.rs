//! Journal motion clips separately. Retention can only touch files this writer
//! published and whose names, sizes and filesystem identities still match.
use super::{motion::Segment, Camera, Store};
use anyhow::{ensure, Context, Result};
use rusqlite::{Connection, OptionalExtension};
use std::{fs, io, os::unix::fs::MetadataExt, path::Path};

pub(super) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS motion_clips(
            path TEXT PRIMARY KEY, camera TEXT NOT NULL, start_time REAL NOT NULL,
            end_time REAL NOT NULL, bytes INTEGER NOT NULL, inode INTEGER NOT NULL,
            modified TEXT NOT NULL, state INTEGER NOT NULL CHECK(state IN (0,1,2)));
         CREATE INDEX IF NOT EXISTS motion_expiry ON motion_clips(state,end_time);
         CREATE TABLE IF NOT EXISTS motion_disputes(
            path TEXT PRIMARY KEY, camera TEXT NOT NULL, start_time REAL NOT NULL,
            end_time REAL NOT NULL, bytes INTEGER NOT NULL, inode INTEGER NOT NULL,
            modified TEXT NOT NULL, state INTEGER NOT NULL);
         CREATE VIEW IF NOT EXISTS motion_events AS
         WITH cuts AS (
            SELECT *, CASE WHEN start_time <= LAG(end_time) OVER
                (PARTITION BY camera ORDER BY start_time) + 1.0 THEN 0 ELSE 1 END AS new_event
            FROM motion_clips WHERE state=1
         ), numbered AS (
            SELECT *, SUM(new_event) OVER (PARTITION BY camera ORDER BY start_time) AS batch FROM cuts
         )
         SELECT camera, MIN(start_time) AS start_time, MAX(end_time) AS end_time
         FROM numbered GROUP BY camera,batch;"
    )?;
    Ok(())
}

fn modified(m: &fs::Metadata) -> String {
    format!("{}-{}", m.mtime(), m.mtime_nsec())
}

pub(super) fn save(
    db: &Connection,
    output: &Path,
    root: &Path,
    cam: &Camera,
    seg: &Segment,
) -> Result<()> {
    let stem = seg
        .path
        .file_stem()
        .and_then(|s| s.to_str())
        .context("Invalid fragment name")?;
    let name = format!("motion-{stem}.mp4");
    let destination = root.join(&name);
    let stage = output.join(&name).with_extension("part");
    let mut src = fs::File::open(&seg.path)?;
    // A failed copy drops its private temporary file. A crash can still
    // leave a .part file, which recover() counts against the next budget.
    let mut out = tempfile::Builder::new()
        .prefix("motion-")
        .suffix(".part")
        .tempfile_in(output)?;
    let size = io::copy(&mut src, &mut out)?;
    ensure!(
        size > 0 && size == src.metadata()?.len(),
        "Incomplete motion clip"
    );
    out.as_file().sync_all()?;
    let m = out.persist_noclobber(stage)?.metadata()?;
    // The journal must never promise a staged file before its directory
    // entry is durable. Syncing the contents alone is not sufficient.
    fs::File::open(output)?.sync_all()?;
    let path = destination.to_str().context("Invalid store path")?;
    db.execute(
        "INSERT INTO motion_clips(path,camera,start_time,end_time,bytes,inode,modified,state)
         VALUES(?1,?2,?3,?4,?5,?6,?7,0)",
        (
            path,
            &cam.id,
            seg.start,
            seg.end,
            size,
            m.ino(),
            modified(&m),
        ),
    )?;
    finish(db, output, root, path)
}

#[derive(PartialEq)]
enum Identity {
    Missing,
    Owned,
    Changed,
}

/// Keep a disputed file in place without presenting it as a verified clip
/// or allowing the same pending operation to block every future startup.
fn dispute(db: &Connection, path: &str) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    tx.execute(
        "INSERT OR REPLACE INTO motion_disputes(path,camera,start_time,end_time,bytes,inode,modified,state)
         SELECT path,camera,start_time,end_time,bytes,inode,modified,state FROM motion_clips WHERE path=?1",
        [path],
    )?;
    tx.execute(
        "DELETE FROM recordings WHERE path=?1 AND EXISTS(
            SELECT 1 FROM motion_clips m WHERE m.path=?1 AND m.state=2
            AND m.camera=recordings.camera AND m.start_time=recordings.start_time
            AND m.end_time=recordings.end_time AND m.bytes=recordings.bytes)",
        [path],
    )?;
    tx.execute("DELETE FROM motion_clips WHERE path=?1", [path])?;
    tx.commit()?;
    eprintln!("Motion file changed or missing. Preserving remaining files. See motion_disputes in the recording index.");
    Ok(())
}

fn finish(db: &Connection, output: &Path, root: &Path, path: &str) -> Result<()> {
    let file = Path::new(path);
    let name = file
        .file_name()
        .and_then(|s| s.to_str())
        .context("Invalid event file")?;
    ensure!(
        file.parent() == Some(root) && name.starts_with("motion-") && name.ends_with(".mp4"),
        "Refusing to modify a file outside this event store"
    );
    let (state, bytes, inode, stamp): (i32, u64, u64, String) = db.query_row(
        "SELECT state,bytes,inode,modified FROM motion_clips WHERE path=?1",
        [path],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let target = output.join(name);
    let identify = |p: &Path| -> Result<Identity> {
        let m = match fs::symlink_metadata(p) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Identity::Missing),
            result => result?,
        };
        if m.is_file() && m.len() == bytes && m.ino() == inode && modified(&m) == stamp {
            Ok(Identity::Owned)
        } else {
            Ok(Identity::Changed)
        }
    };
    let identity = identify(&target)?;
    if identity == Identity::Changed {
        return dispute(db, path);
    }
    if state == 0 {
        let stage = target.with_extension("part");
        if identity == Identity::Missing {
            if identify(&stage)? != Identity::Owned {
                return dispute(db, path);
            }
            fs::hard_link(&stage, &target)?;
            if identify(&target)? != Identity::Owned {
                return dispute(db, path);
            }
        }
        if identify(&stage)? == Identity::Owned {
            fs::remove_file(&stage)?;
        }
    } else {
        ensure!(state == 2, "Unexpected event state");
        if identity == Identity::Owned {
            fs::remove_file(&target)?;
        }
    }
    fs::File::open(output)?.sync_all()?;
    let tx = db.unchecked_transaction()?;
    if state == 0 {
        tx.execute(
            "INSERT INTO recordings(camera,path,start_time,end_time,bytes)
            SELECT camera,path,start_time,end_time,bytes FROM motion_clips WHERE path=?1",
            [path],
        )?;
        tx.execute("UPDATE motion_clips SET state=1 WHERE path=?1", [path])?;
    } else {
        tx.execute("DELETE FROM recordings WHERE path=?1", [path])?;
        tx.execute("DELETE FROM motion_clips WHERE path=?1", [path])?;
    }
    tx.commit()?;
    Ok(())
}

pub(super) fn recover(db: &Connection, store: &Store) -> Result<u64> {
    let mut query = db.prepare("SELECT path FROM motion_clips WHERE state IN (0,2)")?;
    let paths = query
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(query);
    for path in paths {
        finish(db, &store.media, &store.root, &path)?;
    }
    // No journal record proves ownership of a leftover partial file. Never
    // remove it based on the name alone. Reserve its bytes until inspection.
    let mut reserved = 0u64;
    let mut count = 0;
    for entry in store.media.read_dir()? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.as_encoded_bytes();
        if name.starts_with(b"motion-") && name.ends_with(b".part") {
            let m = match entry.metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                result => result?,
            };
            if m.is_file() {
                count += 1;
                reserved = reserved.saturating_add(m.len());
            }
        }
    }
    if count != 0 {
        eprintln!("Preserved {count} unindexed motion .part file(s). Reserving {reserved} bytes in the recording budget until inspected and restarted.");
    }
    Ok(reserved)
}

pub(super) fn expire(db: &Connection, store: &Store, cutoff: f64) -> Result<()> {
    // Bound the work per tick so a large backlog cannot stall camera input.
    for _ in 0..32 {
        let path: Option<String> = db.query_row(
            "SELECT path FROM motion_clips WHERE state=1 AND end_time < ?1 ORDER BY end_time LIMIT 1",
            [cutoff], |row| row.get(0)).optional()?;
        let Some(path) = path else {
            break;
        };
        db.execute("UPDATE motion_clips SET state=2 WHERE path=?1", [&path])?;
        finish(db, &store.media, &store.root, &path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_wall::model::Config;
    use std::os::unix::fs::symlink;

    fn setup() -> Result<(tempfile::TempDir, Config, Store, Connection)> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(temp.path().join("store"));
        let store = Store::open(&cfg, false)?;
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path PRIMARY KEY,start_time,end_time,bytes)",
        )?;
        init(&db)?;
        Ok((temp, cfg, store, db))
    }

    #[test]
    fn retention_only_removes_unchanged_owned_motion_clips() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        fs::write(store.root.join("other.mp4"), b"unrelated")?;
        for i in 0..3 {
            let path = temp.path().join(format!("a{i}.part"));
            fs::write(&path, b"motion")?;
            let start = [10., 20., 55.][i];
            save(
                &db,
                &store.media,
                &store.root,
                &cfg.camera[0],
                &Segment {
                    path,
                    start,
                    end: start + 10.,
                },
            )?;
        }
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM motion_events", [], |r| r
                .get::<_, u32>(0))?,
            2
        );
        db.execute("UPDATE motion_clips SET state=2 WHERE start_time=10", [])?;
        recover(&db, &store)?;
        assert!(!store.root.join("motion-a0.mp4").exists());
        expire(&db, &store, 31.)?;
        assert!(!store.root.join("motion-a1.mp4").exists());
        let recent = store.root.join("motion-a2.mp4");
        assert!(recent.is_file());
        fs::remove_file(&recent)?;
        symlink("other.mp4", &recent)?;
        expire(&db, &store, 80.)?;
        assert_eq!(recover(&db, &store)?, 0);
        assert!(recent.is_symlink());
        assert_eq!(fs::read(store.root.join("other.mp4"))?, b"unrelated");
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM motion_disputes", [], |r| r
                .get::<_, i32>(0))?,
            1
        );
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM recordings", [], |r| r
                .get::<_, i32>(0))?,
            0
        );
        Ok(())
    }

    #[test]
    fn changed_pending_expiry_does_not_block_other_clips_or_restart() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        for i in 0..3 {
            let path = temp.path().join(format!("clip-{i}.part"));
            fs::write(&path, b"motion")?;
            save(
                &db,
                &store.media,
                &store.root,
                &cfg.camera[0],
                &Segment {
                    path,
                    start: f64::from(i),
                    end: f64::from(i + 1),
                },
            )?;
        }
        db.execute("UPDATE motion_clips SET state=2 WHERE start_time=0", [])?;
        let pending = store.media.join("motion-clip-0.mp4");
        let modified = store.media.join("motion-clip-1.mp4");
        fs::write(&pending, b"manually edited")?;
        fs::write(&modified, b"other edit")?;
        recover(&db, &store)?;
        expire(&db, &store, 100.)?;
        recover(&db, &store)?;
        assert_eq!(fs::read(pending)?, b"manually edited");
        assert_eq!(fs::read(modified)?, b"other edit");
        assert!(!store.media.join("motion-clip-2.mp4").exists());
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM motion_disputes", [], |r| r
                .get::<_, i32>(0))?,
            2
        );
        Ok(())
    }

    #[test]
    fn pre_journal_files_survive_recovery_and_count_against_budget() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        let path = temp.path().join("clip.part");
        fs::write(&path, b"")?;
        let seg = Segment {
            path,
            start: 1.,
            end: 2.,
        };
        assert!(save(&db, &store.media, &store.root, &cfg.camera[0], &seg).is_err());
        assert_eq!(store.media.read_dir()?.count(), 0);
        fs::write(&seg.path, b"motion")?;
        db.execute_batch(
            "CREATE TRIGGER fail BEFORE INSERT ON motion_clips
            BEGIN SELECT RAISE(ABORT,'simulated write error'); END;",
        )?;
        assert!(save(&db, &store.media, &store.root, &cfg.camera[0], &seg).is_err());
        fs::write(store.media.join("motion-interrupted.part"), b"abc")?;
        fs::write(store.media.join("different.part"), b"unrelated")?;
        symlink("different.part", store.media.join("motion-link.part"))?;
        assert_eq!(recover(&db, &store)?, 9);
        expire(&db, &store, 100.)?;
        assert_eq!(fs::read(store.media.join("motion-clip.part"))?, b"motion");
        assert_eq!(
            fs::read(store.media.join("motion-interrupted.part"))?,
            b"abc"
        );
        assert_eq!(fs::read(store.media.join("different.part"))?, b"unrelated");
        assert!(store.media.join("motion-link.part").is_symlink());
        Ok(())
    }

    #[test]
    fn recovered_staging_is_indexed_once_and_excluded_from_partial_budget() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        let path = temp.path().join("clip.part");
        fs::write(&path, b"motion")?;
        save(
            &db,
            &store.media,
            &store.root,
            &cfg.camera[0],
            &Segment {
                path,
                start: 1.,
                end: 2.,
            },
        )?;
        let stage = store.media.join("motion-clip.part");
        let target = store.media.join("motion-clip.mp4");
        fs::rename(&target, &stage)?;
        db.execute_batch("DELETE FROM recordings; UPDATE motion_clips SET state=0;")?;
        assert_eq!(recover(&db, &store)?, 0);
        assert_eq!(recover(&db, &store)?, 0);
        assert!(!stage.exists());
        assert_eq!(fs::read(target)?, b"motion");
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM recordings", [], |r| r
                .get::<_, i32>(0))?,
            1
        );
        Ok(())
    }
}
