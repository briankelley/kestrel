//! Pause on a neighboring picture or the one covering a detector hit.
//! Both operations share one worker and one cached timestamp table.
use super::{reader::Reader, Clip, ClipList, Review};
use anyhow::{ensure, Context, Result};
use gst::prelude::*;
use gtk::prelude::*;
use std::cell::{Cell, RefCell};

mod times;
mod worker;
#[cfg(test)]
pub(super) use times::fixture;
pub(crate) use worker::run as frame_index_worker;

/// A comparison target is a wall-clock instant, not necessarily a frame
/// boundary on the other camera. Trim preroll only for a matching PTS.
/// Allow one representable step near a modern Unix timestamp (238 ns).
pub(super) fn near_frame(
    file: &std::fs::File,
    target: f64,
    duration: f64,
    active: &dyn Fn() -> bool,
) -> Option<f64> {
    match_frame(&times::read(file, active).ok()?, target, duration)
}

/// An accurate segment seek may clip the PTS of the covering picture to
/// the requested time. Select the original PTS before decoding a still.
pub(super) fn covering_frame(
    file: &std::fs::File,
    offset: f64,
    active: &dyn Fn() -> bool,
) -> Option<f64> {
    let times = times::around(file, offset, active).ok()?;
    let index = at_or_before(&times, offset + 1e-9)?;
    Some(times[index])
}

fn match_frame(times: &[f64], target: f64, duration: f64) -> Option<f64> {
    let index = times.partition_point(|&t| t < target - 250e-9);
    times
        .get(index)
        .copied()
        .filter(|&t| t < duration && t <= target + 250e-9)
}

#[derive(Default)]
pub(super) struct Steps {
    reader: Reader,
    cache: RefCell<Option<Table>>,
    cursor: Cell<Option<f64>>,
    // A hit can be well after the start of its frame. Remember which
    // mark was requested so the next key never repeats or skips a hit.
    marker: Cell<Option<f64>>,
    loading: Cell<bool>,
    queued: Cell<i32>,
    failed: Cell<bool>,
}

impl Steps {
    #[cfg(test)]
    pub(super) fn pending(&self) -> bool {
        self.loading.get()
    }

    pub fn cancel(&self) {
        self.cancel_lookup();
        self.marker.set(None);
        self.cursor.set(None);
    }

    // A library refresh can retain the paused feed and its precise PTS.
    // Drop pending lookups. Reconciliation translates settled markers
    // only when the same recording survives the refresh.
    pub fn cancel_lookup(&self) {
        self.reader.cancel();
        if self.loading.replace(false) {
            self.marker.set(None);
        }
        self.queued.set(0);
        self.failed.set(false);
    }

    pub fn clear(&self) {
        self.cancel();
        self.cache.take();
    }

    pub fn cursor(&self) -> Option<f64> {
        self.cursor.get()
    }

    fn marker_at(&self, elapsed: f64, paused: bool) -> Option<f64> {
        // While playing, only compensate for a seek landing just before
        // the selected hit. Once past it the actual playhead takes over.
        self.marker
            .get()
            .filter(|t| paused || (0.0..0.15).contains(&(t - elapsed)))
    }

    pub fn settled_marker(&self, elapsed: f64, paused: bool) -> Option<f64> {
        self.marker_at(elapsed, paused)
            .filter(|_| !self.loading.get())
    }

    pub fn restore(&self, cursor: Option<f64>, marker: Option<f64>) {
        self.cancel();
        self.cursor.set(cursor);
        self.marker.set(marker);
    }

    pub fn exact(&self, target: f64) -> bool {
        self.cursor.get() == Some(target)
    }

    pub fn label(&self, seconds: f64, duration: f64) -> String {
        if self.failed.get() {
            return "Frame unavailable".into();
        }
        let mut position = super::stamp(seconds);
        if self.cursor.get().is_some() {
            let ms = (seconds * 1000.).round() as u64;
            position = format!("{}.{:03}", super::stamp((ms / 1000) as f64), ms % 1000);
        }
        format!("{position}  /  {}", super::stamp(duration))
    }
}

struct Table {
    clip: Clip,
    times: Vec<f64>,
}

impl Table {
    // A pending seek can precede the first picture in this clip. Until
    // that picture is displayed, a backward step must stay before the seek.
    fn backward_cut(&self, offset: f64) -> f64 {
        self.clip.start + self.times[0].min(offset)
    }

