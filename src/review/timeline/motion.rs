//! A trigger is a detector timestamp, not the start of the retained MP4.
//! Group adjacent checks into navigable intervals. Keep the source index
//! because several recordings can cover the same time.
use super::Clip;

#[derive(Debug, Copy, Clone, PartialEq)]
pub(super) struct Run {
    pub start: f64,
    pub end: f64,
    clip: usize,
    offset: f64,
}

pub(super) fn runs(clips: &[Clip], start: f64, gaps: &[(f64, f64)]) -> Vec<Run> {
    group(
        clips.iter().map(|c| (c.start, c.motion_times())),
        start,
        gaps,
    )
}

fn group(
    clips: impl Iterator<Item = (f64, impl Iterator<Item = f64>)>,
    start: f64,
    gaps: &[(f64, f64)],
) -> Vec<Run> {
    let mut marks: Vec<Run> = Vec::new();
    for (clip, (base, times)) in clips.enumerate() {
        for time in times {
            // Detector offsets are stored in integer milliseconds. Undo
            // epoch rounding before a seek exactly on a frame boundary.
            let offset = ((time - base) * 1000.).round() / 1000.;
            let at = (base - start) + offset;
            // The common case is a long series of hits in one segment.
            // Merge these before sorting neighboring or nested segments.
            if let Some(last) = marks.last_mut() {
                if last.clip == clip && at <= last.end + 1. {
                    last.end = at;
                    continue;
                }
            }
            marks.push(Run {
                start: at,
                end: at,
                clip,
                offset,
            });
        }
    }
    marks.sort_unstable_by(|a, b| a.start.total_cmp(&b.start).then(a.clip.cmp(&b.clip)));
    let mut gap = 0;
    marks.dedup_by(|next, last| {
        while gap < gaps.len() && gaps[gap].1 <= last.end {
            gap += 1;
        }
        if next.start <= last.end + 1. && gaps.get(gap).is_none_or(|g| g.0 >= next.start) {
            last.end = last.end.max(next.end);
            return true;
        }
        false
    });
    marks
}

pub(super) fn target(
    runs: &[Run],
    elapsed: f64,
    back: bool,
    marker: Option<f64>,
) -> Option<(usize, f64)> {
    // Use the selected start, not a broad exclusion window. Even a very
    // short recording gap separates two valid targets. During ordinary
    // playback treat a just-passed hit as current for the Back action.
    let run = if back {
        let at = marker.unwrap_or_else(|| {
            let i = runs.partition_point(|r| r.start <= elapsed);
            runs[..i]
                .last()
                .filter(|r| elapsed - r.start < 0.15)
                .map_or(elapsed, |r| r.start)
        });
        let i = runs.partition_point(|r| r.start < at);
        if i == 0 {
            runs.last()
        } else {
            runs.get(i - 1)
        }
    } else {
        let at = marker.unwrap_or(elapsed);
        let i = runs.partition_point(|r| r.start <= at);
        runs.get(i).or_else(|| runs.first())
    }?;
    Some((run.clip, run.offset))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_group_across_continuous_footage_and_seek_back_to_the_exact_source() {
        let series = [
            (100., vec![101., 101.7, 104., 109.9]),
            (102., vec![102.2, 103.]),
            (110., vec![110.1]),
            (110.7, vec![110.9]),
        ];
        let runs = group(
            series.into_iter().map(|(s, v)| (s, v.into_iter())),
            100.,
            &[(10.5, 10.7)],
        );
        assert_eq!(runs.len(), 3);
        assert_eq!((runs[0].start, runs[0].end), (1., 4.));
        assert!((runs[1].start - 9.9).abs() < 1e-6);
        assert!((runs[1].end - 10.1).abs() < 1e-6);
        assert_eq!(target(&runs, 0., false, None), Some((0, 1.)));
        assert_eq!(target(&runs, 1., false, None), Some((0, 9.9)));
        assert_eq!(target(&runs, 10., false, None), Some((3, 0.2)));
        assert_eq!(target(&runs, 12., false, None), Some((0, 1.)));
        assert_eq!(target(&runs, 1.03, true, None), Some((3, 0.2)));
        assert_eq!(target(&runs, 2., true, None), Some((0, 1.)));
        assert_eq!(target(&[], 4., false, None), None);
        assert_eq!(target(&[], 4., true, None), None);
    }

    #[test]
    fn seeks_on_a_five_fps_boundary_keep_the_detector_millisecond() {
        let start = 1_800_000_000.;
        let marks = [(0., 0.6), (3., 0.8), (6., 1.6)];
        let runs = group(
            marks.into_iter().map(|(delta, offset)| {
                let base = start + delta;
                (base, std::iter::once(base + offset))
            }),
            start,
            &[],
        );
        for (i, (delta, offset)) in marks.into_iter().enumerate() {
            assert_eq!(target(&runs, delta, false, None), Some((i, offset)));
            assert_eq!(runs[i].start, delta + offset);
        }
    }

    #[test]
    fn paused_jumps_follow_requests_even_before_the_display_catches_up() {
        let series = [(0., 0.6), (0.7, 0.74), (2., 2.5)];
        let runs = group(
            series.into_iter().map(|(s, t)| (s, std::iter::once(t))),
            0.,
            &[(0.65, 0.7), (1., 2.)],
        );
        assert_eq!(target(&runs, 0.60, false, None), Some((1, 0.04)));
        assert_eq!(target(&runs, 0.72, false, None), Some((1, 0.04)));
        assert_eq!(target(&runs, runs[1].start, true, None), Some((0, 0.6)));
        let next = |i: usize| target(&runs, 0.4, false, Some(runs[i].start));
        let prev = |i: usize| target(&runs, 0.4, true, Some(runs[i].start));
        assert_eq!(next(0), Some((1, 0.04)));
        assert_eq!(next(1), Some((2, 0.5)));
        assert_eq!(prev(1), Some((0, 0.6)));
        assert_eq!(prev(0), Some((2, 0.5)));
        assert_eq!(next(2), Some((0, 0.6)));
    }
}
