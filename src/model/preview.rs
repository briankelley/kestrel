//! A poster lookup is separate from the event list. Only a visible row
//! needs to check recordings or consult the optional motion annotations.
use super::{Archive, Camera, Clip, ClipScan, Event};
use anyhow::{ensure, Context, Result};
use std::fs::File;

pub type PreviewFrame = (File, Option<[u32; 2]>);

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
    ) -> Result<PreviewFrame> {
        self.poster_candidates(cam, event, active, 1, Some)?
            .context("Preview unavailable")
    }

    /// Keep one alternative if a decoder cannot display the preferred segment.
    pub fn preview_frames(
        &self,
        cam: &Camera,
        event: &Event,
        active: impl Fn() -> bool,
    ) -> Result<Vec<PreviewFrame>> {
        let mut frames = Vec::new();
        self.poster_candidates(cam, event, active, 2, |candidate| {
            frames.push(candidate);
            None::<()>
        })?;
        ensure!(!frames.is_empty(), "Preview unavailable");
        Ok(frames)
    }

    /// Try a preferred verified frame before spending time hashing another
    /// candidate. The caller owns the shared deadline for both attempts.
    pub fn try_preview<T>(
        &self,
        cam: &Camera,
        event: &Event,
        active: impl Fn() -> bool,
        decode: impl FnMut(PreviewFrame) -> Option<T>,
    ) -> Result<Option<T>> {
        self.poster_candidates(cam, event, active, 2, decode)
    }

    fn poster_candidates<T>(
        &self,
        cam: &Camera,
        event: &Event,
        active: impl Fn() -> bool,
        limit: usize,
        mut decode: impl FnMut(PreviewFrame) -> Option<T>,
    ) -> Result<Option<T>> {
        ensure!(self.identity.native, "Native archive required");
        let motion = event.label == "motion";
        let mut until = (event.exact_start + 20.).min(event.exact_end);
        if !motion {
            // A segment can extend into the next five-minute group.
            until = until.min((event.start.div_euclid(300) + 1) as f64 * 300.);
        }
        // Retention may retire the winner between lookup and opening it.
        // Retry selection once, always checking identity and journal again.
        let mut attempted = Vec::new();
        let mut remaining = limit;
        for _ in 0..2 {
            ensure!(active(), "Preview canceled");
            let mut ranked = Vec::<(f64, Clip)>::new();
            let mut seen = 0;
            let select = |clip: Clip| {
                seen += 1;
                if attempted.contains(&clip.path) || ranked.iter().any(|(_, c)| c.path == clip.path)
                {
                    return;
                }
                // Prefer the first burst in absolute time. When annotations
                // are absent, prefer the second motion segment after pre-roll.
                let hit = clip
                    .trigger_ms
                    .first()
                    .filter(|_| motion && self.stream.is_none())
                    .map(|ms| clip.start + f64::from(*ms) / 1000.)
                    .filter(|at| *at < until);
                let rank = hit.unwrap_or(if motion && seen == 2 {
                    until
                } else {
                    f64::INFINITY
                });
                let i = ranked.partition_point(|(other, _)| *other <= rank);
                if i < remaining {
                    ranked.insert(i, (rank, clip));
                    ranked.truncate(remaining);
                }
            };
            let scan = ClipScan {
                range: event.exact_start..until,
                grouped: true,
                motion,
                max_rows: None,
            };
            self.visit_clips(cam, scan, &active, select)?;
            ensure!(active(), "Preview canceled");
            let mut expired = false;
            for (rank, clip) in ranked {
                ensure!(active(), "Preview canceled");
                attempted.push(clip.path.clone());
                let Ok(file) = self.open_clip_active(&clip, &active) else {
                    expired = true;
                    continue;
                };
                let burst = if rank < until {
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
                remaining -= 1;
                let decoded = decode((file, burst));
                ensure!(active(), "Preview canceled");
                if let Some(value) = decoded {
                    return Ok(Some(value));
                }
            }
            if !expired || remaining == 0 {
                break;
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{stream_identity, Config, MARKED_ORIGINS};
    use rusqlite::Connection;
    use std::{fs, io, os::unix::fs::MetadataExt};

    #[test]
    fn preview_deadline_during_decode_cancels_success_and_miss() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../../cameras.example.toml"))?;
        cfg.store = Some(dir.path().to_owned());
        let cam = &cfg.camera[0];
        let db = Connection::open(dir.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path PRIMARY KEY,start_time,end_time);
            INSERT INTO recordings VALUES('gate','one.mp4',1,2)",
        )?;
        fs::write(dir.path().join("one.mp4"), b"clip")?;
        let archive = Archive::footage(&cfg, true)?;
        for decoded in [Some(()), None] {
            let active = std::cell::Cell::new(true);
            let result = archive.try_preview(
                cam,
                &archive.events[0],
                || active.get(),
                |_| {
                    assert!(active.replace(false));
                    decoded
                },
            );
            assert!(!active.get());
            assert_eq!(result.unwrap_err().to_string(), "Preview canceled");
        }
        Ok(())
    }

    #[test]
    fn missing_alternative_refills_without_reopening_the_first_clip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../../cameras.example.toml"))?;
        cfg.store = Some(dir.path().to_owned());
        let cam = &cfg.camera[0];
        let db = Connection::open(dir.path().join("index.db"))?;
        db.execute_batch("CREATE TABLE recordings(camera,path PRIMARY KEY,start_time,end_time)")?;
        for (start, name) in [(1, "first.mp4"), (2, "second.mp4"), (3, "third.mp4")] {
            fs::write(dir.path().join(name), name)?;
            db.execute(
                "INSERT INTO recordings VALUES (?1,?2,?3,?3+1)",
                (&cam.id, name, start),
            )?;
        }
        let archive = Archive::footage(&cfg, true)?;
        let mut frames = Vec::new();
        archive.try_preview(
            cam,
            &archive.events[0],
            || true,
            |frame| {
                // Retire both ranked paths as soon as the first descriptor
                // reaches the decoder, independent of cancellation polls.
                if frames.is_empty() {
                    fs::remove_file(dir.path().join("first.mp4")).unwrap();
                    fs::remove_file(dir.path().join("second.mp4")).unwrap();
                }
                frames.push(frame);
                None::<()>
            },
        )?;
        let names = frames
            .into_iter()
            .map(|(file, _)| io::read_to_string(file))
            .collect::<io::Result<Vec<_>>>()?;
        assert_eq!(names, ["first.mp4", "third.mp4"]);
        Ok(())
    }

    #[test]
    fn preferred_decode_stops_before_the_spare_and_bad_seals_do_not_repeat() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../../cameras.example.toml"))?;
        cfg.store = Some(dir.path().to_owned());
        let cam = &cfg.camera[0];
        let db = Connection::open(dir.path().join("index.db"))?;
        db.execute_batch("CREATE TABLE recordings(camera,path PRIMARY KEY,start_time,end_time);
            CREATE TABLE motion_clips(path PRIMARY KEY,camera,start_time,end_time,bytes,inode,modified,state);")?;
        for (i, name) in ["first.mp4", "spare.mp4", "third.mp4"].iter().enumerate() {
            let path = dir.path().join(name);
            fs::write(&path, name)?;
            let info = path.metadata()?;
            let stamp = crate::seal::create(&File::open(&path)?, &info)?;
            db.execute(
                "INSERT INTO motion_clips VALUES(?1,?2,?3,?3+1,?4,?5,?6,1)",
                (name, &cam.id, i, info.len(), info.ino(), stamp),
            )?;
            if i == 1 {
                fs::write(&path, b"wrong.mp4")?;
                File::open(&path)?.set_modified(info.modified()?)?;
            }
        }
        db.execute_batch(
            "INSERT INTO recordings SELECT camera,path,start_time,end_time FROM motion_clips;",
        )?;
        let archive = Archive::footage(&cfg, true)?;
        let event = &archive.events[0];
        let selected = archive.try_preview(
            cam,
            event,
            || true,
            |(file, _)| io::read_to_string(file).ok(),
        )?;
        assert_eq!(selected.as_deref(), Some("first.mp4"));
        let mut tried = vec![];
        let chosen = archive.try_preview(
            cam,
            event,
            || true,
            |(file, _)| {
                let text = io::read_to_string(file).ok()?;
                tried.push(text.clone());
                (text == "third.mp4").then_some(text)
            },
        )?;
        assert_eq!(tried, ["first.mp4", "third.mp4"]);
        assert_eq!(chosen.as_deref(), Some("third.mp4"));
        Ok(())
    }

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
        let mut choices = desktop.preview_frames(cam, event, || true)?.into_iter();
        assert_eq!(
            io::read_to_string(choices.next().unwrap().0)?,
            "overlap.mp4"
        );
        assert_eq!(io::read_to_string(choices.next().unwrap().0)?, "second.mp4");
        assert!(choices.next().is_none());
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
        db.execute_batch("ALTER TABLE motion_origins DROP COLUMN kestrel_trigger_ms")?;
        assert_eq!(desktop.clips(cam, 100, 130)?.len(), 4);
        assert_eq!(read(&desktop, event)?, ("second.mp4".into(), None));
        Ok(())
    }
}