    fn load(
        open: &dyn Fn(&Clip) -> Result<std::fs::File>,
        clip: &Clip,
        active: &dyn Fn() -> bool,
    ) -> Result<Self> {
        let file = open(clip)?;
        let mut times = times::read(&file, active)?;
        times.retain(|&pts| pts < clip.end - clip.start);
        ensure!(!times.is_empty(), "No frames in recording interval");
        Ok(Self {
            clip: clip.clone(),
            times,
        })
    }
}

fn at_or_before(times: &[f64], offset: f64) -> Option<usize> {
    times.partition_point(|&v| v <= offset).checked_sub(1)
}

fn adjacent(times: &[f64], offset: f64, back: bool) -> Option<f64> {
    let Some(at) = at_or_before(times, offset + 1e-9) else {
        return times.first().copied().filter(|_| !back);
    };
    let neighbor = if back { at.checked_sub(1)? } else { at + 1 };
    times.get(neighbor).copied()
}

fn last_before(times: &[f64], boundary: f64) -> Option<f64> {
    let cut = times.partition_point(|&t| t < boundary - 1e-6);
    times.get(cut.checked_sub(1)?).copied()
}

fn first_unseen(times: &[f64], cut: f64) -> Option<f64> {
    times.get(times.partition_point(|&t| t < cut)).copied()
}

fn first_later(
    clips: &[Clip],
    from: usize,
    covered: f64,
    active: &dyn Fn() -> bool,
    load: impl Fn(&Clip) -> Result<Table>,
) -> Result<Option<(Table, usize, f64)>> {
    let mut best = None;
    let mut distance = f64::INFINITY;
    for (candidate, clip) in clips.iter().enumerate().skip(from) {
        ensure!(active(), "Frame step canceled");
        if clip.start - covered >= distance {
            break;
        }
        if clip.end <= covered {
            continue;
        }
        let result = load(clip);
        ensure!(active(), "Frame step canceled");
        if let Ok(next) = result {
            let cut = covered - clip.start;
            if let Some(t) = first_unseen(&next.times, cut) {
                if t - cut < distance {
                    distance = t - cut;
                    best = Some((next, candidate, t));
                }
            }
        }
    }
    Ok(best)
}

fn previous(intervals: impl Iterator<Item = (f64, f64)>, at: f64) -> Vec<usize> {
    // A nested recording should not hide the end of a longer one.
    let mut choices: Vec<_> = intervals
        .enumerate()
        .filter(|(_, (start, _))| *start < at)
        .map(|(i, (_, end))| (i, end))
        .collect();
    choices.sort_unstable_by(|(i, a), (j, b)| b.total_cmp(a).then(j.cmp(i)));
    choices.into_iter().map(|(i, _)| i).collect()
}

fn first_earlier(
    clips: &[Clip],
    cut: f64,
    active: &dyn Fn() -> bool,
    load: impl Fn(&Clip) -> Result<Table>,
) -> Result<Option<(Table, usize, f64)>> {
    // A longer overlapping recording can have a much earlier final
    // picture. Compare actual timestamps relative to the cut, using the
    // sorted exclusive end times only as an upper bound.
    let mut best = None;
    let mut distance = f64::INFINITY;
    for i in previous(clips.iter().map(|c| (c.start, c.end)), cut) {
        if cut - clips[i].end >= distance {
            break;
        }
        ensure!(active(), "Frame step canceled");
        let result = load(&clips[i]);
        ensure!(active(), "Frame step canceled");
        if let Ok(table) = result {
            let boundary = cut - clips[i].start;
            if let Some(t) = last_before(&table.times, boundary) {
                if boundary - t < distance {
                    best = Some((table, i, t));
                    distance = boundary - t;
                }
            }
        }
    }
    Ok(best)
}

enum Found {
    Loaded(Table, usize, Option<f64>),
    Window(Table, super::Selection),
}

enum Request {
    Motion,
    Step {
        back: bool,
        crossing: Option<(usize, f64)>,
    },
}

impl Review {
    pub fn jump_motion(&self, back: bool) {
        self.timeline.cancel_seek();
        let paused = self.player.borrow().paused;
        let marker = self.frames.marker_at(self.scale.value(), paused);
        let Some((i, offset)) = self.timeline.motion_target(back, marker) else {
            return;
        };
        self.event_bar.cancel_seek();
        if !paused {
            self.seek_clip(i, offset, false);
            // A playing seek also lands on the picture nearest the hit. Use
            // that exact run as the anchor until playback moves beyond it.
            self.frames.marker.set(Some(self.scale.value()));
        } else if self.clip_list.get() == ClipList::Ready && !self.compare.switching() {
            self.find_frame(i, offset, Request::Motion);
        }
    }

