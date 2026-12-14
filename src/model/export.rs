//! Verify imported selections without searching an unindexed view per file.
//! Native journals and file identity checks never use this shortcut.
use super::{Archive, Clip};
use anyhow::{ensure, Context, Result};
use rusqlite::Connection;
use std::{cell::Cell, cmp::Ordering, collections::HashMap};

// Match recording order without duplicating path text. The sequence
// number preserves duplicate rows for the later identity checks.
pub(super) struct Admitted(pub(super) Clip, pub(super) usize);

impl Admitted {
    fn path(&self) -> Option<&str> {
        self.0
            .indexed
            .as_ref()
            .map(|(_, _, path)| path.as_str())
            .or_else(|| self.0.journal.as_ref().map(|(key, _)| key.path.as_str()))
    }
}

impl Ord for Admitted {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0
            .start
            .total_cmp(&other.0.start)
            .then_with(|| other.0.end.total_cmp(&self.0.end))
            .then_with(|| self.path().cmp(&other.path()))
            .then_with(|| self.1.cmp(&other.1))
    }
}

impl PartialOrd for Admitted {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Admitted {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Admitted {}

#[derive(Eq, Hash, PartialEq)]
struct Entry {
    camera: String,
    path: String,
    start: u64,
    end: u64,
}

impl Entry {
    fn new(camera: &str, path: &str, start: f64, end: f64) -> Self {
        // SQLite considers the two representations of zero equal.
        let bits = |value: f64| if value == 0. { 0 } else { value.to_bits() };
        Self {
            camera: camera.into(),
            path: path.into(),
            start: bits(start),
            end: bits(end),
        }
    }
}

pub(super) struct Membership {
    entries: HashMap<Entry, Cell<Option<i64>>>,
    version: Cell<Option<i64>>,
}

impl Membership {
    // Keep reader preparation free of catalog locks. Wait for the first
    // actual recheck before asking SQLite to create the temporary table.
    fn stage(&self, db: &Connection) -> Result<()> {
        // Untyped temporary columns preserve the affinity of bound parameters.
        // SQLite can index this small selection while scanning the view once.
        let tx = db.unchecked_transaction()?;
        tx.execute_batch(
            "DROP TABLE IF EXISTS temp.kestrel_export_selection;
             CREATE TEMP TABLE kestrel_export_selection(camera,path,start_time,end_time);",
        )?;
        let mut insert = tx.prepare("INSERT INTO temp.kestrel_export_selection VALUES(?,?,?,?)")?;
        for key in self.entries.keys() {
            insert.execute((
                &key.camera,
                &key.path,
                f64::from_bits(key.start),
                f64::from_bits(key.end),
            ))?;
        }
        drop(insert);
        tx.commit()?;
        Ok(())
    }

    pub(super) fn contains(
        &self,
        db: &Connection,
        camera: &str,
        path: &str,
        clip: &Clip,
    ) -> Result<Option<bool>> {
        let Some(observed) = self
            .entries
            .get(&Entry::new(camera, path, clip.start, clip.end))
        else {
            return Ok(None);
        };
        // The connection is read-only. A commit by another writer
        // invalidates the whole set. Never hold a transaction across file I/O.
        let version: i64 = db.query_row("PRAGMA main.data_version", [], |row| row.get(0))?;
        if self.version.get().is_none() {
            self.stage(db)?;
        }
        if self.version.get() != Some(version) {
            let mut remaining = self.entries.len();
            // Put the catalog's own expressions on the left, just like the
            // single-clip query. Return the matching *requested* spelling to
            // the Rust map, even for views with NOCASE or RTRIM columns.
            let mut query = db.prepare_cached(
                "SELECT s.camera,s.path,s.start_time,s.end_time FROM main.recordings r
                 CROSS JOIN temp.kestrel_export_selection s
                 WHERE r.camera=s.camera AND r.path=s.path
                   AND r.start_time=s.start_time AND r.end_time=s.end_time",
            )?;
            let mut rows = query.query([])?;
            while let Some(row) = rows.next()? {
                let (Ok(camera), Ok(path), Ok(start), Ok(end)) = (
                    row.get_ref(0)?.as_str(),
                    row.get_ref(1)?.as_str(),
                    row.get::<_, f64>(2),
                    row.get::<_, f64>(3),
                ) else {
                    continue;
                };
                if let Some(seen) = self.entries.get(&Entry::new(camera, path, start, end)) {
                    if seen.replace(Some(version)) != Some(version) {
                        remaining -= 1;
                    }
                    if remaining == 0 {
                        break;
                    }
                }
            }
            // A failed or interrupted scan never publishes partial results.
            self.version.set(Some(version));
        }
        Ok(Some(observed.get() == Some(version)))
    }
}

impl Archive {
    /// Prime one dedicated, disposable export reader per verification pass.
    /// Ordinary SQLite tables already have direct row lookups.
    pub fn prepare_export(
        &mut self,
        clips: &[Clip],
        canceled: impl Fn() -> bool + Send + 'static,
    ) -> Result<()> {
        ensure!(self.stream.is_none(), "Desktop archive required");
        self.imported_selection = None;
        if self.identity.native || clips.len() < 2 {
            return Ok(());
        }
        self.db.progress_handler(4096, Some(canceled))?;
        if clips.iter().all(|clip| clip.imported_rowid.is_some()) && self.import_has_rowid()? {
            return Ok(());
        }
        let mut entries = HashMap::with_capacity(clips.len());
        for clip in clips {
            let (native, camera, path) = clip
                .indexed
                .as_ref()
                .context("Missing recording identity")?;
            ensure!(
                !native && clip.journal.is_none(),
                "Expected imported recording"
            );
            entries.insert(
                Entry::new(camera, path, clip.start, clip.end),
                Cell::new(None),
            );
        }
        self.imported_selection = Some(Membership {
            entries,
            version: Cell::new(None),
        });
        Ok(())
    }
}
