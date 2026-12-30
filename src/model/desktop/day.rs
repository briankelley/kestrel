//! Hourly coverage describes the index. Reading a whole day's worth of media
//! metadata just to draw a chart could wake a sleeping recording disk.
use super::{Archive, Camera, Clip, DesktopFilter, Scan, TimeZone, DAY, HOUR, VALID_BOUNDS};
use anyhow::{ensure, Context, Result};
use rusqlite::ToSql;
use std::{collections::BTreeMap, ops::Range};

#[derive(Clone, Copy, Default, Debug)]
pub struct Coverage {
    pub seconds: f64,
    pub first: Option<f64>,
}

pub struct RecordingDay {
    /// Chronological UTC spans, one column per local hour. An offset
    /// change can make a column shorter or repeat the same wall-clock hour.
    pub hours: Vec<Range<i64>>,
    /// Rows in the order requested by the desktop, including empty rows.
    pub cameras: Vec<Vec<Coverage>>,
}

fn hours(day: &str, zone: TimeZone) -> Result<Vec<Range<i64>>> {
    let filter = DesktopFilter {
        day: Some(day.to_owned()),
        ..Default::default()
    };
    let mut scan = Scan::new(&filter, zone)?;
    let midnight = scan.day.context("Missing local day")?;
    let mut times = Vec::new();
    // Include every possible UTC offset on both sides of this date.
    for (local, offset) in scan.clock.local(midnight - DAY..midnight + 2 * DAY) {
        let mut from = local.start.max(midnight);
        let to = local.end.min(midnight + DAY);
        while from < to {
            let end = ((from.div_euclid(HOUR) + 1) * HOUR).min(to);
            times.push(from - offset..end - offset);
            from = end;
        }
    }
    Ok(times)
}

impl Archive {
    /// Resolve a chart cell lazily. Keep the requested instant when
    /// covered, or use the first surviving clip in this particular hour.
    pub fn first_in_hour(
        &self,
        camera: &Camera,
        at: f64,
        until: f64,
        active: impl Fn() -> bool,
    ) -> Result<Option<Clip>> {
        ensure!(self.stream.is_none(), "Desktop archive required");
        ensure!(
            at.is_finite() && until.is_finite() && at < until && active(),
            "Invalid hour"
        );
        let Some(journal) = self.clip_journal(camera)? else {
            return Ok(None);
        };
        let scope = self.camera_match(camera);
        let mut query = self.search.prepare_cached(&format!(
            "SELECT path,start_time,end_time FROM recordings r
             WHERE {scope} AND end_time>?2 AND start_time<?3 AND {VALID_BOUNDS}
             ORDER BY start_time,end_time DESC,path",
        ))?;
        let mut rows = query.query((&camera.id, at, until))?;
        while let Some(row) = rows.next()? {
            ensure!(active(), "Day search canceled");
            if let Some(clip) = self.checked_clip(camera, journal, false, row)? {
                if self.open_clip_active(&clip, &active).is_ok() {
                    return Ok(Some(clip));
                }
                ensure!(active(), "Archive scan canceled");
            }
        }
        Ok(None)
    }

    pub fn recording_day(
        &self,
        cameras: &[String],
        day: &str,
        active: impl Fn() -> bool,
    ) -> Result<RecordingDay> {
        self.recording_day_in(cameras, day, TimeZone::local(), active)
    }