    pub fn step_frame(&self, back: bool) {
        self.timeline.cancel_seek();
        if self.clip_list.get() != ClipList::Ready || self.compare.switching() {
            return;
        }
        self.event_bar.cancel_seek();
        let steps = &self.frames;
        if steps.loading.get() {
            let delta = if back { -1 } else { 1 };
            steps
                .queued
                .set((steps.queued.get() + delta).clamp(-30, 30));
            return;
        }
        let mut p = self.player.borrow_mut();
        if p.clips.get(p.active).is_none() {
            return;
        }
        let offset = steps.cursor.get().or(p.seek).or_else(|| {
            let feed = p.feed.as_ref()?;
            feed.displayed_time().or_else(|| feed.position())
        });
        let Some(offset) = offset else { return };
        let i = p.active;
        let crossing = if back {
            None
        } else {
            p.next_clip(self.native_motion() || self.compare.alternate(p.camera))
        };
        if !p.paused {
            if let Some(feed) = &p.feed {
                if feed.pipeline.set_state(gst::State::Paused).is_err() {
                    return;
                }
            }
            p.paused = true;
            self.play.set_image(Some(&crate::widgets::icon("play", 17)));
        }
        drop(p);
        self.find_frame(i, offset, Request::Step { back, crossing });
    }

