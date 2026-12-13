//! A poster lookup is separate from the event list. Only a visible row
//! needs to check recordings or consult the optional motion annotations.
use super::{Archive, Camera, Clip, Event};
use anyhow::{ensure, Context, Result};
use std::fs::File;

impl Archive {
    pub fn preview(&self, cam: &Camera, event: &Event) -> Result<File> {
        Ok(self.preview_frame(cam, event, || true)?.0)
    }

    /// A verified file and its first detector burst in clip-local milliseconds.
    pub fn preview_frame(
        &self,
        cam: &Camera,
        event: &Event,
        active: impl Fn() -> bool,
    ) -> Result<(File, Option<[u32; 2]>)> {
        ensure!(self.identity.native, "Native archive required");
        let motion = event.label == "motion";
        let mut until = (event.exact_start + 20.).min(event.exact_end);
        if !motion {
            // A segment can extend into the next five-minute group.
            until = until.min((event.start.div_euclid(300) + 1) as f64 * 300.);
        }
        let mut choice = None;
        let mut first_hit = until;
        let mut seen = 0_usize;
        let select = |clip: Clip| {
            seen += 1;
            if motion && self.stream.is_none() {
                if let Some(&ms) = clip.trigger_ms.first() {
                    // Overlapping clips may contain hits in a different
                    // order from their start times.
                    let at = clip.start + f64::from(ms) / 1000.;
                    if at < first_hit {
                        first_hit = at;
                        choice = Some(clip);
                        return;
                    }
                }
            }
            // For legacy or unmarked motion the second segment usually
            // clears pre-roll. Continuous groups keep the first keyframe.
            if seen == 1 || (seen == 2 && motion && first_hit == until) {
                choice = Some(clip);
            }
        };
        self.visit_clips(cam, event.exact_start..until, true, motion, &active, select)?;
        ensure!(active(), "Preview canceled");
        let clip = choice.context("Preview unavailable")?;
        let burst = if first_hit < until {
            let (&first, rest) = clip.trigger_ms.split_first().context("Missing mark")?;
            let mut end = first;
            for &ms in rest {
                if ms - end > 1000 || clip.start + f64::from(ms) / 1000. >= until {
                    break;
                }
                end = ms;
            }
            Some([first, end])
        } else {
            None
        };
        Ok((self.open_clip(&clip)?, burst))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{stream_identity, Config, MARKED_ORIGINS};
    use rusqlite::Connection;
    use std::{fs, io, os::unix::fs::MetadataExt};

    #[test]
    fn posters_follow_the_first_verified_burst_and_keep_unmarked_fallbacks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../../cameras.example.toml"))?;
        cfg.store = Some(dir.path().to_owned());
        let cam = &cfg.camera[0];
        let db = Connection::open(dir.path().join("index.db"))?;
        db.execute_batch(MARKED_ORIGINS)?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path PRIMARY KEY,start_time,end_time,bytes);
             CREATE TABLE motion_clips(path PRIMARY KEY,camera,start_time,end_time,bytes,inode,modified,state);
             CREATE VIEW motion_events AS SELECT camera,min(start_time) AS start_time,
               max(end_time) AS end_time FROM motion_clips GROUP BY camera",
        )?;
        let marks = |name: &str, hits: &[u32]| {
            let bytes = hits
                .iter()
                .flat_map(|ms| ms.to_le_bytes())
                .collect::<Vec<_>>();
            db.execute(
                "INSERT OR REPLACE INTO motion_origins VALUES(?1,?2,?3)",
                (name, stream_identity(cam), bytes),
            )
        };
        for (name, start, end, hits) in [
            ("lead.mp4", 100., 110., &[][..]),
            ("second.mp4", 110., 124., &[8800, 9000]),
            ("overlap.mp4", 114., 123., &[2200, 2500, 3700]),
            ("edge.mp4", 119., 129., &[1000]),
        ] {
            let path = dir.path().join(name);
            fs::write(&path, name)?;
            let info = path.metadata()?;
            let stamp = format!("{}-{}", info.mtime(), info.mtime_nsec());
            db.execute(
                "INSERT INTO motion_clips VALUES(?1,?2,?3,?4,?5,?6,?7,1)",
                (
                    name,
                    &cam.id,
                    start + 0.25,
                    end + 0.25,
                    info.len(),
                    info.ino(),
                    stamp,
                ),
            )?;
            marks(name, hits)?;
        }
        db.execute_batch(
            "INSERT INTO recordings SELECT camera,path,start_time,end_time,bytes FROM motion_clips",
        )?;
        let desktop = Archive::motion(&cfg)?;
        let event = &desktop.events[0];
        let read = |archive: &Archive, row: &Event| -> Result<_> {
            let (file, burst) = archive.preview_frame(cam, row, || true)?;
            Ok((io::read_to_string(file)?, burst))
        };
        assert_eq!(
            read(&desktop, event)?,
            ("overlap.mp4".into(), Some([2200, 2500]))
        );
        assert!(desktop.preview_frame(cam, event, || false).is_err());
        let scoped = Archive::stream_reader(&cfg, 0)?;
        assert_eq!(read(&scoped, event)?, ("second.mp4".into(), None));
        let mut footage = event.clone();
        footage.label = "footage".into();
        assert_eq!(read(&desktop, &footage)?, ("lead.mp4".into(), None));
        marks("second.mp4", &[8000, 7000])?;
        marks("overlap.mp4", &[5500, 5600, 6000])?;
        assert_eq!(
            read(&desktop, event)?,
            ("overlap.mp4".into(), Some([5500, 5600]))
        );
        marks("overlap.mp4", &[])?;
        assert_eq!(read(&desktop, event)?, ("second.mp4".into(), None));
        Ok(())
    }
}
