//! Shared RTSP setup for the viewer and the independent recorder.
use crate::model::{Camera, Config};
use gst::prelude::*;

/// Some NVDEC plugins support the codec but predate the latency option.
/// Inspect the class without allocating a decoder for every camera.
pub fn low_delay(codec: &str) -> &'static str {
    let supported = gst::ElementFactory::find(&format!("nv{codec}dec"))
        .and_then(|factory| factory.load().ok())
        .and_then(|factory| glib::Class::<gst::Element>::from_type(factory.element_type()))
        .and_then(|class| class.find_property("max-display-delay"))
        .is_some_and(|prop| prop.flags().contains(glib::ParamFlags::WRITABLE));
    if supported {
        " max-display-delay=0"
    } else {
        ""
    }
}

/// The only interpolated values are a validated codec and fixed latency options.
/// Camera URLs and credentials go through GObject properties.
pub fn input(cam: &Camera, record: bool) -> String {
    let c = match cam.codec.as_str() {
        "h265" => "h265",
        _ => "h264",
    };
    let options = if record {
        "latency=500"
    } else {
        "latency=120 drop-on-latency=true"
    };
    format!("rtspsrc name=source protocols=tcp {options} tcp-timeout=5000000 ! application/x-rtp,media=video,encoding-name={} ! rtp{c}depay",c.to_ascii_uppercase())
}
pub fn configure(source: &gst::Element, config: &Config, cam: &Camera) {
    source.set_property("location", &cam.url);
    if !config.username.is_empty() {
        source.set_property("user-id", &config.username);
        source.set_property("user-pw", &config.password);
    }
}

/// Give each decoder the process's existing CUDA context. On a multi-camera
/// wall, creating a CUDA context per input can serialize several seconds of
/// driver startup. Weak references let the final idle preview release the GPU.
pub fn play(pipeline: &gst::Pipeline) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
    use std::sync::Mutex;
    const CUDA: &str = "gst.cuda.context";
    static ACTIVE: Mutex<Vec<glib::WeakRef<gst::Pipeline>>> = Mutex::new(Vec::new());
    let Ok(mut active) = ACTIVE.lock() else {
        return pipeline.set_state(gst::State::Playing);
    };
    active.retain(|p| p.upgrade().is_some());
    let context = active
        .iter()
        .filter_map(|p| p.upgrade())
        .find_map(|p| p.context(CUDA));
    if let Some(context) = context {
        pipeline.set_context(&context);
        active.push(pipeline.downgrade());
        drop(active);
        return pipeline.set_state(gst::State::Playing);
    }
    // Serialize only the first transition, when the decoder creates the
    // context. Never share the GL display, sinks, or camera-specific state.
    let result = pipeline.set_state(gst::State::Playing);
    if result.is_ok() && pipeline.context(CUDA).is_some() {
        active.push(pipeline.downgrade());
    }
    result
}

/// A live input can start partway through a group of pictures. Wait until a
/// clean access unit can be decoded independently before using it for video,
/// motion comparison or the first file. Subsequent delta frames pass unchanged.
pub fn wait_for_keyframe(parsed: &gst::Element) -> anyhow::Result<()> {
    use anyhow::Context;
    parsed
        .static_pad("src")
        .context("Missing parsed video")?
        .add_probe(gst::PadProbeType::BUFFER, |_, info| {
            if info.buffer().is_some_and(independent) {
                gst::PadProbeReturn::Remove
            } else {
                gst::PadProbeReturn::Drop
            }
        })
        .context("Cannot monitor the first keyframe")?;
    Ok(())
}

fn independent(buffer: &gst::Buffer) -> bool {
    !buffer
        .flags()
        .intersects(gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::CORRUPTED)
        && buffer.pts().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keyframe_gate_rejects_mid_group_and_corrupt_starts() {
        gst::init().unwrap();
        let mut buffer = gst::Buffer::new();
        assert!(!independent(&buffer));
        buffer.get_mut().unwrap().set_pts(gst::ClockTime::ZERO);
        for flag in [gst::BufferFlags::DELTA_UNIT, gst::BufferFlags::CORRUPTED] {
            buffer.get_mut().unwrap().set_flags(flag);
            assert!(!independent(&buffer));
            buffer.get_mut().unwrap().unset_flags(flag);
        }
        assert!(independent(&buffer));
    }
    #[test]
    fn no_interpolation() {
        let camera = Camera {
            id: "a".into(),
            name: "Gate".into(),
            url: "rtsp://invalid.example/ ! fakesink".into(),
            codec: "h265".into(),
            force_square_pixels: false,
        };
        for record in [false, true] {
            let desc = input(&camera, record);
            assert!(!desc.contains("invalid.example"));
            assert!(desc.contains("rtph265depay"));
        }
    }
}