    fn find_frame(&self, i: usize, offset: f64, request: Request) {
        let db = self.archive.borrow();
        let Some(index) = db.as_ref() else { return };
        let clips = self.player.borrow().clips.clone();
        let Some(clip) = clips.get(i) else { return };
        let steps = &self.frames;
        let marker = if matches!(request, Request::Motion) {
            // A new mark supersedes the previous seek and any repeats.
            steps.queued.set(0);
            Some(clip.start - clips[0].start + offset)
        } else {
            None
        };
        // Only native motion has a Full event navigator. Do not replace
        // the paused picture until the new window and its target PTS verify.
        let window = self
            .event_bar
            .current()
            .filter(|event| {
                !self.comparing()
                    && match request {
                        Request::Step { back: true, .. } => clips[0].start > event.exact_start,
                        Request::Step { back: false, .. } => clip.end < event.exact_end,
                        Request::Motion => false,
                    }
            })
            .map(|event| {
                let mut camera = self.cfg.camera[event.camera].clone();
                camera.url.clear();
                (event, camera)
            });
        let table = steps
            .cache
            .take()
            .filter(|t| t.clip.same_recording(clip) && t.clip.end == clip.end);
        steps.marker.set(marker);
        steps.loading.set(true);
        let weak = self.weak.clone();
        steps.reader.request_private(
            index,
            &self.cfg,
            std::time::Duration::from_secs(3),
            move |db, active| {
                let open = |clip: &Clip| db.open_clip_active(clip, active);
                let table = match table {
                    Some(t) => t,
                    None => Table::load(&open, &clips[i], active)?,
                };
                let Request::Step { back, crossing } = request else {
                    let at = at_or_before(&table.times, offset).context("No preceding picture")?;
                    let target = table.times[at];
                    return Ok(Found::Loaded(table, i, Some(target)));
                };
                if let Some(t) = adjacent(&table.times, offset, back) {
                    return Ok(Found::Loaded(table, i, Some(t)));
                }
                if back {
                    if let Some((earlier, j, t)) =
                        first_earlier(&clips[..i], table.backward_cut(offset), active, |clip| {
                            Table::load(&open, clip, active)
                        })?
                    {
                        return Ok(Found::Loaded(earlier, j, Some(t)));
                    }
                } else if let Some((j, _)) = crossing {
                    let cut = clips[i].end;
                    if let Some((next, candidate, t)) =
                        first_later(&clips, j, cut, active, |clip| {
                            Table::load(&open, clip, active)
                        })?
                    {
                        return Ok(Found::Loaded(next, candidate, Some(t)));
                    }
                }
                if let Some((event, camera)) = window {
                    let at = if back { clips[0].start } else { clips[i].end };
                    let clips = if back {
                        db.motion_window(&camera, &event, at)?
                    } else {
                        db.advancing_motion_window(&camera, &event, at)?
                    };
                    let load = |clip: &Clip| Table::load(&open, clip, active);
                    let target = if back {
                        first_earlier(&clips, table.backward_cut(offset), active, load)?
                    } else {
                        first_later(&clips, 0, at, active, load)?
                    };
                    if let Some((next, index, offset)) = target {
                        let file = Some(crate::video::PlaybackFile::inspect(open(&clips[index])?));
                        return Ok(Found::Window(
                            next,
                            super::Selection {
                                event,
                                clips,
                                index,
                                offset,
                                file,
                            },
                        ));
                    }
                }
                Ok(Found::Loaded(table, i, None))
            },
            move |result| {
                let Some(review) = weak.upgrade() else { return };
                let steps = &review.frames;
                steps.loading.set(false);
                let queued = steps.queued.take();
                if !review.open.get()
                    || !review.player.borrow().paused
                    || review.clip_list.get() != ClipList::Ready
                    || review.compare.switching()
                {
                    steps.marker.set(None);
                    return;
                }
                if let Some(found) = result {
                    steps.failed.set(false);
                    let table = match found {
                        Found::Window(table, selection) => {
                            let offset = selection.offset;
                            review.clear_feed();
                            review.install_window(selection);
                            steps.restore(Some(offset), None);
                            table
                        }
                        Found::Loaded(table, i, target) => {
                            if let Some(target) = target {
                                review.seek_clip(i, target, true);
                                steps.restore(Some(target), marker);
                            } else {
                                review.time.set_text(
                                    &steps.label(review.scale.value(), review.timeline.duration()),
                                );
                            }
                            table
                        }
                    };
                    steps.cache.replace(Some(table));
                } else if marker.is_some() {
                    // Oversized or unsupported clips still have the
                    // ordinary accurate seek used while playing.
                    review.seek_clip(i, offset, false);
                    steps.restore(None, marker);
                } else {
                    steps.failed.set(true);
                    review.time.set_text("Frame unavailable");
                    return;
                }
                if queued != 0 {
                    steps.queued.set(queued - queued.signum());
                    review.step_frame(queued < 0);
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refreshing_cancels_pending_lookups_without_rounding_the_settled_cursor() {
        let steps = Steps::default();
        steps.restore(Some(0.123456789), Some(4.0));
        steps.cancel_lookup();
        assert_eq!(steps.settled_marker(0.123456789, true), Some(4.));
        steps.loading.set(true);
        steps.queued.set(2);
        steps.cancel_lookup();
        assert!(!steps.loading.get() && steps.queued.get() == 0);
        assert!(steps.exact(0.123456789));
        assert!(steps.marker.get().is_none());
        steps.clear();
        assert!(steps.cursor().is_none());
    }

    #[test]
    fn a_playing_marker_only_compensates_for_a_picture_before_the_hit() {
        let steps = Steps::default();
        steps.marker.set(Some(0.6));
        assert_eq!(steps.marker_at(0.55, false), Some(0.6));
        assert_eq!(steps.marker_at(0.74, false), None);
        assert_eq!(steps.marker_at(0.1, false), None);
        assert_eq!(steps.marker_at(0.1, true), Some(0.6));
    }

    #[test]
    fn a_detector_hit_selects_the_picture_covering_it() {
        let times = [0.12, 0.44, 0.56, 0.8, 0.92];
        assert_eq!(at_or_before(&times, 0.1), None);
        assert_eq!(at_or_before(&times, 0.559999999), Some(1));
        assert_eq!(at_or_before(&times, 0.56), Some(2));
        assert_eq!(at_or_before(&times, 0.6), Some(2));
        assert_eq!(at_or_before(&times, 0.799), Some(2));
        assert_eq!(at_or_before(&times, 0.8), Some(3));
        assert_eq!(at_or_before(&times, 1.1), Some(4));
    }

    #[test]
    fn follows_variable_picture_timing_after_an_inexact_seek() {
        assert_eq!(adjacent(&[0.12, 0.44], 0., false), Some(0.12));
        assert_eq!(adjacent(&[0.12, 0.44], 0.12, false), Some(0.44));
        assert_eq!(adjacent(&[0.12, 0.44], 0., true), None);
        let times = [0., 0.04, 0.12, 0.14, 0.48];
        assert_eq!(adjacent(&times, 0., true), None);
        assert_eq!(adjacent(&times, 0., false), Some(0.04));
        assert_eq!(adjacent(&times, 0.128, true), Some(0.04));
        assert_eq!(adjacent(&times, 0.128, false), Some(0.14));
        assert_eq!(adjacent(&times, 0.48, false), None);
        assert_eq!(adjacent(&times, 0.51, true), Some(0.14));
    }
    #[test]
    fn comparison_tolerance_does_not_extend_a_clip() {
        let target = 0.999_999_85;
        assert_eq!(match_frame(&[1.], target, 1.), None);
        assert_eq!(match_frame(&[1.], target, 1.1), Some(1.));
    }

    #[test]
    fn backward_crossing_requires_a_strictly_earlier_picture() {
        assert_eq!(last_before(&[5.5], 5.), None);
        assert_eq!(last_before(&[5., 5.5], 5.), None);
        assert_eq!(last_before(&[4.5, 5., 5.5], 5.), Some(4.5));
    }

    #[test]
    fn crossing_skips_clips_with_only_overlapping_pictures() {
        let earlier = [0., 0.3, 0.9];
        let later = [0., 0.7, 1.2];
        assert_eq!(first_unseen(&earlier, 1.), None);
        assert_eq!(first_unseen(&later, 1.), Some(1.2));
        assert_eq!(first_unseen(&earlier, 0.9), Some(0.9));
        assert_eq!(first_unseen(&later, -4.0), Some(0.0));
    }

    #[test]
    fn crossing_skips_unreadable_candidates_but_honors_cancellation() -> Result<()> {
        use crate::model::{Archive, Config};
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../../cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        rusqlite::Connection::open(temp.path().join("index.db"))?.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES ('gate','a.mp4',1,2),('gate','a.mp4',2,3);",
        )?;
        std::fs::write(temp.path().join("a.mp4"), b"fixture")?;
        let clips = Archive::motion_reader(&cfg)?.clips(&cfg.camera[0], 1, 3)?;
        let load = |clip: &Clip| {
            ensure!(clip.start == 2., "Truncated");
            Ok(Table {
                clip: clip.clone(),
                times: vec![0.125],
            })
        };
        let (_, index, at) = first_later(&clips, 0, 1., &|| true, load)?.unwrap();
        assert_eq!((index, at), (1, 0.125));
        assert!(first_later(&clips[..1], 0, 1., &|| true, load)?.is_none());
        let back = |clip: &Clip| {
            ensure!(clip.start == 1., "Truncated");
            Ok(Table {
                clip: clip.clone(),
                times: vec![0.4],
            })
        };
        assert_eq!(
            first_earlier(&clips, 3., &|| true, back)?.map(|(_, i, t)| (i, t)),
            Some((0, 0.4))
        );
        assert_eq!(
            first_earlier(&clips, 3., &|| true, load)?.map(|(_, i, t)| (i, t)),
            Some((1, 0.125))
        );
        assert!(first_earlier(&clips, 3., &|| true, |clip| Ok(Table {
            clip: clip.clone(),
            times: vec![5.]
        }))?
        .is_none());
        assert!(first_earlier(&clips, 3., &|| false, back).is_err());
        let mut nested = clips.clone();
        nested[0].end = 4.;
        nested[1].end = 2.95;
        let (_, i, t) = first_earlier(&nested, 3., &|| true, |clip| {
            Ok(Table {
                clip: clip.clone(),
                times: vec![if clip.start == 1. { 1. } else { 0.9 }],
            })
        })?
        .unwrap();
        assert_eq!((i, t), (1, 0.9));
        // The previous recording overlaps the first displayed frame.
        // An equal timestamp is not a step. The nearer earlier one wins.
        let current = Table {
            clip: nested[1].clone(),
            times: vec![0.12],
        };
        for (offset, expected) in [(0., 0.9), (0.12, 1.05)] {
            let (_, i, t) = first_earlier(
                &nested[..1],
                current.backward_cut(offset),
                &|| true,
                |clip| {
                    Ok(Table {
                        clip: clip.clone(),
                        times: vec![0.9, 1.05, 1.12],
                    })
                },
            )?
            .unwrap();
            assert_eq!((i, t), (0, expected));
        }
        let mut overlap = clips.clone();
        overlap[0].start = 110.;
        overlap[0].end = 112.;
        overlap[1].start = 110.25;
        overlap[1].end = 111.;
        let (_, i, t) = first_later(&overlap, 0, 110., &|| true, |clip| {
            Ok(Table {
                clip: clip.clone(),
                times: vec![if clip.start == 110. { 0.4 } else { 0. }],
            })
        })?
        .unwrap();
        assert_eq!((i, t), (1, 0.));
        let active = Cell::new(true);
        assert!(first_later(&clips, 0, 1., &|| active.get(), |clip| {
            assert!(active.replace(false));
            load(clip)
        })
        .is_err());
        Ok(())
    }

    #[test]
    fn previous_segment_skips_nested_results_and_equal_starts() {
        let clips = [(10., 19.), (12., 13.), (30., 39.), (30., 44.)];
        assert_eq!(previous(clips.into_iter(), 30.), [0, 1]);
        assert_eq!(previous(clips.into_iter(), 40.), [3, 2, 0, 1]);
        assert!(previous(clips.into_iter(), 10.).is_empty());
    }
}
