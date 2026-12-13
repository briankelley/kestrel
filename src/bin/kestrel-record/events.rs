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
    let mut out = fs::File::create_new(&stage)?;
    let mut src = fs::File::open(&seg.path)?;
    let size = io::copy(&mut src, &mut out)?;
    ensure!(
        size > 0 && size == src.metadata()?.len(),
        "Incomplete motion clip"
    );
    out.sync_all()?;
    let m = out.metadata()?;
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
    let matches = |p: &Path| -> Result<bool> {
        let m = match fs::symlink_metadata(p) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            result => result?,
        };
        ensure!(
            m.is_file() && m.len() == bytes && m.ino() == inode && modified(&m) == stamp,
            "Event file changed. Preserving it for inspection"
        );
        Ok(true)
    };
    let tx = db.unchecked_transaction()?;
    if state == 0 {
        let stage = target.with_extension("part");
        if !matches(&target)? {
            ensure!(matches(&stage)?, "Missing staged motion clip");
            fs::hard_link(&stage, &target)?;
        }
        if matches(&stage)? {
            fs::remove_file(&stage)?;
        }
        tx.execute(
            "INSERT INTO recordings(camera,path,start_time,end_time,bytes)
            SELECT camera,path,start_time,end_time,bytes FROM motion_clips WHERE path=?1",
            [path],
        )?;
        tx.execute("UPDATE motion_clips SET state=1 WHERE path=?1", [path])?;
    } else {
        ensure!(state == 2, "Unexpected event state");
        if matches(&target)? {
            fs::remove_file(&target)?;
        }
        tx.execute("DELETE FROM recordings WHERE path=?1", [path])?;
        tx.execute("DELETE FROM motion_clips WHERE path=?1", [path])?;
    }
    fs::File::open(output)?.sync_all()?;
    tx.commit()?;
    Ok(())
}

pub(super) fn recover(db: &Connection, store: &Store) -> Result<()> {
    let mut query = db.prepare("SELECT path FROM motion_clips WHERE state IN (0,2)")?;
    let paths = query
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(query);
    for path in paths {
        finish(db, &store.media, &store.root, &path)?;
    }
    Ok(())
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

    #[test]
    fn retention_only_removes_unchanged_owned_motion_clips() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(temp.path().join("store"));
        let store = Store::open(&cfg, false)?;
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path PRIMARY KEY,start_time,end_time,bytes)",
        )?;
        init(&db)?;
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
        assert!(expire(&db, &store, 80.).is_err());
        assert!(recent.is_symlink());
        assert_eq!(fs::read(store.root.join("other.mp4"))?, b"unrelated");
        Ok(())
    }
}
