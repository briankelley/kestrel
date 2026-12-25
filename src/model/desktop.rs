//! Desktop archive queries use the workstation's local civil clock.
mod day;
use super::{page::VALID_BOUNDS, Archive, Camera, Clip, ClipScan, Event};
use anyhow::{ensure, Result};
pub use day::{Coverage, RecordingDay};
use glib::{DateTime, TimeType, TimeZone};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;
const DAYS: usize = 400;
const LABELS: usize = 256;
const RESULTS: usize = 5000;
const CIVIL_TIME: Range<i64> = -62_135_596_800..253_402_300_800;

impl Archive {
    /// A sort or an unindexed scan can spend the entire request inside
    /// SQLite before returning a single row. Scope cancellation to this
    /// desktop read only. Stream readers already have their own deadline.
    pub fn desktop_read<T>(
        &mut self,
        canceled: impl Fn() -> bool + Send + Sync + 'static,
        read: impl FnOnce(&Self) -> Result<T>,
    ) -> Result<T> {
        ensure!(self.stream.is_none(), "Desktop archive required");
        let canceled = std::sync::Arc::new(canceled);
        let check = canceled.clone();
        self.db.progress_handler(4096, Some(move || check()))?;
        let check = canceled.clone();
        self.search.progress_handler(4096, Some(move || check()))?;
        self.canceled = Some(canceled);
        let result = read(self);
        self.canceled = None;
        self.search.progress_handler(0, None::<fn() -> bool>)?;
        self.db.progress_handler(0, None::<fn() -> bool>)?;
        result
    }

