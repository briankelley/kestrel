//! A bounded playback page, ranked across authorized events before file I/O.
use super::{Archive, Camera, Clip, Event, Moment, CAMERA_MATCH};
use anyhow::{ensure, Result};
use rusqlite::{params_from_iter, types::Value};
use std::time::{Duration, Instant};

// One extra index row distinguishes a complete search from an exhausted
// budget. Never turn an unexamined tail into a gap or a paging boundary.
pub(super) const MAX_CANDIDATES: usize = 1024;
const EXHAUSTED: &str = "Too many unavailable recordings in this search";
// Reject malformed intervals before ranking. Reserve file probes for real
// candidates, including imported recordings before the Unix epoch.
pub(super) const VALID_BOUNDS: &str = "typeof(r.start_time) IN ('integer','real')
    AND typeof(r.end_time) IN ('integer','real') AND r.end_time>r.start_time
    AND r.start_time>=-62135596800 AND r.end_time<=253402300800";

pub(super) fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

// Browser catalogs live for one request. SQLite can spend the entire request
// grouping or ranking rows before the caller gets a chance to check active().
pub(super) fn limit_query_work(db: &mut rusqlite::Connection, end: Instant) -> Result<()> {
    db.progress_handler(4096, Some(move || Instant::now() >= end))?;
    Ok(())
}

/// Sort on the actual start, not the whole-second label shown in the UI.
/// Native motion groups have unique starts within one camera source.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct EventKey {
    pub start: f64,
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row: Option<i64>,
}

impl From<&Event> for EventKey {
    fn from(event: &Event) -> Self {
        Self {
            start: event.exact_start,
            id: event.id.clone(),
            row: event.row,
        }
    }
}

impl From<Moment> for EventKey {
    fn from(at: Moment) -> Self {
        Self {
            start: at.0 as f64,
            row: None,
            id: None,
        }
    }
}

pub enum EventPage {
    Latest,
    Near(Moment),
    Older(EventKey),
    Newer(EventKey),
}

impl EventPage {
    pub fn moment(&self) -> Option<Moment> {
        match self {
            Self::Near(at) => Some(*at),
            _ => None,
        }
    }

    pub fn boundary(&self) -> Option<&EventKey> {
        match self {
            Self::Older(key) | Self::Newer(key) => Some(key),
            _ => None,
        }
    }

    /// Apply after grouping by stream. Trimming input rows would create
    /// new native event starts. All cursor values are bound separately.
    pub(super) fn sql(&self, imported: bool) -> (String, String, &'static str) {
        match self {
            Self::Latest => (String::new(), String::new(), "DESC"),
            Self::Near(_) => {
                let end = if imported {
                    "COALESCE(end_time,start_time+10)"
                } else {
                    "end_time"
                };
                let radius = Moment::RADIUS;
                (
                    format!(
                        "AND start_time < :at + {radius} AND ({end} > :at - {radius}
                         OR (start_time = {end} AND start_time = :at - {radius}))"
                    ),
                    format!("MAX(0,start_time - :at,:at - {end}) ASC,"),
                    "DESC",
                )
            }
            Self::Older(_) | Self::Newer(_) => {
                let (op, direction) = if matches!(self, Self::Newer(_)) {
                    (">", "ASC")
                } else {
                    ("<", "DESC")
                };
                // Match SQLite's NULL-first ascending order for imported IDs.
                let predicate = if imported {
                    format!(
                        "AND (start_time,id IS NOT NULL,COALESCE(id,'') COLLATE BINARY,position) {op}
                             (:start,:tie IS NOT NULL,COALESCE(:tie,''),COALESCE(:row,1))"
                    )
                } else {
                    format!("AND start_time {op} :start")
                };
                (predicate, String::new(), direction)
            }
        }
    }
}

