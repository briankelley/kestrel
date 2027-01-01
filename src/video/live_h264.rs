//! Keep live H.264 pictures moving between keyframes on NVDEC.
use gst::prelude::*;
use std::sync::{Arc, Mutex};

// With no useful reorder limit, nvh264dec can keep several P pictures in
// its decoded picture buffer until the next keyframe. GTK then paints just
// the last one. max-display-delay controls a separate queue.
#[derive(Default)]
struct Cadence {
    previous: Option<gst::ClockTime>,
    // None until a keyframe. Count consecutive delta inputs without output.
    pending: Option<u8>,
    reordered: bool,
    flexible: bool,
}

impl Cadence {
    fn discard_group(&mut self) {
        self.pending = None;
        self.flexible = false;
    }

    fn input(&mut self, pts: Option<gst::ClockTime>, flags: gst::BufferFlags) {
        let invalid =
            gst::BufferFlags::CORRUPTED | gst::BufferFlags::GAP | gst::BufferFlags::DECODE_ONLY;
        if flags.contains(gst::BufferFlags::DISCONT) {
            *self = Self::default();
        }
        // A missing or duplicate time spoils this group. Retain the last
        // known time so a gap cannot hide reordering (e.g. 9, missing, 7).
        if flags.intersects(invalid) || pts.is_none() || pts == self.previous {
            self.discard_group();
            return;
        }
        // Flexible compliance can release a reference picture too early
        // on reordered streams. Stay on auto until a stream reset.
        if let (Some(prev), Some(p)) = (self.previous, pts) {
            self.reordered |= p < prev;
        }
        if self.reordered {
            self.discard_group();
            return;
        }
        self.previous = pts;
        if !flags.contains(gst::BufferFlags::DELTA_UNIT) {
            // Switch only at a keyframe after observing a whole ordered
            // group. Allow normal one- or two-picture decode latency.
            self.flexible |= self.pending.is_some_and(|n| n >= 3);
            self.pending = Some(0);
        } else if let Some(n) = &mut self.pending {
            *n = n.saturating_add(1);
        }
    }

    fn output(&mut self) {
        if let Some(n) = &mut self.pending {
            *n = 0;
        }
    }
}

// Restrict this to the native live parser's immediate NVDEC H.264 peer.
// Older plugins may lack the compliance property or its low-latency mode.
fn decoder_pads(parsed: &gst::Element) -> Option<(gst::Pad, gst::Pad)> {
    let input = parsed.static_pad("src")?.peer()?;
    let decoder = input.parent_element()?;
    if decoder.factory()?.name() != "nvh264dec" {
        return None;
    }
    let property = decoder.find_property("compliance")?;
    let flags = property.flags();
    if !flags.contains(glib::ParamFlags::WRITABLE)
        || flags.contains(glib::ParamFlags::CONSTRUCT_ONLY)
    {
        return None;
    }
    let modes = glib::EnumClass::with_type(property.value_type())?;
    modes.value_by_nick("auto")?;
    modes.value_by_nick("flexible")?;
    Some((input, decoder.static_pad("src")?))
}

