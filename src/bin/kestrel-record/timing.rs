//! Correct decode times on the mux branch without buffering any extra video.
use anyhow::{Context, Result};
use gst::{prelude::*, ClockTime};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

// On GStreamer 1.24, a lookahead spanning several seconds can return
// backwards DTS even when all presentation timestamps are intact. Track
// just the times of the access units already held by the codec plugin.
#[derive(Default)]
struct Window {
    coded: VecDeque<(ClockTime, bool)>,
    display: Vec<ClockTime>,
    shift: Option<ClockTime>,
    lead: Option<ClockTime>,
    previous: Option<ClockTime>,
}

impl Window {
    fn push(&mut self, b: &gst::BufferRef) -> Option<()> {
        let pts = b.pts()?;
        if self.coded.len() >= 32 {
            return None;
        }
        self.coded
            .push_back((pts, !b.flags().contains(gst::BufferFlags::DELTA_UNIT)));
        self.display.push(pts);
        Some(())
    }

    fn pop(&mut self, b: &mut gst::Buffer) -> Option<()> {
        let pts = b.pts()?;
        let step = b.duration()?;
        let (head, _) = self.coded.pop_front()?;
        // The plugin rebases its output to leave space for negative DTS.
        let shift = *self.shift.get_or_insert(pts.checked_sub(head)?);
        if head.checked_add(shift)? != pts {
            return None;
        }
        // A slower group of pictures may need earlier decode times than
        // the nominal lead allows. Leave room for the pending B frames.
        let mut latest = pts;
        for (i, (t, _)) in self.coded.iter().enumerate() {
            let allowance = step.checked_mul(i as u64 + 1)?;
            latest = latest.min(t.checked_add(shift)?.checked_sub(allowance)?);
        }
        // An initial burst of sparse pictures can leave the plugin's
        // first DTS unset. An inversion still needs a decode lead.
        let lead = *self.lead.get_or_insert_with(|| {
            let native = pts - latest.min(b.dts().unwrap_or(pts));
            if native == ClockTime::ZERO && !self.coded.iter().map(|(t, _)| t).is_sorted() {
                step
            } else {
                native
            }
        });
        if lead == ClockTime::ZERO {
            return None;
        }
        // Match each coded picture to one presentation time in ascending
        // order. Preserve the actual cadence, including gaps and rate changes.
        self.display.sort_unstable();
        let target = self
            .display
            .remove(0)
            .checked_add(shift)?
            .checked_sub(lead)?;
        let dts = target.min(latest);
        if self.previous.is_some_and(|prev| prev >= dts) {
            return None;
        }
        self.previous = Some(dts);

        // MP4 derives the final sample's end from DTS + duration. Moving
        // it earlier must not cut off a reference picture displayed later.
        if dts < target && self.coded.front().is_none_or(|(_, key)| *key) {
            let duration = step.checked_add(target - dts)?;
            b.make_mut().set_duration(duration);
        }
        if b.dts() != Some(dts) {
            b.make_mut().set_dts(dts);
        }
        Some(())
    }
}

pub(super) fn attach(pipe: &gst::Pipeline) -> Result<()> {
    let Some(stamp) = pipe.by_name("timing") else {
        return Ok(());
    };
    let state = Arc::new(Mutex::new(Some(Window::default())));
    for (pad, input) in [("sink", true), ("src", false)] {
        let state = state.clone();
        stamp
            .static_pad(pad)
            .context("Missing timestamp pad")?
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                let (Ok(mut state), Some(buffer)) = (state.lock(), info.buffer_mut()) else {
                    return gst::PadProbeReturn::Remove;
                };
                let updated =
                    state
                        .as_mut()
                        .and_then(|w| if input { w.push(buffer) } else { w.pop(buffer) });
                if updated.is_none() {
                    // Pass through native timing for streams without reordering
                    // or when input and output cannot be matched reliably.
                    *state = None;
                    return gst::PadProbeReturn::Remove;
                }
                gst::PadProbeReturn::Ok
            })
            .context("Cannot monitor encoded timestamps")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ms: u64) -> gst::Buffer {
        let mut frame = gst::Buffer::new();
        let b = frame.get_mut().unwrap();
        b.set_pts(ClockTime::from_mseconds(ms));
        b.set_duration(ClockTime::from_mseconds(100));
        b.set_flags(gst::BufferFlags::DELTA_UNIT);
        frame
    }

    #[test]
    fn slower_reference_frame_survives_a_split_or_end_of_stream() {
        gst::init().unwrap();
        for split in [true, false] {
            let mut window = Window::default();
            // Coded timestamps include a jump to the next reference
            // picture, followed by two older pictures in reverse order.
            let times = [0, 300, 200, 100, 1400, 500, 400];
            for t in times {
                window.push(&frame(t)).unwrap();
            }
            if split {
                let mut key = frame(1500);
                key.get_mut()
                    .unwrap()
                    .unset_flags(gst::BufferFlags::DELTA_UNIT);
                window.push(&key).unwrap();
            }
            for (i, t) in times.into_iter().enumerate() {
                let mut out = frame(2000 + t);
                // The plugin moved the timeline by 2 s and supplied
                // unusable duplicate decode timestamps.
                out.get_mut()
                    .unwrap()
                    .set_dts(ClockTime::from_mseconds(1800));
                window.pop(&mut out).unwrap();
                assert_eq!(out.pts().unwrap().mseconds(), 2000 + t);
                assert_eq!(out.dts().unwrap().mseconds(), 1800 + i as u64 * 100);
                let duration = out.duration().unwrap().mseconds();
                assert_eq!(duration, if t == 400 { 900 } else { 100 });
            }
        }
    }

    #[test]
    fn sparse_start_can_supply_no_native_dts_before_returning_to_full_rate() {
        gst::init().unwrap();
        let mut window = Window::default();
        let times = [0, 3000, 2000, 1000, 3300, 3200, 3100];
        for t in times {
            window.push(&frame(t)).unwrap();
        }
        let mut previous = None;
        for t in times {
            let mut out = frame(2000 + t);
            window.pop(&mut out).unwrap();
            let dts = out.dts().unwrap();
            assert!(previous.is_none_or(|last| last < dts));
            assert!(dts <= out.pts().unwrap());
            previous = Some(dts);
        }
    }

    #[test]
    fn passthrough_and_unmatched_stamps_keep_native_timing() {
        gst::init().unwrap();
        let mut window = Window::default();
        assert!(window.push(&gst::Buffer::new()).is_none());
        for _ in 0..32 {
            window.push(&frame(0)).unwrap();
        }
        assert!(window.push(&frame(0)).is_none());
        for lead in [0, 200] {
            let mut window = Window::default();
            let mut out = frame(1000);
            out.get_mut()
                .unwrap()
                .set_dts(ClockTime::from_mseconds(1000 - lead));
            window.push(&frame(0)).unwrap();
            if lead != 0 {
                window.pop(&mut out).unwrap();
                window.push(&frame(100)).unwrap();
            }
            assert!(window.pop(&mut out).is_none());
            assert_eq!(out.dts().unwrap().mseconds(), 1000 - lead);
            assert_eq!(out.duration().unwrap().mseconds(), 100);
        }
    }
}