    fn recording_day_in(
        &self,
        cameras: &[String],
        day: &str,
        zone: TimeZone,
        active: impl Fn() -> bool,
    ) -> Result<RecordingDay> {
        ensure!(self.stream.is_none(), "Desktop archive required");
        if let Some(selected) = &self.imported_camera {
            ensure!(
                cameras == std::slice::from_ref(selected),
                "Unexpected archive camera"
            );
        }
        ensure!(active(), "Day search canceled");
        ensure!((1..=36).contains(&cameras.len()), "Invalid camera list");
        let hours = hours(day, zone)?;
        let mut data = vec![vec![Coverage::default(); hours.len()]; cameras.len()];
        if let (Some(first), Some(last)) = (hours.first(), hours.last()) {
            let slots: BTreeMap<_, _> = cameras
                .iter()
                .enumerate()
                .map(|(i, id)| (id.as_str(), i))
                .collect();
            ensure!(slots.len() == cameras.len(), "Duplicate camera");
            let mut until = vec![first.start as f64; cameras.len()];
            // One snapshot and one scan even if an older imported catalog
            // has no camera_time index. Only the placeholder count varies.
            let list = vec!["?"; cameras.len()].join(",");
            let mut query = self.db.prepare_cached(&format!(
                "SELECT camera,start_time,end_time FROM recordings r
                 WHERE end_time>? AND start_time<? AND camera COLLATE BINARY IN ({list})
                   AND typeof(camera)='text' AND {VALID_BOUNDS}
                 ORDER BY camera COLLATE BINARY,start_time",
            ))?;
            let mut args: Vec<&dyn ToSql> = vec![&first.start, &last.end];
            args.extend(cameras.iter().map(|id| id as &dyn ToSql));
            let mut rows = query.query(args.as_slice())?;
            while let Some(row) = rows.next()? {
                ensure!(active(), "Day search canceled");
                let Some(&i) = slots.get(row.get_ref(0)?.as_str()?) else {
                    continue;
                };
                let (start, end): (f64, f64) = (row.get(1)?, row.get(2)?);
                if !start.is_finite() || !end.is_finite() || end <= start || end <= until[i] {
                    continue;
                }
                // Only add the parts of a clip that haven't been counted.
                let start = start.max(until[i]);
                until[i] = end;
                let first = hours.partition_point(|h| h.end as f64 <= start);
                for (cell, hour) in data[i][first..].iter_mut().zip(&hours[first..]) {
                    let from = start.max(hour.start as f64);
                    if from >= end {
                        break;
                    }
                    cell.first.get_or_insert(from);
                    cell.seconds += end.min(hour.end as f64) - from;
                }
            }
        }
        Ok(RecordingDay {
            hours,
            cameras: data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Config;
    use rusqlite::Connection;

    #[test]
    fn clock_changes_preserve_repeated_and_partial_hours() -> Result<()> {
        let ny = || TimeZone::new(Some("America/New_York"));
        let fall = hours("2025-11-02", ny())?;
        assert_eq!(fall.len(), 25);
        assert_eq!(fall[1].end, fall[2].start);
        assert_eq!(hours("2025-03-09", ny())?.len(), 23);
        let island = || TimeZone::new(Some("Australia/Lord_Howe"));
        let half = hours("2025-10-05", island())?;
        assert_eq!(half[2].end - half[2].start, 1800);
        assert_eq!(
            half.iter().map(|h| h.end - h.start).sum::<i64>(),
            23 * HOUR + 1800
        );
        assert!(hours("2011-12-30", TimeZone::new(Some("Pacific/Apia")))?.is_empty());
        assert!(hours("2026-02-29", ny()).is_err());
        Ok(())
    }

    #[test]
    fn imported_day_coverage_stays_with_the_selected_camera() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../../../cameras.example.toml"))?;
        cfg.recordings = Some(temp.path().to_owned());
        cfg.archive_db = Some(temp.path().join("import.db"));
        Connection::open(cfg.archive_db.as_ref().unwrap())?.execute_batch(
            "CREATE TABLE event(id,camera,label,start_time,end_time);
             INSERT INTO event VALUES ('a','gate','person',10,30);
             CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES ('garage','garage.mp4',10,30);",
        )?;
        let mut page = Archive::camera_events(&cfg, false, 0, 1)?;
        let day = |db: &Archive, ids: &[String]| {
            db.recording_day_in(ids, "1970-01-01", TimeZone::utc(), || true)
        };
        let ids = [cfg.camera[0].id.clone(), cfg.camera[1].id.clone()];
        let desktop = Archive::imported_reader(&cfg)?;
        assert_eq!(day(&desktop, &ids)?.cameras[1][0].seconds, 20.);
        assert_eq!(day(&page, &ids[..1])?.cameras[0][0].seconds, 0.);
        assert!(page.desktop_read(|| false, |_| Ok(())).is_err());
        assert!(day(&page, &ids[1..]).is_err());
        assert!(day(&page, &ids).is_err());
        assert!(day(&page, &["GATE".into()]).is_err());
        Ok(())
    }

    #[test]
    fn first_playable_picture_stays_in_the_selected_camera_hour() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../../../cameras.example.toml"))?;
        cfg.recordings = Some(temp.path().to_owned());
        cfg.archive_db = Some(temp.path().join("import.db"));
        Connection::open(cfg.archive_db.as_ref().unwrap())?.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES
               ('gate','first.mp4',-1,12.75),('other','second.mp4',13,20),
               ('gate','second.mp4',25.5,26),('gate','later.mp4',3600,3610);",
        )?;
        for name in ["first.mp4", "second.mp4", "later.mp4"] {
            std::fs::write(temp.path().join(name), b"fixture")?;
        }
        let db = Archive::imported_reader(&cfg)?;
        let first = || db.first_in_hour(&cfg.camera[0], 0., 3600., || true);
        assert_eq!(first()?.unwrap().start, -1.);
        std::fs::remove_file(temp.path().join("first.mp4"))?;
        assert_eq!(first()?.unwrap().start, 25.5);
        std::fs::remove_file(temp.path().join("second.mp4"))?;
        assert!(first()?.is_none());
        Ok(())
    }

    #[test]
    fn union_of_indexed_intervals_ignores_filters_duplicates_and_missing_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../../../cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        Connection::open(temp.path().join("index.db"))?.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES
               ('gate','a',-10,12.75),('gate','b',10,20),('gate','c',10,14),
               ('gate','d',3590.5,3603.25),('gate','e',3590.5,3603.25),
               ('gate','f',86370,86460),('gate','bad',3,1),('gate','nil',NULL,6000),
               ('gate','late',105,253402300801),('gate','early',-62135596801,150),
               ('other','long',-1,90000),('drive','whole',-1,90000),('gate','later',86400,86500);",
        )?;
        let ids = ["gate".to_owned(), "quiet".to_owned(), "drive".to_owned()];
        let db = Archive::motion_reader(&cfg)?;
        let read =
            |active: fn() -> bool| db.recording_day_in(&ids, "1970-01-01", TimeZone::utc(), active);
        assert!(read(|| false).is_err());
        let result = read(|| true)?;
        assert!(result.cameras[2].iter().all(|h| h.seconds == 3600.));
        let gate = &result.cameras[0];
        assert_eq!(gate[0].seconds, 29.5);
        assert_eq!(gate[0].first, Some(0.));
        assert_eq!(gate[1].seconds, 3.25);
        assert_eq!(gate[1].first, Some(3600.));
        assert!(gate[2..23].iter().all(|h| h.first.is_none()));
        assert_eq!(gate[23].seconds, 30.);
        assert!(result.cameras[1].iter().all(|h| h.first.is_none()));
        assert!(Archive::stream_reader(&cfg, 0)?
            .recording_day(&ids, "1970-01-01", || true)
            .is_err());
        Ok(())
    }
}