    /// Read published desktop clips in reverse motion_expiry index order.
    /// With the latest end first, the earliest start in each run is its
    /// boundary, even for nested clips. Once end + 1 is before that boundary
    /// no remaining clip can bridge the gap.
    pub(super) fn read_motion(
        &mut self,
        cameras: &[Camera],
        selected: Option<&Camera>,
        filter: &DesktopFilter,
    ) -> Result<bool> {
        ensure!(
            self.identity.native && self.stream.is_none(),
            "Native desktop archive required"
        );
        let mut scan = Scan::new(filter, TimeZone::local())?;
        let mut pending = vec![None::<(Range<f64>, [u8; 3])>; cameras.len()];
        // One open run per camera. A quiet camera's only event may be
        // the newest yet close last. Keep testing filters after the cap.
        let mut latest = BTreeMap::new();
        let mut capped = false;
        let mut collect = |camera: usize, (span, scores): (Range<f64>, [u8; 3])| {
            // A person can be seen in a clip that also contains a vehicle.
            // Labels supplement motion, they never replace the event identity.
            let mut label = "motion";
            scan.labels.insert(label.into());
            for (kind, score) in ["person", "vehicle", "animal"].into_iter().zip(scores) {
                if score > 0 {
                    scan.labels.insert(kind.into());
                    if scan.label == Some(kind) {
                        label = kind;
                    }
                }
            }
            let Some(target) = scan.match_time(label, span.start, span.end) else {
                return;
            };
            // Nonnegative finite timestamps have the same ordering as their
            // bits. Normalize signed zero and break ties by camera ID.
            let key = (Reverse(span.start.abs().to_bits()), &cameras[camera].id);
            latest.insert(key, (camera, span, target, scores));
            if latest.len() > RESULTS {
                latest.pop_last();
                capped = true;
            }
        };
        let scope = if selected.is_some() {
            "AND m.camera COLLATE BINARY=?1 AND typeof(m.camera)='text'"
        } else {
            ""
        };
        // Optional annotations must never hide unclassified or older footage.
        let basic = format!(
            "SELECT m.camera,m.start_time,m.end_time,0,0,0 FROM motion_clips m
             WHERE m.state=1 {scope} ORDER BY m.end_time DESC"
        );
        // Keep the same valid intervals as grouped_motion_sql. Otherwise
        // one malformed row would force a motion-only fallback for every
        // camera, losing valid labels on unrelated clips.
        let annotated=format!("SELECT m.camera,m.start_time,m.end_time,o.person,o.vehicle,o.animal
             FROM motion_clips m LEFT JOIN kestrel_objects o
             ON m.path COLLATE BINARY=o.path AND typeof(m.path)='text' AND typeof(o.path)='text'
               AND m.camera COLLATE BINARY=o.camera AND typeof(o.camera)='text'
               AND m.modified COLLATE BINARY=o.stamp AND typeof(m.modified)='text' AND typeof(o.stamp)='text'
               AND m.start_time=o.start_time
               AND m.end_time=o.end_time AND m.bytes=o.bytes AND m.inode=o.inode
               AND EXISTS (SELECT 1 FROM recordings r JOIN motion_origins x ON r.path COLLATE BINARY=x.path
                           WHERE typeof(r.path)='text' AND typeof(x.path)='text'
                             AND r.path COLLATE BINARY=m.path AND r.camera COLLATE BINARY=m.camera
                             AND typeof(r.camera)='text' AND r.start_time=m.start_time
                             AND r.end_time=m.end_time AND r.bytes=m.bytes
                             AND x.source COLLATE BINARY=o.source AND typeof(x.source)='text'
                             AND typeof(o.source)='text' AND x.kestrel_trigger_ms=o.trigger_ms)
             WHERE m.state=1 {scope}
               AND typeof(m.start_time) IN ('integer','real')
               AND typeof(m.end_time) IN ('integer','real')
               AND m.start_time>=0 AND m.end_time>m.start_time AND m.end_time<=253402300800
             ORDER BY m.end_time DESC");
        let mut stmt = self
            .db
            .prepare(&annotated)
            .or_else(|_| self.db.prepare(&basic))?;
        let mut rows = stmt.query(rusqlite::params_from_iter(selected.map(|c| &c.id)))?;
        while let Some(row) = rows.next()? {
            let Ok(id) = row.get_ref(0)?.as_str() else {
                continue;
            };
            let Some(camera) = cameras.iter().position(|c| c.id == id) else {
                continue;
            };
            // Only well-formed numeric intervals support the reverse sweep.
            // Discard all partial results and defer to SQL on other inputs.
            let (Ok(start), Ok(end)) = (row.get::<_, f64>(1), row.get::<_, f64>(2)) else {
                return Ok(false);
            };
            if !(0.0..=253_402_300_800.0).contains(&end) || !(0.0..=end).contains(&start) {
                return Ok(false);
            }
            if start == end {
                continue;
            }
            let scores = std::array::from_fn(|i| {
                row.get::<_, u8>(3 + i)
                    .ok()
                    .filter(|&v| v <= 100)
                    .unwrap_or(0)
            });
            let open = &mut pending[camera];
            if let Some((span, previous)) = open {
                if end + 1.0 >= span.start {
                    span.start = start.min(span.start);
                    for (old, score) in previous.iter_mut().zip(scores) {
                        *old = (*old).max(score);
                    }
                    continue;
                }
            }
            if let Some(closed) = open.replace((start..end, scores)) {
                collect(camera, closed);
            }
        }
        for (camera, span) in pending.into_iter().enumerate() {
            if let Some(span) = span {
                collect(camera, span);
            }
        }
        scan.overview.capped = capped;
        for (camera, span, target, scores) in latest.into_values() {
            if scores != [0; 3] {
                scan.overview.objects.resize(self.events.len(), [0; 3]);
                scan.overview.objects.push(scores);
            }
            let start = span.start as i64;
            scan.overview.seek.push((target > start).then_some(target));
            self.events.push(Event {
                row: None,
                id: None,
                camera,
                label: "motion".to_owned(),
                exact_start: span.start,
                exact_end: span.end,
                start,
                end: span.end.ceil() as i64,
                duration: span.end - span.start,
                thumbnail: None,
            });
        }
        self.overview = scan.finish();
        Ok(true)
    }

    /// Find the nearest verified clip on one side of a gap. Order the
    /// previous side by end so a nested recording can't hide a longer one.
    pub fn adjacent_clip(
        &self,
        camera: &Camera,
        at: f64,
        earlier: bool,
        active: impl Fn() -> bool,
    ) -> Result<Option<Clip>> {
        ensure!(self.stream.is_none(), "Desktop archive required");
        ensure!(at.is_finite() && active(), "Invalid time search");
        let Some(journal) = self.clip_journal(camera)? else {
            return Ok(None);
        };
        let side = if earlier {
            "start_time<?2 AND end_time<=?2 ORDER BY end_time DESC,start_time DESC,path"
        } else {
            "start_time>?2 ORDER BY start_time,end_time DESC,path"
        };
        let scope = self.camera_match(camera);
        let mut query = self.search.prepare_cached(&format!(
            "SELECT path,start_time,end_time FROM recordings r WHERE {scope} AND {VALID_BOUNDS} AND {side}"
        ))?;
        let mut rows = query.query((&camera.id, at))?;
        while let Some(row) = rows.next()? {
            ensure!(active(), "Time search canceled");
            if let Some(clip) = self.checked_clip(camera, journal, false, row)? {
                if self.open_clip_active(&clip, &active).is_ok() {
                    return Ok(Some(clip));
                }
                ensure!(active(), "Archive scan canceled");
            }
        }
        Ok(None)
    }

    /// A comparison covers the minute around the pinned instant, regardless
    /// of the date, event kind or camera filter on the original result list.
    /// Include whole clips, even if a segment starts before the window.
    pub fn comparison_clips(
        &self,
        cam: &Camera,
        at: f64,
        active: impl Fn() -> bool,
    ) -> Result<Vec<Clip>> {
        self.comparison_context(cam, at, None, active)
    }

    /// When a comparison or time jump already has a verified target,
    /// excessive context may be omitted. Never substitute a nearby clip.
    pub fn comparison_clips_for(
        &self,
        cam: &Camera,
        at: f64,
        wanted: &Clip,
        active: impl Fn() -> bool,
    ) -> Result<Vec<Clip>> {
        let camera = wanted
            .journal
            .as_ref()
            .map(|key| &key.camera)
            .or_else(|| wanted.indexed.as_ref().map(|(_, id, _)| id));
        ensure!(
            camera == Some(&cam.id) && (wanted.start..wanted.end).contains(&at),
            "Invalid comparison target"
        );
        self.comparison_context(cam, at, Some(wanted), active)
    }

    fn comparison_context(
        &self,
        cam: &Camera,
        at: f64,
        wanted: Option<&Clip>,
        active: impl Fn() -> bool,
    ) -> Result<Vec<Clip>> {
        ensure!(self.stream.is_none(), "Desktop archive required");
        ensure!(at.is_finite() && active(), "Invalid comparison request");
        let mut clips = Vec::new();
        // Bound even a malformed import containing many coincident rows.
        let scan = ClipScan {
            range: at - 30.0..at + 30.0,
            grouped: false,
            motion: false,
            max_rows: Some(512),
        };
        let truncated = self.visit_clips(cam, scan, &active, |clip| clips.push(clip))?;
        // Only reaching the row budget permits this fallback. I/O errors,
        // cancellation and changes since discovery must still abort.
        if let Some(target) = wanted {
            ensure!(active(), "Time search canceled");
            if !truncated {
                ensure!(
                    clips
                        .iter()
                        .any(|clip| clip.end == target.end && clip.same_recording(target)),
                    super::LookupFailure::ClipGone
                );
            }
            if let Err(error) = self.open_clip_active(target, &active) {
                ensure!(active(), "Time search canceled");
                // Only proven expiry can advance a bookmark to its next
                // overlap. Do not hide I/O errors or a changed archive.
                if error.downcast_ref() == Some(&nix::errno::Errno::ENOENT) {
                    return Err(super::LookupFailure::ClipGone.into());
                }
                return Err(error);
            }
            if truncated {
                return Ok(vec![target.clone()]);
            }
        } else {
            ensure!(!truncated, "Too many comparison recordings");
        }
        Ok(clips)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DesktopFilter {
    /// Local calendar date, YYYY-MM-DD.
    pub day: Option<String>,
    /// Local hour, 0 through 23. Either occurrence of a repeated hour matches.
    pub hour: Option<u8>,
    pub label: Option<String>,
}

impl DesktopFilter {
    /// The contiguous local hour or day containing a scan match. Coalesce
    /// adjoining UTC intervals when the clocks repeat an hour. Never let
    /// padded event footage cross the exclusive upper boundary on open.
    pub fn playback_range(&self, at: i64, zone: TimeZone) -> Result<Range<i64>> {
        ensure!(CIVIL_TIME.contains(&at), "Invalid event time");
        let offset = zone.offset(zone.find_interval(TimeType::Universal, at));
        let mut scan = Scan::new(self, zone)?;
        let day = scan
            .day
            .unwrap_or_else(|| (at + i64::from(offset)).div_euclid(DAY) * DAY);
        let from = day + scan.hour.unwrap_or(0);
        let until = from + if scan.hour.is_some() { HOUR } else { DAY };
        let mut matched: Option<Range<i64>> = None;
        for (local, offset) in scan.clock.local(from - DAY..until + DAY) {
            let part = local.start.max(from) - offset..local.end.min(until) - offset;
            if part.is_empty() {
                continue;
            }
            match &mut matched {
                Some(range) if range.end == part.start => range.end = part.end,
                Some(range) if range.contains(&at) => break,
                _ => matched = Some(part),
            }
        }
        matched
            .filter(|range| range.contains(&at))
            .ok_or_else(|| anyhow::anyhow!("Local playback interval changed"))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overview {
    /// Local dates, newest first, before date/hour/label filtering.
    pub days: Vec<String>,
    pub labels: Vec<String>,
    /// More than 5,000 rows matched the current filters.
    pub capped: bool,
    pub overview_capped: bool,
    /// Per result, the first matching Unix second if later than its start.
    pub seek: Vec<Option<i64>>,
    /// Peak person, vehicle and animal confidence per native motion event.
    pub objects: Vec<[u8; 3]>,
}

// Work on half-open intervals of Unix seconds. Local calendar boundaries
// occur at integral seconds, so floor(start)..ceil(end) retains even a
// fractional overlap without including the exact end of an event.
struct Clock {
    zone: TimeZone,
    cached: Range<i64>,
    offset: i64,
}

impl Clock {
    // Split UTC intervals at timezone transitions, not presumed 24-hour
    // local midnights. This also handles a missing or repeated partial hour.
    fn local(&mut self, mut utc: Range<i64>) -> impl Iterator<Item = (Range<i64>, i64)> + '_ {
        std::iter::from_fn(move || {
            if utc.is_empty() {
                return None;
            }
            if !self.cached.contains(&utc.start) {
                let interval = |t| self.zone.find_interval(TimeType::Universal, t);
                // Most events fit in the same UTC day as the preceding one.
                let mut lo = utc.start.div_euclid(DAY) * DAY;
                let mut hi = (lo + DAY).max(utc.end);
                let last = interval(hi - 1);
                if interval(lo) != last {
                    lo = utc.start;
                    let current = interval(lo);
                    if current != last {
                        let mut left = lo;
                        while hi - left > 1 {
                            let mid = left + (hi - left) / 2;
                            if interval(mid) == current {
                                left = mid;
                            } else {
                                hi = mid;
                            }
                        }
                    }
                }
                self.offset = i64::from(self.zone.offset(interval(lo)));
                self.cached = lo..hi;
            }
            let until = self.cached.end.min(utc.end);
            let local = utc.start + self.offset..until + self.offset;
            utc.start = until;
            Some((local, self.offset))
        })
    }
}

pub(super) struct Scan<'a> {
    clock: Clock,
    day: Option<i64>,
    hour: Option<i64>,
    label: Option<&'a str>,
    days: BTreeSet<i64>,
    labels: BTreeSet<String>,
    overview: Overview,
}

impl<'a> Scan<'a> {
    pub(super) fn new(filter: &'a DesktopFilter, zone: TimeZone) -> Result<Self> {
        ensure!(filter.hour.is_none_or(|h| h < 24), "Invalid local hour");
        let day = if let Some(day) = &filter.day {
            ensure!(
                day.len() == 10
                    && day.bytes().enumerate().all(|(i, ch)| {
                        if i == 4 || i == 7 {
                            ch == b'-'
                        } else {
                            ch.is_ascii_digit()
                        }
                    }),
                "Invalid local date"
            );
            // A wall-clock coordinate only. UTC offsets are applied per
            // event below, without guessing which instance of 01:00 to use.
            Some(DateTime::from_iso8601(&format!("{day}T00:00:00Z"), None)?.to_unix())
        } else {
            None
        };
        Ok(Self {
            clock: Clock {
                zone,
                cached: 0..0,
                offset: 0,
            },
            day,
            hour: filter.hour.map(|hour| i64::from(hour) * HOUR),
            label: filter.label.as_deref(),
            days: BTreeSet::new(),
            labels: BTreeSet::new(),
            overview: Overview::default(),
        })
    }

    // The selectors describe the whole chosen source and camera, including
    // rows outside the result cap and dates spanned by overnight recordings.
    fn observe(&mut self, label: &str, mut range: Range<i64>) {
        if !self.labels.contains(label) {
            if self.labels.len() < LABELS {
                self.labels.insert(label.to_owned());
            } else {
                self.overview.overview_capped = true;
            }
        }
        // An imported row can claim years of footage. At most the newest
        // 400 distinct dates matter. Allow for offsets at both endpoints.
        let earliest = range.end - (DAYS as i64 + 2) * DAY;
        if range.start < earliest {
            self.overview.overview_capped = true;
            range.start = earliest;
        }
        for (local, _) in self.clock.local(range) {
            let first = local.start.div_euclid(DAY);
            let last = (local.end - 1).div_euclid(DAY);
            for day in (first..=last).rev() {
                if self.days.len() == DAYS && self.days.first().is_some_and(|&old| day < old) {
                    self.overview.overview_capped = true;
                    break;
                }
                self.days.insert(day);
                if self.days.len() > DAYS {
                    self.days.pop_first();
                    self.overview.overview_capped = true;
                }
            }
        }
    }

    fn target(&mut self, mut range: Range<i64>) -> Option<i64> {
        let (day, hour) = (self.day, self.hour);
        if let Some(date) = day {
            // Bound the transition search even on extremely long events.
            range.start = range.start.max(date - DAY);
            range.end = range.end.min(date + 2 * DAY);
        } else if hour.is_none() {
            return Some(range.start);
        }
        self.clock.local(range).find_map(|(local, offset)| {
            let midnight = day.unwrap_or_else(|| local.start.div_euclid(DAY) * DAY);
            let mut from = midnight + hour.unwrap_or(0);
            let width = if hour.is_some() { HOUR } else { DAY };
            if day.is_none() && from + width <= local.start {
                from += DAY;
            }
            let start = local.start.max(from);
            (start < local.end.min(from + width)).then_some(start - offset)
        })
    }

    fn match_time(&mut self, label: &str, start: f64, end: f64) -> Option<i64> {
        if !(CIVIL_TIME.start as f64..CIVIL_TIME.end as f64).contains(&start)
            || !(start..=CIVIL_TIME.end as f64).contains(&end)
        {
            return None;
        }
        let from = start.floor() as i64;
        // Imported instantaneous detections still belong to their own second.
        let range = from..(end.ceil() as i64).max(from + 1);
        self.observe(label, range.clone());
        if self.overview.capped || self.label.is_some_and(|wanted| wanted != label) {
            return None;
        }
        self.target(range)
    }

    pub(super) fn accepts(&mut self, label: &str, start: f64, end: f64) -> bool {
        let Some(target) = self.match_time(label, start, end) else {
            return false;
        };
        if self.overview.seek.len() == RESULTS {
            self.overview.capped = true;
            return false;
        }
        self.overview
            .seek
            .push((target > start.floor() as i64).then_some(target));
        true
    }

    pub(super) fn finish(mut self) -> Overview {
        self.overview.labels = self.labels.into_iter().collect();
        self.overview.days = self
            .days
            .into_iter()
            .rev()
            .filter_map(|day| {
                DateTime::from_unix_utc(day * DAY)
                    .ok()?
                    .format("%Y-%m-%d")
                    .ok()
                    .map(|s| s.to_string())
            })
            .collect();
        self.overview
    }
}

#[cfg(test)]
mod tests {
    use super::super::Config;
    use super::*;
    use std::cell::Cell;
    use std::path::Path;

    fn unix(text: &str) -> i64 {
        DateTime::from_iso8601(text, None).unwrap().to_unix()
    }

    #[test]
    fn object_evidence_combines_across_clips_without_relabeling_or_matching_replaced_media(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(dir.path().to_owned());
        let db = rusqlite::Connection::open(dir.path().join("index.db"))?;
        db.execute_batch("CREATE TABLE motion_clips(camera,start_time REAL,end_time REAL,state,path,modified);
            INSERT INTO motion_clips VALUES('gate',100,110,1,'a','v1'),('gate',110,120,1,'b','v1'),('gate',150,160,1,'c','v2'),
                ('gate',-1,5,1,'negative','v1'),('gate',170,1e999,1,'infinite','v1'),('gate',180,'bad',1,'text','v1');
            ALTER TABLE motion_clips ADD COLUMN bytes DEFAULT 4;
            ALTER TABLE motion_clips ADD COLUMN inode DEFAULT 10;
            CREATE TABLE recordings AS SELECT path,camera,start_time,end_time,bytes FROM motion_clips;
            CREATE TABLE motion_origins AS SELECT path,'stream' source,x'00000000' kestrel_trigger_ms FROM motion_clips;
            CREATE TABLE kestrel_objects(camera,start_time,path,stamp,person,vehicle,animal,end_time,bytes,inode,source,trigger_ms);
            INSERT INTO kestrel_objects VALUES('gate',100,'a','v1',83,0,0,110,4,10,'stream',x'00000000'),
                ('gate',110,'b','v1',61,77,0,120,4,10,'stream',x'00000000'),
                ('gate',150,'c','v1',0,0,98,160,4,10,'stream',x'00000000');")?;
        for (label, count) in [("person", 1), ("vehicle", 1), ("animal", 0), ("motion", 2)] {
            let archive = Archive::desktop_filtered(
                &cfg,
                true,
                false,
                None,
                &DesktopFilter {
                    label: Some(label.into()),
                    ..DesktopFilter::default()
                },
            )?;
            assert_eq!(archive.events.len(), count);
            if count > 0 {
                if label == "motion" {
                    assert_eq!(archive.events[0].start, 150);
                    assert_eq!(archive.overview.objects[0], [0, 0, 0]);
                }
                assert_eq!(archive.events[count - 1].start, 100);
                assert_eq!(archive.overview.objects[count - 1], [83, 77, 0]);
                assert!(archive.events.iter().all(|e| e.label == "motion"));
            }
        }
        Ok(())
    }
    #[test]
    fn object_labels_cannot_outlive_the_publication_they_describe() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(dir.path().to_owned());
        let db = rusqlite::Connection::open(dir.path().join("index.db"))?;
        db.execute_batch("CREATE TABLE motion_clips(camera TEXT COLLATE NOCASE,start_time REAL,end_time REAL,state,path TEXT COLLATE NOCASE,modified,bytes,inode);
            INSERT INTO motion_clips VALUES('gate',1,2,1,'a','v1',10,44);
            CREATE TABLE motion_origins(path,source TEXT COLLATE NOCASE,kestrel_trigger_ms);
            INSERT INTO motion_origins VALUES('a','stream',x'00000000');
            CREATE TABLE recordings(path TEXT COLLATE NOCASE,camera TEXT COLLATE NOCASE,start_time,end_time,bytes);
            INSERT INTO recordings VALUES('a','gate',1,2,10);
            CREATE TABLE kestrel_objects(camera,start_time,path,stamp,person,vehicle,animal,end_time,bytes,inode,source,trigger_ms);
            INSERT INTO kestrel_objects VALUES('gate',1,'a','v1',83,0,0,2,10,44,'stream',x'00000000');")?;
        let events = |label: &str| -> Result<_> {
            Ok(Archive::desktop_filtered(
                &cfg,
                true,
                false,
                None,
                &DesktopFilter {
                    label: Some(label.into()),
                    ..DesktopFilter::default()
                },
            )?
            .events
            .len())
        };
        assert_eq!(events("person")?, 1);
        for change in [
            "UPDATE kestrel_objects SET camera='Gate'",
            "UPDATE kestrel_objects SET path='A'",
            "UPDATE recordings SET camera='GATE'",
            "UPDATE recordings SET path='A'",
            "UPDATE motion_origins SET path='A'",
            "UPDATE motion_origins SET source='STREAM'",
            "UPDATE recordings SET end_time=3",
            "UPDATE recordings SET end_time=3; UPDATE motion_clips SET end_time=3",
            "UPDATE recordings SET bytes=12; UPDATE motion_clips SET bytes=12",
            "UPDATE motion_clips SET inode=45",
            "UPDATE motion_origins SET source='replacement'",
            "UPDATE motion_origins SET kestrel_trigger_ms=x'01000000'",
            "UPDATE kestrel_objects SET end_time=NULL",
        ] {
            db.execute_batch("BEGIN")?;
            db.execute_batch(change)?;
            db.execute_batch("COMMIT")?;
            assert_eq!(events("person")?, 0, "{change}");
            assert_eq!(events("motion")?, 1, "{change}");
            db.execute_batch(
                "UPDATE recordings SET camera='gate',path='a',bytes=10,end_time=2;
              UPDATE motion_clips SET bytes=10,inode=44,end_time=2;
              UPDATE motion_origins SET path='a',source='stream',kestrel_trigger_ms=x'00000000';
              UPDATE kestrel_objects SET camera='gate',path='a',end_time=2;",
            )?;
        }
        cfg.camera.push(Camera {
            id: "Gate".into(),
            ..cfg.camera[0].clone()
        });
        db.execute_batch("INSERT INTO motion_clips VALUES('Gate',5,6,1,'b','v2',10,45)")?;
        for drop_labels in [false, true] {
            if drop_labels {
                db.execute_batch("DROP TABLE kestrel_objects")?;
            }
            let scoped = Archive::desktop(&cfg, true, false, Some(0))?;
            assert_eq!(scoped.events.len(), 1);
            assert_eq!(scoped.events[0].camera, 0);
        }
        Ok(())
    }

    #[test]
    fn desktop_journal_matches_the_sql_view_across_cameras_filters_and_limit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(dir.path().to_owned());
        cfg.camera.push(Camera {
            id: "quiet".into(),
            ..cfg.camera[0].clone()
        });
        let db = rusqlite::Connection::open(dir.path().join("index.db"))?;
        let zero = DateTime::from_local(2025, 2, 12, 0, 0, 0.)?.to_unix();
        // Interleave tied starts that straddle the cap. The newest event
        // belongs to a camera with no earlier gap, so it closes last.
        db.execute_batch(&format!(
            "CREATE TABLE motion_clips(camera,start_time REAL,end_time REAL,state);
             CREATE INDEX motion_expiry ON motion_clips(state,end_time);
             WITH RECURSIVE ticks(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ticks WHERE n<3000),
                cameras(id) AS (VALUES('gate'),('garage'))
             INSERT INTO motion_clips SELECT id,{zero}+20*n+0.25,{zero}+20*n+8,1 FROM ticks,cameras;
             INSERT INTO motion_clips VALUES
                ('quiet',{zero}+61000.125,{zero}+62000.0005,1),
                ('gate',{zero}-10.5,{zero}+3.25,1),
                ('gate',{zero}+0.25,{zero}+1,1),
                ('gate',{zero}+4.25,{zero}+8,1),
                ('gate',{zero}+9.0001,{zero}+12,1),
                ('garage',{zero}-2,{zero},1);
             CREATE TABLE motion_events AS {};",
            super::super::motion_events_sql(false)
        ))?;
        let list = |filter: &DesktopFilter| -> Result<_> {
            let archive = Archive::desktop_filtered(&cfg, true, false, None, filter)?;
            assert!(archive
                .events
                .iter()
                .all(|e| e.end == e.exact_end.ceil() as i64));
            let bounds: Vec<_> = archive
                .events
                .iter()
                .map(|e| (e.camera, e.exact_start, e.exact_end))
                .collect();
            Ok((archive.overview, bounds))
        };
        let hour = DesktopFilter {
            day: Some("2025-02-12".into()),
            hour: Some(0),
            label: None,
        };
        let mut scoped = Archive::stream_reader(&cfg, 0)?;
        assert!(scoped.read_motion(&cfg.camera, None, &hour).is_err());
        let all = list(&DesktopFilter::default())?;
        assert!(all.0.capped);
        assert_eq!(all.1.len(), RESULTS);
        assert_eq!(all.1[0].0, 2);
        let filtered = list(&hour)?;
        assert!(!filtered.0.capped);
        assert_eq!(filtered.0.seek.last(), Some(&Some(zero)));
        db.execute_batch("ALTER TABLE motion_clips RENAME TO original")?;
        assert_eq!(all, list(&DesktopFilter::default())?);
        assert_eq!(filtered, list(&hour)?);
        Ok(())
    }

    #[test]
    fn invalid_camera_values_do_not_hide_published_motion() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(dir.path().to_owned());
        let db = rusqlite::Connection::open(dir.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE motion_clips(camera,start_time,end_time,state);
             INSERT INTO motion_clips VALUES ('gate',100,110,1),(NULL,101,120,1),
              (X'FF',103,125,1),(CAST(X'80' AS TEXT),0,80,1),(42,90,100,1);",
        )?;
        for camera in [None, Some(0)] {
            let reader = Archive::desktop(&cfg, true, false, camera)?;
            assert_eq!(reader.events.len(), 1);
            let row = &reader.events[0];
            assert_eq!((row.camera, row.start, row.end), (0, 100, 110));
        }
        Ok(())
    }

    #[test]
    fn pre_epoch_rows_have_a_date_and_remain_selectable() -> Result<()> {
        let filter = DesktopFilter::default();
        let mut scan = Scan::new(&filter, TimeZone::utc())?;
        assert!(scan.accepts("person", -3600.5, -3599.));
        for invalid in [
            -62_135_596_801.,
            f64::NEG_INFINITY,
            f64::NAN,
            253_402_300_800.,
        ] {
            assert!(!scan.accepts("invalid", invalid, invalid));
        }
        let overview = scan.finish();
        assert_eq!(overview.days, ["1969-12-31"]);
        assert_eq!(overview.labels, ["person"]);
        let filter = DesktopFilter {
            day: Some(overview.days[0].clone()),
            hour: Some(23),
            label: None,
        };
        let mut scan = Scan::new(&filter, TimeZone::utc())?;
        assert!(scan.accepts("person", -3600.5, -3599.));
        assert_eq!(scan.finish().seek, [Some(-3600)]);
        assert_eq!(filter.playback_range(-3600, TimeZone::utc())?, -3600..0);
        for invalid in [-62_135_596_801, 253_402_300_800] {
            assert!(DesktopFilter::default()
                .playback_range(invalid, TimeZone::utc())
                .is_err());
        }
        Ok(())
    }

    #[test]
    fn irregular_journal_falls_back_without_partial_desktop_results() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(dir.path().to_owned());
        let db = rusqlite::Connection::open(dir.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE motion_clips(camera,start_time REAL,end_time REAL,state);
             INSERT INTO motion_clips VALUES ('gate',200,210,1),('gate',100,110,1),('gate',40,39,1);",
        )?;
        let mut reader = Archive::motion_reader(&cfg)?;
        assert!(!reader.read_motion(&cfg.camera, None, &DesktopFilter::default())?);
        assert!(reader.events.is_empty());
        let archive = Archive::motion(&cfg)?;
        assert_eq!(
            archive.events.iter().map(|e| e.start).collect::<Vec<_>>(),
            [200, 100]
        );
        assert_eq!(archive.overview.seek, [None, None]);
        Ok(())
    }

    #[test]
    fn canceled_desktop_sorts_stop_before_the_first_row_and_release_the_handler() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(dir.path().to_owned());
        rusqlite::Connection::open(dir.path().join("index.db"))?.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time REAL,end_time REAL);
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<10000)
             INSERT INTO recordings SELECT 'gate','ok.mp4',i,i+1 FROM n;",
        )?;
        std::fs::write(dir.path().join("ok.mp4"), b"fixture")?;
        let mut archive = Archive::motion_reader(&cfg)?;
        let cam = &cfg.camera[0];
        let ids = [cam.id.clone()];
        let day = DateTime::from_unix_local(1)?.format("%Y-%m-%d")?;
        for gap in [true, false] {
            let query = |db: &Archive| -> Result<()> {
                if gap {
                    assert!(db.adjacent_clip(cam, 10002., true, || true)?.is_some());
                } else {
                    db.recording_day(&ids, &day, || true)?;
                }
                Ok(())
            };
            let failure = archive.desktop_read(|| true, query).unwrap_err();
            assert_eq!(
                failure
                    .downcast_ref::<rusqlite::Error>()
                    .and_then(|e| e.sqlite_error_code()),
                Some(rusqlite::ErrorCode::OperationInterrupted)
            );
            query(&archive)?;
        }
        assert!(Archive::stream_reader(&cfg, 0)?
            .desktop_read(|| false, |_| Ok(()))
            .is_err());
        Ok(())
    }

    #[test]
    fn import_camera_scope_applies_before_day_and_gap_file_probes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.recordings = Some(dir.path().to_owned());
        cfg.archive_db = Some(dir.path().join("index.db"));
        cfg.camera[1].id = "GATE".into();
        let db = rusqlite::Connection::open(dir.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE recordings(camera TEXT COLLATE NOCASE,path TEXT COLLATE NOCASE,start_time,end_time);
             INSERT INTO recordings VALUES ('GATE','A.mp4',100,200);",
        )?;
        std::fs::write(dir.path().join("A.mp4"), b"other camera")?;
        let archive = Archive::imported_reader(&cfg)?;
        let cam = &cfg.camera[0];
        // A denied row must not reach the per-candidate callback, even
        // when its file would fail a later membership check.
        let calls = Cell::new(0);
        let active = || {
            calls.set(calls.get() + 1);
            true
        };
        assert!(archive.first_in_hour(cam, 100., 200., active)?.is_none());
        assert!(archive.adjacent_clip(cam, 90., false, active)?.is_none());
        assert!(archive.adjacent_clip(cam, 210., true, active)?.is_none());
        assert_eq!(calls.get(), 3);

        // The actual gate file is missing. Its catalog row must never
        // validate the other camera's file with a case-equivalent path.
        db.execute("INSERT INTO recordings VALUES ('gate','a.mp4',100,200)", [])?;
        assert!(archive.first_in_hour(cam, 100., 200., active)?.is_none());
        assert!(archive.adjacent_clip(cam, 90., false, active)?.is_none());
        assert!(archive.adjacent_clip(cam, 210., true, active)?.is_none());
        Ok(())
    }

    #[test]
    fn comparison_rechecks_the_exact_selected_interval_on_short_scans() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(dir.path().to_owned());
        let cam = &cfg.camera[0];
        let db = rusqlite::Connection::open(dir.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time REAL,end_time REAL);
             INSERT INTO recordings VALUES ('gate','ok.mp4',99,105),('gate','ok.mp4',105,110);",
        )?;
        std::fs::write(dir.path().join("ok.mp4"), b"fixture")?;
        let archive = Archive::motion_reader(&cfg)?;
        let target = &archive.comparison_clips(cam, 100., || true)?[0];
        let read = || archive.comparison_clips_for(cam, 100., target, || true);
        assert_eq!(read()?.len(), 2);
        db.execute("UPDATE recordings SET end_time=104 WHERE start_time=99", [])?;
        assert!(read().is_err());
        db.execute("DELETE FROM recordings WHERE start_time=99", [])?;
        assert!(read().is_err());
        Ok(())
    }

    #[test]
    fn comparison_bounds_reads_and_never_widens_a_stream_scope() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(dir.path().to_owned());
        let cam = &cfg.camera[0];
        let db = rusqlite::Connection::open(dir.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time REAL,end_time REAL);
             INSERT INTO recordings VALUES
                ('gate','ok.mp4',60,70),
                ('gate','ok.mp4',69,75),
                ('gate','ok.mp4',99,105),
                ('gate','ok.mp4',125,135),
                ('gate','ok.mp4',130,140);",
        )?;
        std::fs::write(dir.path().join("ok.mp4"), b"fixture")?;
        let archive = Archive::motion_reader(&cfg)?;
        let clips = archive.comparison_clips(cam, 100., || true)?;
        let spans: Vec<_> = clips.iter().map(|c| (c.start, c.end)).collect();
        assert_eq!(spans, [(69., 75.), (99., 105.), (125., 135.)]);
        let scoped = Archive::stream_reader(&cfg, 0)?;
        assert!(scoped.comparison_clips(cam, 100., || true).is_err());
        assert!(scoped.adjacent_clip(cam, 100., true, || true).is_err());
        assert!(archive
            .comparison_clips(cam, f64::INFINITY, || true)
            .is_err());
        let calls = Cell::new(0);
        assert!(archive
            .comparison_clips(cam, 100., || {
                calls.set(calls.get() + 1);
                calls.get() < 3
            })
            .is_err());
        assert_eq!(calls.get(), 3);

        db.execute_batch(
            "WITH RECURSIVE many(i) AS (
                SELECT 1 UNION ALL SELECT i+1 FROM many WHERE i<513
             ) INSERT INTO recordings SELECT 'gate','missing.mp4',98,102 FROM many;",
        )?;
        assert!(archive.comparison_clips(cam, 100., || true).is_err());
        let target = &clips[1];
        let kept = archive.comparison_clips_for(cam, 100., target, || true)?;
        assert_eq!(kept.len(), 1);
        assert!(kept[0].same_recording(target));
        assert!(scoped
            .comparison_clips_for(cam, 100., target, || true)
            .is_err());
        assert!(archive
            .comparison_clips_for(cam, target.end, target, || true)
            .is_err());
        assert!(archive
            .comparison_clips_for(&cfg.camera[1], 100., target, || true)
            .is_err());
        Ok(())
    }

    #[test]
    fn spring_gap_and_both_instances_of_the_fall_hour_are_local() -> Result<()> {
        let zone = TimeZone::new(Some("America/New_York"));
        let mut filter = DesktopFilter {
            day: Some("2025-03-09".into()),
            hour: Some(2),
            label: None,
        };
        let spring = unix("2025-03-09T07:00:00Z");
        let before = (spring - 60) as f64;
        let after = (spring + 60) as f64;
        let mut gap = Scan::new(&filter, zone.clone())?;
        assert!(!gap.accepts("motion", before, after));
        filter.hour = Some(3);
        let mut next = Scan::new(&filter, zone.clone())?;
        assert!(!next.accepts("motion", before, spring as f64));
        assert!(next.accepts("motion", before, spring as f64 + 0.0001));
        assert_eq!(next.finish().seek, [Some(spring)]);
        filter.day = Some("2025-11-02".into());
        filter.hour = Some(1);
        let mut repeated = Scan::new(&filter, zone.clone())?;
        let fall = unix("2025-11-02T06:00:00Z");
        for instant in [fall + 60, fall - 60] {
            assert_eq!(
                filter.playback_range(instant, zone.clone())?,
                fall - HOUR..fall + HOUR
            );
            assert!(repeated.accepts("motion", instant as f64, (instant + 1) as f64));
        }
        assert!(repeated.accepts("motion", (fall - HOUR - 60) as f64, (fall + 60) as f64));
        assert_eq!(repeated.finish().seek, [None, None, Some(fall - HOUR)]);
        Ok(())
    }

    #[test]
    fn any_date_matches_the_next_hour_inside_an_overnight_event() -> Result<()> {
        let filter = DesktopFilter {
            hour: Some(0),
            ..Default::default()
        };
        assert_eq!(filter.playback_range(86400, TimeZone::utc())?, 86400..90000);
        let mut scan = Scan::new(&filter, TimeZone::utc())?;
        assert!(!scan.accepts("motion", 86300., 86400.));
        assert!(scan.accepts("motion", 86300., 86400.125));
        assert!(scan.accepts("motion", 86400.5, 86400.5));
        let overview = scan.finish();
        assert_eq!(overview.days, ["1970-01-02", "1970-01-01"]);
        assert_eq!(overview.seek, [Some(86400), None]);
        Ok(())
    }

    #[test]
    fn malformed_times_and_long_spans_cannot_expand_the_overview_without_bound() -> Result<()> {
        let filter = DesktopFilter {
            day: Some("2024-02-29".into()),
            hour: Some(20),
            label: None,
        };
        let mut scan = Scan::new(&filter, TimeZone::utc())?;
        for (from, to) in [(0., f64::INFINITY), (0., 1e99), (2., 1.), (f64::NAN, 0.)] {
            assert!(!scan.accepts("invalid", from, to));
        }
        assert!(scan.accepts("motion", 0., 253_402_300_799.));
        for n in 0..LABELS {
            assert!(!scan.accepts(&format!("label{n}"), 0., 1.));
        }
        let overview = scan.finish();
        assert!(overview.overview_capped);
        assert_eq!(overview.days.len(), DAYS);
        assert_eq!(overview.labels.len(), LABELS);
        assert_eq!(overview.seek, [Some(unix("2024-02-29T20:00:00Z"))]);
        for day in ["2023-02-29", "2024-11-04T00:00", "not a date"] {
            assert!(Scan::new(
                &DesktopFilter {
                    day: Some(day.into()),
                    ..Default::default()
                },
                TimeZone::utc()
            )
            .is_err());
        }
        assert!(Scan::new(
            &DesktopFilter {
                hour: Some(24),
                ..Default::default()
            },
            TimeZone::utc()
        )
        .is_err());
        Ok(())
    }
}