impl Event {
    pub(super) fn window(&self, at: Option<Moment>) -> Option<std::ops::Range<f64>> {
        let (left, right) = match at {
            Some(at) => (
                (at.0 - Moment::RADIUS) as f64,
                (at.0 + Moment::RADIUS) as f64,
            ),
            None => (self.exact_end - 3600., self.exact_end),
        };
        let overlap = self.exact_start.max(left)..self.exact_end.min(right);
        let point = self.exact_start == self.exact_end
            && (at.is_none() || (left..right).contains(&self.exact_start));
        (point || !overlap.is_empty()).then_some(overlap)
    }
}

impl Archive {
    /// Find one playable recording at the playhead. The end is exclusive,
    /// so an adjoining clip wins exactly at the cut. A newer, missing clip
    /// must not hide an older one that still covers this instant.
    ///
    /// Desktop callers may compare against all recordings, including ones
    /// without a detection. For browser access use only a stream_reader,
    /// which enforces the exact camera source and its publication journal.
    pub fn clip_at(
        &self,
        cam: &Camera,
        at: f64,
        active: impl Fn() -> bool,
    ) -> Result<Option<Clip>> {
        self.lookup_at(cam, at, active, false)
    }

    /// Jump and comparison must offer only a readable candidate. Keep
    /// searching older overlaps when a newer seal fails to verify.
    pub fn verified_clip_at(
        &self,
        cam: &Camera,
        at: f64,
        active: impl Fn() -> bool,
    ) -> Result<Option<Clip>> {
        ensure!(self.stream.is_none(), "Desktop archive required");
        self.lookup_at(cam, at, active, true)
    }

    fn lookup_at(
        &self,
        cam: &Camera,
        at: f64,
        active: impl Fn() -> bool,
        verify: bool,
    ) -> Result<Option<Clip>> {
        ensure!(at.is_finite(), "Invalid playhead time");
        ensure!(active(), "Archive scan canceled");
        let Some(journal) = self.clip_journal(cam)? else {
            return Ok(None);
        };
        let filter = self.clip_filter(false)?;
        let limit = if self.stream.is_some() {
            format!("LIMIT {}", MAX_CANDIDATES + 1)
        } else {
            String::new()
        };
        let mut query = self.search.prepare_cached(&format!(
            "SELECT r.path,r.start_time,r.end_time FROM recordings r
             WHERE {CAMERA_MATCH} AND r.start_time<=?2 AND r.end_time>?2 {filter}
               AND {VALID_BOUNDS}
             ORDER BY r.start_time DESC,r.end_time DESC,r.path {limit}"
        ))?;
        let mut rows = match &self.stream {
            Some(stream) => query.query((&cam.id, at, &stream.source))?,
            None => query.query((&cam.id, at))?,
        };
        let mut examined = 0;
        while let Some(row) = rows.next()? {
            ensure!(active(), "Archive scan canceled");
            ensure!(
                self.stream.is_none() || examined < MAX_CANDIDATES,
                EXHAUSTED
            );
            examined += 1;
            if let Some(clip) = self.checked_clip(cam, journal, self.stream.is_some(), row)? {
                if !verify || self.open_clip_active(&clip, &active).is_ok() {
                    return Ok(Some(clip));
                }
                ensure!(active(), "Archive scan canceled");
            }
        }
        Ok(None)
    }

    /// File identity can change after the index query. Walk one ordered
    /// cursor until the page is full, replacing unavailable candidates with
    /// the next best ones. Restore event and playback order for display.
    pub fn page_clips(
        &self,
        cam: &Camera,
        camera: usize,
        at: Option<Moment>,
        limit: usize,
        active: impl Fn() -> bool,
    ) -> Result<Vec<(usize, Clip)>> {
        self.read_page(cam, camera, at, limit, active, self.stream.is_none())
    }

