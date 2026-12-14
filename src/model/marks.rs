//! Motion metadata is optional. Missing or damaged annotations must never
//! make verified recordings inaccessible or invent a time to seek to.
use rusqlite::{types::ValueRef, Connection};

/// Maximum number of detector timestamps per recorded segment.
pub const MAX_MARKS: usize = 2048;

/// Only the recorder's own schema defines these optional annotations.
/// A store customized by a previous owner may use the same column name.
pub const MARKED_ORIGINS: &str = "CREATE TABLE motion_origins(
            path TEXT PRIMARY KEY, source TEXT NOT NULL, kestrel_trigger_ms BLOB)";

impl super::Clip {
    /// Consume the optional marks before retaining a playback handle. Use
    /// integer millisecond offsets so a web client can seek the same MP4.
    /// An oversized annotation is omitted in full, never a partial history.
    pub fn take_motion_intervals(&mut self, limit: usize) -> Vec<[u32; 2]> {
        intervals(&std::mem::take(&mut self.trigger_ms), limit)
    }
}

fn intervals(times: &[u32], limit: usize) -> Vec<[u32; 2]> {
    let mut out: Vec<[u32; 2]> = Vec::new();
    for &time in times {
        if let Some([_, end]) = out.last_mut() {
            if time - *end <= 1000 {
                *end = time;
                continue;
            }
        }
        if out.len() == limit {
            return Vec::new();
        }
        out.push([time, time]);
    }
    out
}

pub(super) fn available(db: &Connection) -> bool {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table'
               AND name='motion_origins' AND sql=?1)",
        [MARKED_ORIGINS],
        |row| row.get(0),
    )
    .unwrap_or(false)
}

pub(super) fn selection() -> String {
    // SQLite length(TEXT) stops at the first NUL. Only a BLOB length
    // bounds the bytes delivered by the subquery to the playback reader.
    format!(
        "(SELECT o.kestrel_trigger_ms FROM motion_origins o WHERE o.path=m.path
          AND (?7 IS NULL OR o.source=?7) AND typeof(o.kestrel_trigger_ms)='blob'
          AND length(o.kestrel_trigger_ms)<={})",
        MAX_MARKS * 4
    )
}

pub(super) fn read(data: ValueRef<'_>, duration: f64) -> Box<[u32]> {
    let ValueRef::Blob(bytes) = data else {
        return Box::default();
    };
    let (parts, tail) = bytes.as_chunks::<4>();
    if parts.len() > MAX_MARKS || !tail.is_empty() {
        return Box::default();
    }
    let mut marks = Vec::with_capacity(parts.len());
    for &word in parts {
        let ms = u32::from_le_bytes(word);
        if marks.last().is_some_and(|&t| t >= ms) || f64::from(ms) / 1000. >= duration {
            return Box::default();
        }
        marks.push(ms);
    }
    marks.into_boxed_slice()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_intervals_merge_adjacent_checks() {
        let times = [0, 1000, 1500, 2501, 3000, u32::MAX];
        assert_eq!(
            intervals(&times, 3),
            [[0, 1500], [2501, 3000], [u32::MAX; 2]]
        );
        assert!(intervals(&times, 2).is_empty());
    }

    #[test]
    fn only_bounded_blobs_are_selected_from_the_journal() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(MARKED_ORIGINS)?;
        let query = format!("SELECT typeof({}) FROM (SELECT 'a' AS path) m", selection());
        for (value, kind) in [
            ("CAST(zeroblob(1048577) AS TEXT)", "null"),
            ("zeroblob(8193)", "null"),
            ("X'64000000'", "blob"),
        ] {
            db.execute(
                &format!("INSERT OR REPLACE INTO motion_origins VALUES('a','gate',{value})"),
                [],
            )?;
            let returned = db.query_row(&query, [Option::<i64>::None; 7], |row| {
                row.get::<_, String>(0)
            })?;
            assert_eq!(returned, kind);
        }
        Ok(())
    }

    #[test]
    fn accept_only_ordered_bounded_offsets_inside_the_segment() {
        let check = |values: &[u32]| {
            let data = values
                .iter()
                .flat_map(|x| x.to_le_bytes())
                .collect::<Vec<_>>();
            read(ValueRef::Blob(&data), 10.)
        };
        assert_eq!(&*check(&[0, 305, 9999]), &[0, 305, 9999]);
        for invalid in [&[1, 1], &[2, 0], &[0, 10000], &[1, u32::MAX]] {
            assert!(check(invalid).is_empty());
        }
        assert!(check(&(0..=MAX_MARKS as u32).collect::<Vec<_>>()).is_empty());
        assert!(read(ValueRef::Blob(&[0; 5]), 10.).is_empty());
        assert!(read(ValueRef::Null, 10.).is_empty());
        assert!(read(ValueRef::Text(b"1234"), 10.).is_empty());
    }
}
