//! A bounded playback page, ranked across authorized events before file I/O.
use super::{Archive, Camera, Clip, Event, Moment};
use anyhow::{ensure, Context, Result};
use rusqlite::{params_from_iter, types::Value};
use std::time::{Duration, Instant};

// One extra index row distinguishes a complete search from an exhausted
// budget. Never turn an unexamined tail into a gap or a paging boundary.
pub(super) const MAX_CANDIDATES: usize = 1024;
pub(super) const MAX_IMPORTED_TEXT: usize = 8 * 1024 * 1024;
const EXHAUSTED: &str = "Too many unavailable recordings in this search";
// Reject malformed intervals before ranking. Reserve file probes for real
// candidates, including imported recordings before the Unix epoch.
pub(super) const VALID_BOUNDS: &str = "typeof(r.start_time) IN ('integer','real')
    AND typeof(r.end_time) IN ('integer','real') AND r.end_time>r.start_time
    AND r.start_time>=-62135596800 AND r.end_time<=253402300800";

// JS Date accepts a wider range than the native calendar. Imported
// playback pages can list such clips even though Jump cannot select them.
pub(super) const IMPORTED_BOUNDS: &str = "typeof(r.start_time) IN ('integer','real')
    AND typeof(r.end_time) IN ('integer','real') AND r.end_time>r.start_time
    AND r.start_time>=-8640000000000 AND r.end_time<=8640000000000";

// Bound the original SQLite key before DISTINCT, sorting or retaining a
// handle. Stripping an import prefix can collapse megabytes of separators.
pub(super) const VALID_PATH: &str =
    "typeof(r.path)='text' AND length(CAST(r.path AS BLOB)) BETWEEN 1 AND 4095";

pub(super) fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

// Browser catalogs live for one request. SQLite can spend the entire request
// grouping or ranking rows before the caller gets a chance to check active().
pub(super) fn limit_query_work(db: &mut rusqlite::Connection, end: Instant) -> Result<()> {
    // Stop oversized values inside SQLite, before a window partition
    // or temporary sort can copy a single unbounded imported row.
    db.set_limit(
        rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH,
        MAX_IMPORTED_TEXT as i32,
    )?;
    db.progress_handler(4096, Some(move || Instant::now() >= end))?;
    Ok(())
}

/// A private index boundary, never decoded from a browser request.
#[derive(Clone)]
pub struct ClipKey {
    // A ranked Jump can omit either end. A key without an edge includes
    // the pivot event from the beginning of the chosen browse direction.
    edge: Option<ClipEdge>,
}

impl ClipKey {
    fn after(edge: ClipEdge) -> Self {
        Self { edge: Some(edge) }
    }
}

#[derive(Clone)]
struct ClipEdge {
    start: f64,
    end: f64,
    path: String,
    inclusive: bool,
}

impl ClipEdge {
    fn from_clip(clip: &Clip) -> Result<Self> {
        let path = clip
            .journal
            .as_ref()
            .map(|key| &key.path)
            .or_else(|| clip.indexed.as_ref().map(|(_, _, path)| path))
            .ok_or_else(|| anyhow::anyhow!("Missing recording identity"))?;
        Ok(Self {
            start: clip.start,
            end: clip.end,
            path: path.clone(),
            inclusive: false,
        })
    }
}

#[derive(Default)]
pub struct Timeline {
    pub clips: Vec<(usize, Clip)>,
    pub previous: Option<ClipKey>,
    pub next: Option<ClipKey>,
}

/// Sort on the actual start, not the whole-second label shown in the UI.
/// Native motion groups have unique starts within one camera source.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct EventKey {
    pub start: f64,
    pub id: Option<String>,
    /// Imported end and label are kept only inside a session cursor.
    /// Inline keys from older clients do not contain these fields.
    #[serde(skip)]
    pub details: Option<(f64, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row: Option<i64>,
    #[serde(skip)]
    pub clip: Option<ClipKey>,
}

