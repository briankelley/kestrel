//! Shared RTSP setup for the viewer and the independent recorder.
use crate::model::{Camera, Config};
use gst::prelude::*;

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
    }
    if !config.password.is_empty() {
        source.set_property("user-pw", &config.password);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_interpolation() {
        let camera = Camera {
            id: "a".into(),
            name: "Gate".into(),
            url: "rtsp://invalid.example/ ! fakesink".into(),
            codec: "h265".into(),
        };
        for record in [false, true] {
            let desc = input(&camera, record);
            assert!(!desc.contains("invalid.example"));
            assert!(desc.contains("rtph265depay"));
        }
    }
}