pub(super) fn watch(parsed: &gst::Element) {
    let Some((input, output)) = decoder_pads(parsed) else {
        return;
    };
    let state = Arc::new(Mutex::new(Cadence::default()));
    let delivered = state.clone();
    if output
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            if let Ok(mut s) = delivered.lock() {
                s.output();
            }
            gst::PadProbeReturn::Ok
        })
        .is_none()
    {
        return;
    }

    // Change the decoder on its serialized input before it processes the
    // picture. Keep no strong reference from either pad back to the decoder.
    let events = gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::EVENT_FLUSH;
    let data = gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST;
    input.add_probe(data | events, move |pad, info| {
        let Ok(mut state) = state.lock() else {
            return gst::PadProbeReturn::Remove;
        };
        let before = state.flexible;
        if let Some(b) = info.buffer() {
            state.input(b.pts(), b.flags());
        } else if info.buffer_list().is_some() {
            state.discard_group();
        } else if let Some(event) = info.event() {
            match event.type_() {
                gst::EventType::StreamStart
                | gst::EventType::Caps
                | gst::EventType::Segment
                | gst::EventType::FlushStop => *state = Cadence::default(),
                gst::EventType::Gap => state.discard_group(),
                _ => {}
            }
        }
        let after = state.flexible;
        drop(state);
        if before != after {
            if let Some(decoder) = pad.parent_element() {
                decoder
                    .set_property_from_str("compliance", if after { "flexible" } else { "auto" });
            }
        }
        gst::PadProbeReturn::Ok
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use gst::{BufferFlags as Flags, ClockTime};

    fn picture(n: u64) -> Option<ClockTime> {
        Some(ClockTime::from_mseconds(n * 160))
    }

    fn stalled_group(state: &mut Cadence) {
        state.input(picture(0), Flags::empty());
        state.input(picture(1), Flags::DELTA_UNIT);
        state.output(); // IDR released on the first delta
        for n in 2..6 {
            state.input(picture(n), Flags::DELTA_UNIT);
        }
    }

    #[test]
    fn only_a_stalled_ordered_group_changes_mode_at_the_next_keyframe() {
        let mut state = Cadence::default();
        // Joining mid-group or having a short decode delay is not a stall.
        for n in 0..5 {
            state.input(picture(n), Flags::DELTA_UNIT);
        }
        for start in [5, 11] {
            state.input(picture(start), Flags::empty());
            assert!(!state.flexible);
            for n in start + 1..start + 6 {
                state.input(picture(n), Flags::DELTA_UNIT);
                if n < start + 4 {
                    state.output();
                }
            }
        }
        state.input(picture(17), Flags::empty());
        assert!(!state.flexible);

        let mut state = Cadence::default();
        stalled_group(&mut state);
        assert!(!state.flexible);
        state.input(picture(6), Flags::empty());
        assert!(state.flexible);
        state.output();
        state.input(picture(7), Flags::DELTA_UNIT);
        state.output();
        state.input(picture(8), Flags::empty());
        assert!(state.flexible);
    }

    #[test]
    fn ambiguous_or_reordered_timestamps_keep_or_restore_auto() {
        for pts in [None, picture(4), picture(5)] {
            let mut state = Cadence::default();
            stalled_group(&mut state);
            state.input(pts, Flags::DELTA_UNIT);
            state.input(picture(6), Flags::empty());
            assert!(!state.flexible);
        }
        let mut state = Cadence::default();
        stalled_group(&mut state);
        state.input(picture(6), Flags::empty());
        assert!(state.flexible);
        state.input(picture(9), Flags::DELTA_UNIT);
        state.input(None, Flags::DELTA_UNIT);
        state.input(picture(7), Flags::DELTA_UNIT);
        state.input(None, Flags::DELTA_UNIT);
        state.input(picture(10), Flags::empty());
        assert!(!state.flexible);
        for n in 11..17 {
            state.input(picture(n), Flags::DELTA_UNIT);
        }
        state.input(picture(17), Flags::empty());
        assert!(!state.flexible);
    }

    #[test]
    fn an_isolated_bad_timestamp_requires_a_fresh_ordered_group() {
        for (bad, flags) in [
            (None, Flags::DELTA_UNIT),
            (None, Flags::empty()),
            (picture(6), Flags::DELTA_UNIT),
            (picture(6), Flags::empty()),
        ] {
            let mut state = Cadence::default();
            stalled_group(&mut state);
            state.input(picture(6), Flags::empty());
            assert!(state.flexible);
            state.input(bad, flags);
            assert!(!state.flexible);
            for n in 7..12 {
                state.input(picture(n), Flags::DELTA_UNIT);
            }
            state.input(picture(12), Flags::empty());
            assert!(!state.flexible);
            for n in 13..18 {
                state.input(picture(n), Flags::DELTA_UNIT);
            }
            state.input(picture(18), Flags::empty());
            assert!(state.flexible);
        }
    }

    #[test]
    fn a_broken_group_cannot_trigger_early_output() {
        for flag in [
            Flags::DISCONT,
            Flags::CORRUPTED,
            Flags::GAP,
            Flags::DECODE_ONLY,
        ] {
            let mut state = Cadence::default();
            stalled_group(&mut state);
            state.input(picture(6), flag);
            assert!(!state.flexible);
        }
    }

    #[test]
    #[ignore = "Requires an NVIDIA GPU, nvh264dec with flexible compliance, and x264enc"]
    fn live_main_profile_delivers_pictures_between_keyframes() -> anyhow::Result<()> {
        gst::init()?;
        check_delivery(false)?;
        check_delivery(true)
    }

    fn check_delivery(reordered: bool) -> anyhow::Result<()> {
        // Allow reordering but bias this moving pattern toward P pictures.
        // A large reference buffer can hold the entire six-picture group.
        let options = if reordered {
            "bframes=2 b-adapt=false"
        } else {
            "bframes=1 option-string=b-bias=-100 ref=8"
        };
        let delay = kestrel_wall::stream::low_delay("h264");
        let pipe = gst::parse::launch(&format!(
            "videotestsrc is-live=true num-buffers=24 pattern=ball ! \
             video/x-raw,width=320,height=192,framerate=6/1,format=I420 ! \
             x264enc threads=1 key-int-max=6 {options} ! \
             video/x-h264,profile=main ! h264parse name=parsed ! \
             nvh264dec name=decoder{delay} ! fakesink sync=false async=false"
        ))?
        .downcast::<gst::Pipeline>()
        .unwrap();
        let parsed = pipe.by_name("parsed").unwrap();
        kestrel_wall::stream::wait_for_keyframe(&parsed)?;
        watch(&parsed);

        // Count distinct input turns that release a picture. Totals alone
        // miss bursts, and wall-clock thresholds depend on machine load.
        let decoder = pipe.by_name("decoder").unwrap();
        #[derive(Default)]
        struct Trace {
            inputs: Vec<Option<ClockTime>>,
            outputs: Vec<Option<ClockTime>>,
            turns: Vec<usize>,
            flexible: bool,
        }
        let trace = Arc::new(Mutex::new(Trace::default()));
        for name in ["sink", "src"] {
            let trace = trace.clone();
            decoder
                .static_pad(name)
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                    let pts = info.buffer().unwrap().pts();
                    let mut trace = trace.lock().unwrap();
                    if name == "sink" {
                        trace.inputs.push(pts);
                        let value = pad.parent_element().unwrap().property_value("compliance");
                        trace.flexible |=
                            glib::EnumValue::from_value(&value).unwrap().1.nick() == "flexible";
                    } else {
                        let input = trace.inputs.len();
                        trace.turns.push(input);
                        trace.outputs.push(pts);
                    }
                    gst::PadProbeReturn::Ok
                })
                .unwrap();
        }
        pipe.set_state(gst::State::Playing)?;
        let done = pipe.bus().unwrap().timed_pop_filtered(
            gst::ClockTime::from_seconds(12),
            &[gst::MessageType::Error, gst::MessageType::Eos],
        );
        pipe.set_state(gst::State::Null)?;
        assert!(done.is_some_and(|m| m.type_() == gst::MessageType::Eos));
        let mut trace = trace.lock().unwrap();
        assert_eq!(trace.inputs.len(), 24);
        assert!(trace.inputs.iter().all(Option::is_some));
        assert_eq!(!trace.inputs.is_sorted(), reordered);
        trace.inputs.sort();
        assert_eq!(trace.outputs, trace.inputs);
        if reordered {
            assert!(!trace.flexible);
        } else {
            let mut turns = trace.turns[12..18].to_vec();
            turns.dedup();
            assert!(
                turns.len() >= 4,
                "picture deliveries clustered at {turns:?}"
            );
        }
        Ok(())
    }
}