impl From<&Event> for EventKey {
    fn from(event: &Event) -> Self {
        Self {
            start: event.exact_start,
            id: event.id.clone(),
            details: Some((event.exact_end, event.label.clone())),
            row: event.row,
            clip: None,
        }
    }
}

impl From<Moment> for EventKey {
    fn from(at: Moment) -> Self {
        Self {
            start: at.0,
            row: None,
            clip: None,
            id: None,
            details: None,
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

    pub(super) fn edge(&self) -> Option<(&f64, &f64, &String)> {
        let edge = self.boundary()?.clip.as_ref()?.edge.as_ref()?;
        Some((&edge.start, &edge.end, &edge.path))
    }

    /// Apply after grouping by stream. Trimming input rows would create
    /// new native event starts. All cursor values are bound separately.
    pub(super) fn sql(&self, imported: bool) -> (String, String, &'static str) {
        match self {
            Self::Latest => (String::new(), String::new(), "DESC"),
            Self::Near(when) => {
                // Reserve an overlapping event before truncating a crowded
                // page. Follow still rechecks the exact clip in that window.
                let target = if imported && when.1.is_some() {
                    "(:target_start<=end_time AND (start_time=end_time OR :target_start<end_time) AND :target_end>start_time) DESC,"
                } else {
                    ""
                };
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
                    format!("{target}MAX(0,start_time - :at,:at - {end}) ASC,"),
                    "DESC",
                )
            }
            Self::Older(key) | Self::Newer(key) => {
                let (op, direction) = if matches!(self, Self::Newer(_)) {
                    (if key.clip.is_some() { ">=" } else { ">" }, "ASC")
                } else {
                    (if key.clip.is_some() { "<=" } else { "<" }, "DESC")
                };
                // Match SQLite's NULL-first ascending order for imported IDs.
                let predicate = if imported && key.details.is_some() {
                    format!(
                        "AND (start_time,id IS NOT NULL,COALESCE(id,'') COLLATE BINARY,
                              end_time,label COLLATE BINARY,position) {op}
                             (:start,:tie IS NOT NULL,COALESCE(:tie,''),:end,:label,COALESCE(:row,1))"
                    )
                } else if imported {
                    format!(
                        "AND (start_time,id IS NOT NULL,COALESCE(id,'') COLLATE BINARY,legacy_position) {op}
                             (:start,:tie IS NOT NULL,COALESCE(:tie,''),COALESCE(:row,1))"
                    )
                } else if self.edge().is_some() {
                    // Native groups are disjoint. Retention can change a
                    // group's start or split it even when the edge expires.
                    // Keep all groups on this side of the recording time,
                    // including any group still spanning the cut.
                    if matches!(self, Self::Newer(_)) {
                        "AND end_time > ?4".to_owned()
                    } else {
                        "AND start_time <= ?4".to_owned()
                    }
                } else {
                    format!("AND start_time {op} :start")
                };
                (predicate, String::new(), direction)
            }
        }
    }
}

impl Event {
    /// Newest first, including all ties that distinguish imported events.
    pub fn browse_order(&self, other: &Self) -> std::cmp::Ordering {
        other
            .exact_start
            .total_cmp(&self.exact_start)
            .then_with(|| other.id.cmp(&self.id))
            .then_with(|| other.exact_end.total_cmp(&self.exact_end))
            .then_with(|| other.label.cmp(&self.label))
            .then_with(|| other.row.cmp(&self.row))
    }

    pub(super) fn window(&self, at: Option<Moment>) -> Option<std::ops::Range<f64>> {
        let (left, right) = match at {
            Some(at) => (at.0 - Moment::RADIUS, at.0 + Moment::RADIUS),
            None => (self.exact_end - 3600., self.exact_end),
        };
        let overlap = self.exact_start.max(left)..self.exact_end.min(right);
        let point = self.exact_start == self.exact_end
            && (at.is_none() || (left..right).contains(&self.exact_start));
        (point || !overlap.is_empty()).then_some(overlap)
    }
}