    /// Opt in only when listing one authorized stream's published events.
    /// Preview, comparison and ordinary scoped reads omit the annotations.
    pub fn marked_page_clips(
        &self,
        cam: &Camera,
        camera: usize,
        at: Option<Moment>,
        limit: usize,
        active: impl Fn() -> bool,
    ) -> Result<Vec<(usize, Clip)>> {
        ensure!(
            self.stream.is_some() && self.motion_listing,
            "Scoped motion archive required"
        );
        self.read_page(cam, camera, at, limit, active, true)
    }

    fn read_page(
        &self,
        cam: &Camera,
        camera: usize,
        at: Option<Moment>,
        limit: usize,
        active: impl Fn() -> bool,
        with_marks: bool,
    ) -> Result<Vec<(usize, Clip)>> {
        ensure!(
            self.events.len() <= 50 && limit <= 512,
            "Oversized playback page"
        );
        ensure!(active(), "Archive scan canceled");
        let Some(journal) = self.clip_journal(cam)? else {
            return Ok(Vec::new());
        };
        let mut args = Vec::<Value>::new();
        let mut spans = Vec::new();
        for (index, event) in self.events.iter().enumerate() {
            if event.camera != camera {
                continue;
            }
            let Some(window) = event.window(at) else {
                continue;
            };
            spans.push("(?,?,?,?)");
            args.extend([
                Value::Integer(index as i64),
                Value::Real(event.exact_start),
                Value::Real(window.start),
                Value::Real(window.end),
            ]);
        }
        if spans.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        args.push(cam.id.clone().into());
        if let Some(stream) = &self.stream {
            args.push(stream.source.clone().into());
        }
        let order = match at {
            Some(when) => {
                args.push(when.0.into());
                "MAX(0,r.start_time-:at,:at-r.end_time),r.start_time DESC,w.pos,r.path"
            }
            None => "w.pos,r.start_time DESC,r.path",
        };
        // A native event starts at its first recording, even if the chosen
        // hour cuts a later clip. Imported events can begin mid-recording.
        let lower = if self.motion_listing {
            "AND r.start_time>=w.first"
        } else {
            ""
        };
        let mut query = self.db.prepare_cached(&format!(
            "WITH windows(pos,first,lo,hi) AS (VALUES {})
             SELECT r.path,r.start_time,r.end_time,w.pos
             FROM windows w JOIN recordings r ON {CAMERA_MATCH} {lower}
                AND typeof(r.path)='text' AND r.start_time<=w.hi AND (w.hi=w.lo OR r.start_time<w.hi)
                AND r.end_time>w.lo AND {VALID_BOUNDS} {}
             ORDER BY {order} LIMIT {}",
            spans.join(","),
            self.clip_filter(journal && self.motion_listing)?,
            MAX_CANDIDATES + 1
        ))?;
        let mut rows = query.query(params_from_iter(args))?;
        let mut clips = Vec::new();
        for examined in 0.. {
            if clips.len() == limit {
                break;
            }
            ensure!(active(), "Archive scan canceled");
            let Some(row) = rows.next()? else { break };
            ensure!(examined < MAX_CANDIDATES, EXHAUSTED);
            if let Some(clip) =
                self.checked_media(cam, journal, self.motion_listing, row, with_marks)?
            {
                clips.push((row.get::<_, usize>(3)?, clip));
            }
        }
        clips.sort_by(|(a, first), (b, second)| {
            a.cmp(b).then_with(|| first.start.total_cmp(&second.start))
        });
        Ok(clips)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_search_interrupts_sqlite_before_the_first_sorted_row() -> Result<()> {
        let mut db = rusqlite::Connection::open_in_memory()?;
        limit_query_work(&mut db, Instant::now())?;
        let error = db
            .query_row(
                "WITH RECURSIVE candidates(n) AS (
                    VALUES(0) UNION ALL SELECT n+1 FROM candidates WHERE n<100000)
                 SELECT n FROM candidates ORDER BY n DESC LIMIT 1",
                [],
                |row| row.get::<_, usize>(0),
            )
            .unwrap_err();
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
        Ok(())
    }
}
