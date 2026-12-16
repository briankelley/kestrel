//! Batch final verification of imported selections. For individual opens,
//! only ordinary tables can reuse membership across unchanged data versions.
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
            .or_else(|| self.0.journal.as_ref().map(|key| key.path.as_str()))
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
    exact: bool,
}

impl Entry {
    fn new(camera: &str, path: &str, start: f64, end: f64, exact: bool) -> Self {
        // SQLite considers the two representations of zero equal.
        let bits = |value: f64| if value == 0. { 0 } else { value.to_bits() };
        Self {
            camera: camera.into(),
            path: path.into(),
            start: bits(start),
            end: bits(end),
            exact,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Check<'a> {
    Open,
    Individual,
    WholeSelection(&'a Cell<bool>),
}

// Reduce matching catalog keys under their original collations before
// probing them once per requested spelling. EXISTS avoids a cross product
// of case-equivalent paths and duplicates, including at final publication.
const MATCHES: &str = "WITH catalog AS (
         SELECT DISTINCT r.camera,r.path,r.start_time,r.end_time,
                r.camera COLLATE BINARY AS spelling
         FROM main.recordings r
         WHERE typeof(r.camera)='text'
           AND (r.camera,r.path,r.start_time,r.end_time) IN
           (SELECT camera,path,start_time,end_time FROM temp.kestrel_export_selection)
     )
     SELECT s.camera,s.path,s.start_time,s.end_time,s.exact
     FROM temp.kestrel_export_selection s
     WHERE EXISTS (SELECT 1 FROM catalog r
         WHERE r.camera=s.camera AND r.path=s.path
           AND r.start_time=s.start_time AND r.end_time=s.end_time
           AND (NOT s.exact OR r.spelling=s.camera))";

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
             CREATE TEMP TABLE kestrel_export_selection(camera,path,start_time,end_time,exact);",
        )?;
        let mut insert =
            tx.prepare("INSERT INTO temp.kestrel_export_selection VALUES(?,?,?,?,?)")?;
        for key in self.entries.keys() {
            insert.execute((
                &key.camera,
                &key.path,
                f64::from_bits(key.start),
                f64::from_bits(key.end),
                key.exact,
            ))?;
        }
        drop(insert);
        tx.commit()?;
        Ok(())
    }

    pub(super) fn includes(&self, camera: &str, path: &str, clip: &Clip, exact: bool) -> bool {
        self.entries
            .contains_key(&Entry::new(camera, path, clip.start, clip.end, exact))
    }

    fn verify_fresh(&self, db: &Connection) -> Result<()> {
        if self.version.get().is_none() {
            self.stage(db)?;
        }
        // Only the temporary list of requested keys is reusable. A view
        // can lose rows without changing the database's data_version.
        let matched: usize =
            db.query_row(&format!("SELECT count(*) FROM ({MATCHES})"), [], |r| {
                r.get(0)
            })?;
        ensure!(
            matched == self.entries.len(),
            "Recording is no longer published"
        );
        Ok(())
    }

    pub(super) fn contains(
        &self,
        db: &Connection,
        camera: &str,
        path: &str,
        clip: &Clip,
        exact: bool,
    ) -> Result<Option<bool>> {
        let Some(observed) = self
            .entries
            .get(&Entry::new(camera, path, clip.start, clip.end, exact))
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
            let mut query = db.prepare_cached(MATCHES)?;
            let mut rows = query.query([])?;
            while let Some(row) = rows.next()? {
                let key = Entry::new(
                    row.get_ref(0)?.as_str()?,
                    row.get_ref(1)?.as_str()?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                );
                if let Some(seen) = self.entries.get(&key) {
                    seen.set(Some(version));
                }
            }
            // A failed or interrupted scan never publishes partial results.
            self.version.set(Some(version));
        }
        Ok(Some(observed.get() == Some(version)))
    }
}

impl Archive {
    /// Recheck every file and journal entry. If any row needs a fallback,
    /// verify all prepared keys together, including for a dynamic view.
    pub fn recheck_export(&self, clips: &[Clip], active: impl Fn() -> bool) -> Result<()> {
        ensure!(self.stream.is_none(), "Desktop archive required");
        let deferred = Cell::new(false);
        for clip in clips {
            ensure!(active(), "Export canceled");
            self.recheck_clip(clip, Check::WholeSelection(&deferred))?;
        }
        if let Some(batch) = self.imported_selection.as_ref().filter(|_| deferred.get()) {
            ensure!(active(), "Export canceled");
            batch.verify_fresh(&self.db)?;
        }
        ensure!(active(), "Export canceled");
        Ok(())
    }

    /// Prime one dedicated, disposable export reader per verification pass.
    /// Retain the bounded selection even for ordinary tables. VACUUM can
    /// move rows at any time. Matching hints bypass the SQLite batch.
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
        let mut entries = HashMap::with_capacity(clips.len());
        for clip in clips {
            ensure!(!canceled(), "Export canceled");
            let (native, camera, path) = clip
                .indexed
                .as_ref()
                .context("Missing recording identity")?;
            ensure!(
                !native && clip.journal.is_none(),
                "Expected imported recording"
            );
            entries.insert(
                Entry::new(
                    camera,
                    path,
                    clip.start,
                    clip.end,
                    clip.exact_camera || self.exact_cameras.contains(camera),
                ),
                Cell::new(None),
            );
        }
        self.db.progress_handler(4096, Some(canceled))?;
        self.imported_selection = Some(Membership {
            entries,
            version: Cell::new(None),
        });
        Ok(())
    }
}