enum PageDetail<'a> {
    Ordinary,
    Marked,
    Comparison,
    Follow(&'a Clip),
    Timeline(&'a EventPage),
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
    /// searching older overlaps when a newer seal fails to verify. A
    /// stream reader retains its source restriction and candidate budget.
    pub fn verified_clip_at(
        &self,
        cam: &Camera,
        at: f64,
        active: impl Fn() -> bool,
    ) -> Result<Option<Clip>> {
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
        let camera = self.camera_match(cam);
        let limit = if self.stream.is_some() {
            format!("LIMIT {}", MAX_CANDIDATES + 1)
        } else {
            String::new()
        };
        let mut query = self.search.prepare_cached(&format!(
            "SELECT r.path,r.start_time,r.end_time FROM recordings r
             WHERE {camera}
                AND r.start_time<=?2 AND r.end_time>?2 {filter}
               AND {VALID_BOUNDS} AND {VALID_PATH}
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
        self.read_page(cam, camera, at, limit, active, PageDetail::Ordinary)
            .map(|page| page.clips)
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
        self.read_page(cam, camera, at, limit, active, PageDetail::Marked)
            .map(|page| page.clips)
    }

    /// Reopen the original comparison in this page's archive, then rank it
    /// first within the same authorized event windows. A missing target must
    /// never cause the client to switch to another recording.
    pub fn follow_page_clips(
        &self,
        cam: &Camera,
        camera: usize,
        at: Moment,
        limit: usize,
        target: &Clip,
        active: impl Fn() -> bool,
    ) -> Result<Vec<(usize, Clip)>> {
        self.jump_clips(cam, camera, at, limit, Some(target), active)
            .map(|page| page.clips)
    }

    /// Rank a browser Jump or exact Follow, retaining an untimed route
    /// back into the pivot event if the ranked page had to split it.
    pub fn jump_clips(
        &self,
        cam: &Camera,
        camera: usize,
        at: Moment,
        limit: usize,
        target: Option<&Clip>,
        active: impl Fn() -> bool,
    ) -> Result<Timeline> {
        ensure!(
            !self.identity.native || (self.stream.is_some() && self.motion_listing),
            "Scoped motion archive required"
        );
        let detail = if let Some(target) = target {
            if !(target.start <= at.0 && at.0 < target.end)
                || self.open_clip_active(target, &active).is_err()
            {
                ensure!(active(), "Archive scan canceled");
                return Ok(Timeline::default());
            }
            PageDetail::Follow(target)
        } else {
            PageDetail::Marked
        };
        self.read_page(cam, camera, Some(at), limit, active, detail)
    }

    /// Imported comparisons must overlap a listed event as well as the
    /// playhead. Walk covering clips newest first until one opens.
    pub fn imported_comparison(
        &self,
        cam: &Camera,
        camera: usize,
        at: Moment,
        active: impl Fn() -> bool,
    ) -> Result<Option<Clip>> {
        ensure!(!self.identity.native, "Imported archive required");
        let mut page = self.read_page(cam, camera, Some(at), 1, active, PageDetail::Comparison)?;
        Ok(page.clips.pop().map(|(_, clip)| clip))
    }

    /// Browse in index order, continuing a split event before advancing
    /// to the next event. Native listings must remain stream-scoped.
    pub fn timeline_clips(
        &self,
        cam: &Camera,
        camera: usize,
        page: &EventPage,
        limit: usize,
        active: impl Fn() -> bool,
    ) -> Result<Timeline> {
        ensure!(
            !self.identity.native || (self.stream.is_some() && self.motion_listing),
            "Scoped motion archive required"
        );
        ensure!(page.moment().is_none(), "Untimed page required");
        self.read_page(cam, camera, None, limit, active, PageDetail::Timeline(page))
    }

    fn read_page(
        &self,
        cam: &Camera,
        camera: usize,
        at: Option<Moment>,
        limit: usize,
        active: impl Fn() -> bool,
        detail: PageDetail<'_>,
    ) -> Result<Timeline> {
        let with_marks = self.stream.is_none() || !matches!(detail, PageDetail::Ordinary);
        ensure!(
            self.events.len() <= if at.is_some() { MAX_CANDIDATES } else { 50 } && limit <= 512,
            "Oversized playback page"
        );
        ensure!(active(), "Archive scan canceled");
        let Some(journal) = self.clip_journal(cam)? else {
            return Ok(Timeline::default());
        };
        let mut args = Vec::<Value>::new();
        let mut spans = Vec::new();
        let compare = matches!(detail, PageDetail::Comparison);
        let jump = at.is_some()
            && (self.motion_listing || matches!(detail, PageDetail::Marked))
            && !matches!(detail, PageDetail::Follow(_));
        let mut ordered = self.events.iter().enumerate().collect::<Vec<_>>();
        if jump {
            ordered.sort_by(|(_, a), (_, b)| a.browse_order(b));
        }
        for (rank, (index, event)) in ordered.into_iter().enumerate() {
            if event.camera != camera {
                continue;
            }
            let Some(window) = event.window(at) else {
                continue;
            };
            // Match the browser's displayed half-open event bounds, including
            // the rounding used for a fractional native trigger.
            let contains =
                at.is_some_and(|when| event.start as f64 <= when.0 && when.0 < event.end as f64);
            spans.push("(?,?,?,?,?,?)");
            args.extend([
                Value::Integer(index as i64),
                Value::Real(event.exact_start),
                Value::Real(window.start),
                Value::Real(window.end),
                Value::Integer(i64::from(contains)),
                Value::Integer(rank as i64),
            ]);
        }
        if spans.is_empty() || limit == 0 {
            return Ok(Timeline::default());
        }
        args.push(cam.id.clone().into());
        if let Some(stream) = &self.stream {
            args.push(stream.source.clone().into());
        }
        let window_args = args.len();
        let forwards = matches!(detail, PageDetail::Timeline(EventPage::Newer(_)));
        // If the boundary event was removed, the first remaining event
        // must still start at its own edge, without a foreign clip filter.
        let resume = if let PageDetail::Timeline(page) = detail {
            page.boundary().and_then(|key| {
                let edge = key.clip.as_ref()?.edge.as_ref()?;
                let event = self.events.first()?;
                let same = if self.identity.native {
                    event.exact_start <= edge.start && edge.start < event.exact_end
                } else {
                    event.exact_start == key.start
                        && event.id == key.id
                        && event.row == key.row
                        && key.details.as_ref().is_some_and(|(end, label)| {
                            event.exact_end == *end && event.label == *label
                        })
                };
                same.then_some(edge)
            })
        } else {
            None
        };
        let boundary = if let Some(key) =
            resume.filter(|_| self.identity.native && !self.native_edge_present)
        {
            // The clip is gone, but a surviving group can still span its
            // time. Include all ties without imposing a stale end or path
            // on another recording, and do not repeat the opposite side.
            let op = if forwards { ">=" } else { "<=" };
            args.push(key.start.into());
            format!("AND (w.pos<>0 OR r.start_time {op} ?)")
        } else if let Some(key) = resume {
            let op = match (forwards, key.inclusive) {
                (true, false) => ">",
                (true, true) => ">=",
                (false, false) => "<",
                (false, true) => "<=",
            };
            args.extend([key.start.into(), key.end.into(), key.path.clone().into()]);
            format!(
                "AND (w.pos<>0 OR (r.start_time,r.end_time,r.path COLLATE BINARY) {op} (?,?,?))"
            )
        } else {
            String::new()
        };
        // Use the original index key, not the resolved filesystem path.
        // Imported rows can reference the same file for different spans.
        let priority = if let PageDetail::Follow(clip) = detail {
            let key = ClipEdge::from_clip(clip)?;
            args.extend([key.path.into(), key.start.into(), key.end.into()]);
            "(r.path COLLATE BINARY=? AND r.start_time=? AND r.end_time=?) DESC,"
        } else {
            ""
        };
        // Match nearestClip in the browser. Prefer an event containing the
        // playhead only on a distance tie, then follow display order. A clip
        // ending at the target seeks 100 ms back, so the next clip wins.
        let order = if compare {
            args.push(at.context("Missing comparison time")?.0.into());
            "r.start_time DESC,r.end_time DESC,position,r.path COLLATE BINARY".into()
        } else if let Some(when) = at {
            args.push(when.0.into());
            let ties = if jump {
                "w.contains_at DESC,w.display_rank,r.start_time,r.path COLLATE BINARY"
            } else {
                "r.end_time<=:at,r.start_time DESC,w.pos,r.path"
            };
            format!(
                "CASE WHEN r.start_time>:at THEN r.start_time-:at
                      WHEN r.end_time>:at THEN 0
                      ELSE ABS(:at-(r.start_time+MAX(0,r.end_time-r.start_time-0.1))) END,
                 {ties}"
            )
        } else if forwards {
            "w.pos,r.start_time,r.end_time,r.path COLLATE BINARY".into()
        } else {
            "w.pos,r.start_time DESC,r.end_time DESC,r.path COLLATE BINARY DESC".into()
        };
        // A native event starts at its first recording, even if the chosen
        // hour cuts a later clip. Imported events can begin mid-recording.
        let lower = if self.motion_listing {
            "AND r.start_time>=w.first"
        } else {
            ""
        };
        let bounds = if self.identity.native {
            VALID_BOUNDS
        } else {
            IMPORTED_BOUNDS
        };
        let windows = format!(
            "WITH windows(pos,first,lo,hi,contains_at,display_rank) AS (VALUES {})",
            spans.join(",")
        );
        let overlaps = "r.start_time<=w.hi AND (w.hi=w.lo OR r.start_time<w.hi)
                        AND r.end_time>w.lo";
        let scope = format!(
            "r.camera COLLATE BINARY=? AND typeof(r.camera)='text'
             AND {bounds} AND {VALID_PATH} {}",
            self.clip_filter(journal && self.motion_listing)?
        );
        let candidates = if compare {
            // Compare returns one file. Resolve its first matching window
            // without sorting or probing one copy per overlapping event.
            format!(
                "{windows}
                 SELECT DISTINCT r.path COLLATE BINARY,r.start_time,r.end_time,r.position
                 FROM (SELECT r.path,r.start_time,r.end_time,
                       (SELECT MIN(w.pos) FROM windows w WHERE {overlaps}) AS position
                       FROM recordings r WHERE {scope}
                         AND r.start_time<=:at AND r.end_time>:at) r
                 WHERE r.position IS NOT NULL"
            )
        } else {
            // Aliases resolved by an importer may produce duplicate index
            // rows. Keep each exact byte path and interval once per window,
            // before any candidate or clip limit is applied.
            let distinct = if self.identity.native { "" } else { "DISTINCT" };
            format!(
                "{windows}
                 SELECT {distinct} r.path COLLATE BINARY,r.start_time,r.end_time,w.pos
                 FROM windows w JOIN recordings r ON {scope} {lower} AND {overlaps}"
            )
        };
        let mut query = self.db.prepare_cached(&format!(
            "{candidates} {boundary} ORDER BY {priority}{order} LIMIT {}",
            MAX_CANDIDATES + 1
        ))?;
        let mut rows = query.query(params_from_iter(&args))?;
        let mut examined_per_event = vec![0_i64; self.events.len()];
        let mut capped = false;
        let mut clips = Vec::new();
        let mut included = vec![false; self.events.len()];
        let mut count = 0;
        for examined in 0.. {
            if clips.len() == limit {
                capped = true;
                break;
            }
            ensure!(active(), "Archive scan canceled");
            let Some(row) = rows.next()? else { break };
            // At the event cap, more rows only fill already selected
            // events. A requested comparison is ranked first, so reaching
            // this budget cannot change whether the target is listed.
            if examined == MAX_CANDIDATES
                && at.is_some()
                && (count == 50 || matches!(detail, PageDetail::Follow(_)))
            {
                capped = true;
                break;
            }
            ensure!(examined < MAX_CANDIDATES, EXHAUSTED);
            let index = row.get::<_, usize>(3)?;
            if count == 50 && !included[index] {
                continue;
            }
            examined_per_event[index] += 1;
            if let Some(mut clip) =
                self.checked_media(cam, journal, self.motion_listing, row, with_marks)?
            {
                clip.exact_index = true;
                // Jump and Compare verify the winner before it consumes
                // a slot. The rest are checked on demand at playback.
                if (jump || compare)
                    && clips.is_empty()
                    && self.open_clip_active(&clip, &active).is_err()
                {
                    ensure!(active(), "Archive scan canceled");
                    continue;
                }
                if !included[index] {
                    count += 1;
                    included[index] = true;
                }
                clips.push((index, clip));
            }
        }
        let mut result = Timeline::default();
        if matches!(detail, PageDetail::Timeline(_)) {
            if let Some(boundary) = resume {
                result.previous = Some(ClipKey::after(match clips.first() {
                    Some((0, first)) => ClipEdge::from_clip(first)?,
                    // Retention can empty just the unseen side of a split
                    // event. Reverse from the last displayed clip, including
                    // that clip, without applying its key to another event.
                    _ => ClipEdge {
                        inclusive: true,
                        ..boundary.clone()
                    },
                }));
            }
            // One index-only lookahead does not open another file or
            // exceed the candidate budget, even on its very last row.
            if let Some((event, last)) = clips.last().filter(|_| clips.len() == limit) {
                if let Some(row) = rows.next()? {
                    if row.get::<_, usize>(3)? == *event {
                        result.next = Some(ClipKey::after(ClipEdge::from_clip(last)?));
                    }
                }
            }
        }
        clips.sort_by(|(a, first), (b, second)| {
            a.cmp(b).then_with(|| first.start.total_cmp(&second.start))
        });
        if capped && at.is_some() && matches!(detail, PageDetail::Marked | PageDetail::Follow(_)) {
            if let Some((pivot, _)) = clips.first() {
                // Ranking can skip both ends of this event. Look one
                // distinct index row past the examined count, without
                // opening any more files. A complete pivot stays strict.
                ensure!(active(), "Archive scan canceled");
                args.truncate(window_args);
                args.extend([
                    Value::Integer(*pivot as i64),
                    Value::Integer(examined_per_event[*pivot]),
                ]);
                let mut probe = self
                    .db
                    .prepare_cached(&format!("{candidates} AND w.pos=? LIMIT 1 OFFSET ?"))?;
                if probe.exists(params_from_iter(args))? {
                    result.next = Some(ClipKey { edge: None });
                }
            }
        }
        result.clips = clips;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_page_requires_the_exact_published_edge_on_a_restored_index() -> Result<()> {
        use crate::model::{stream_identity, Config};
        let root = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../../cameras.example.toml"))?;
        cfg.store = Some(root.path().to_owned());
        let db = rusqlite::Connection::open(root.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE recordings(camera TEXT COLLATE NOCASE,path TEXT COLLATE NOCASE PRIMARY KEY,start_time,end_time);
             CREATE TABLE motion_clips(camera TEXT COLLATE NOCASE,path TEXT COLLATE NOCASE PRIMARY KEY,start_time,end_time,state);
             CREATE TABLE motion_origins(path TEXT COLLATE NOCASE PRIMARY KEY,source TEXT COLLATE NOCASE);
             INSERT INTO recordings VALUES('gate','clip',10,20),('gate','other',15,25);
             INSERT INTO motion_clips SELECT *,1 FROM recordings;",
        )?;
        db.execute(
            "INSERT INTO motion_origins SELECT path,? FROM recordings",
            [stream_identity(&cfg.camera[0])],
        )?;
        let mut key = EventKey::from(Moment::new(10).unwrap());
        key.clip = Some(ClipKey::after(ClipEdge {
            start: 10.,
            end: 20.,
            path: "clip".into(),
            inclusive: false,
        }));
        let page = EventPage::Newer(key);
        let present = || -> Result<bool> {
            let result = Archive::camera_event_page(&cfg, true, 0, 50, &page)?;
            assert_eq!(result.events.len(), 1);
            Ok(result.native_edge_present)
        };
        assert!(present()?);
        for change in [
            "UPDATE recordings SET path='CLIP' WHERE path='clip';
             UPDATE motion_clips SET path='CLIP' WHERE path='clip';
             UPDATE motion_origins SET path='CLIP' WHERE path='clip'",
            "UPDATE motion_clips SET camera='GATE' WHERE path='clip'",
            "UPDATE recordings SET camera='GATE' WHERE path='clip'",
            "UPDATE motion_origins SET path='CLIP' WHERE path='clip'",
            "UPDATE motion_clips SET path='CLIP' WHERE path='clip'",
            "UPDATE motion_origins SET source=upper(source) WHERE path='clip'",
        ] {
            db.execute_batch("BEGIN")?;
            db.execute_batch(change)?;
            db.execute_batch("COMMIT")?;
            assert!(!present()?, "{change}");
            db.execute_batch(
                "UPDATE recordings SET camera='gate',path='clip' WHERE path='clip';
                 UPDATE motion_clips SET camera='gate',path='clip' WHERE path='clip';
                 UPDATE motion_origins SET path='clip',source=lower(source) WHERE path='clip'",
            )?;
            assert!(present()?);
        }
        // The neighboring clip keeps the page populated. A second stream
        // claiming this exact edge must still invalidate its strict cutoff.
        db.execute_batch(
            "ALTER TABLE motion_origins RENAME TO original;
             CREATE TABLE motion_origins AS SELECT * FROM original;
             INSERT INTO motion_origins VALUES('clip','other stream');",
        )?;
        assert!(!present()?);
        db.execute_batch(
            "UPDATE motion_origins SET path=CAST(path AS BLOB) WHERE source='other stream'",
        )?;
        assert!(!present()?);
        db.execute_batch("DELETE FROM motion_origins WHERE typeof(path)='blob'")?;
        assert!(present()?);

        // A disputed or pending alias invalidates the cursor and the group
        // together. The neighboring clip still makes this page readable.
        db.execute_batch(
            "CREATE TABLE motion_disputes(path TEXT PRIMARY KEY);
             INSERT INTO motion_disputes VALUES('./clip');",
        )?;
        assert!(!present()?);
        db.execute_batch("DELETE FROM motion_disputes")?;
        assert!(present()?);
        db.execute_batch("INSERT INTO motion_clips VALUES('garage','./clip',10,20,2)")?;
        assert!(!present()?);
        db.execute_batch("DELETE FROM motion_clips WHERE path='./clip'")?;
        assert!(present()?);
        Ok(())
    }

    #[test]
    fn oversized_sort_input_is_stopped_inside_sqlite() -> Result<()> {
        let mut db = rusqlite::Connection::open_in_memory()?;
        limit_query_work(&mut db, deadline())?;
        let err = db
            .query_row(
                "SELECT row_number() OVER (ORDER BY zeroblob(?1))",
                [MAX_IMPORTED_TEXT + 1],
                |row| row.get::<_, usize>(0),
            )
            .unwrap_err();
        assert_eq!(err.sqlite_error_code(), Some(rusqlite::ErrorCode::TooBig));
        Ok(())
    }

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
