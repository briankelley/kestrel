//! One JPEG from the selected, freshly verified recording. Keep decode,
//! seeking and compression on the copy worker. Never use a live source.
use super::{utc, Control, Result, Stage, INVALID, WRITE};
use crate::model::Camera;
use gst::prelude::*;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::Write,
    os::fd::AsRawFd,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

pub(super) const MAX_BYTES: u64 = 32 << 20;
pub(super) const DECODE: &str =
    "Cannot read that frame. Try a different moment or save the original clips.";

#[derive(Clone, Copy)]
pub(super) struct Still {
    pub offset: f64,
    pub exact: bool,
    fallback_codec: &'static str,
    square: bool,
}

// Name a frame at the same millisecond precision as the timeline. A
// floating-point Unix timestamp cannot represent every source nanosecond.
pub(super) fn timestamp(when: f64) -> Result<String> {
    let ms = (when * 1000.).round() as i64;
    let date = glib::DateTime::from_unix_utc(ms.div_euclid(1000))
        .and_then(|d| d.format("%Y-%m-%dT%H:%M:%S"))
        .map_err(|_| INVALID)?;
    Ok(format!("{date}.{:03}Z", ms.rem_euclid(1000)))
}

impl Still {
    pub fn new(cam: &Camera, offset: f64, exact: bool) -> Result<Self> {
        let codec = match cam.codec.as_str() {
            "h264" => "h264",
            "h265" => "h265",
            _ => return Err(INVALID),
        };
        if !offset.is_finite() || offset < 0. {
            return Err(INVALID);
        }
        Ok(Self {
            offset,
            exact,
            fallback_codec: codec,
            square: cam.force_square_pixels,
        })
    }

    pub fn write(
        self,
        input: &File,
        control: &Control,
        stage: &mut Stage,
        camera: &str,
        start: f64,
        reserve: u64,
    ) -> Result<()> {
        let mut frame = self;
        if !frame.exact {
            let original = super::super::frames::covering_frame(input, self.offset, &|| {
                control.check().is_ok()
            });
            control.check()?;
            frame.offset = original.ok_or(DECODE)?;
            frame.exact = true;
        }
        let sample = frame.sample(input, control)?;
        let buffer = sample.buffer().ok_or(DECODE)?;
        let pts = sample
            .segment()
            .and_then(|s| s.downcast_ref::<gst::ClockTime>())
            .and_then(|s| s.to_stream_time(buffer.pts()?))
            .ok_or(DECODE)?;
        let offset = pts.nseconds() as f64 / 1e9;
        if (offset - frame.offset).abs() > 0.001 {
            return Err(DECODE);
        }
        if !self.exact {
            // An accurate seek may rewrite the PTS. Seek to the original
            // frame first, then prove the requested instant lies in its
            // half-open display interval. A still at its PTS needs no span.
            let target = gst::ClockTime::try_from_seconds_f64(self.offset).map_err(|_| DECODE)?;
            let elapsed = target.checked_sub(pts).ok_or(DECODE)?;
            if !elapsed.is_zero() && buffer.duration().is_none_or(|duration| elapsed >= duration) {
                return Err(DECODE);
            }
        }
        if !(1..=MAX_BYTES as usize).contains(&buffer.size()) {
            return Err(DECODE);
        }
        let image = buffer.map_readable().map_err(|_| DECODE)?;
        let jpeg = image.as_slice();
        control.check()?;
        control.space(&stage.dir, jpeg.len() as u64, 1, reserve)?;
        let mut out = stage.create("frame.jpg")?;
        let mut left = jpeg.len();
        for chunk in jpeg.chunks(256 << 10) {
            if reserve != 0 {
                control.space(&out, left as u64, 1, reserve)?;
            }
            control.check()?;
            out.write_all(chunk).map_err(|_| WRITE)?;
            left -= chunk.len();
        }
        out.sync_all().map_err(|_| WRITE)?;
        let digest = format!("{:x}", Sha256::digest(jpeg));
        stage.seal_media("frame.jpg", &out, jpeg.len() as u64, &digest, control)?;
        control.copied.store(jpeg.len() as u64, Ordering::Relaxed);
        let mut index = super::IndexFile::new(stage)?;
        if reserve != 0 {
            control.space(&index.file, 0, 1, reserve)?;
        }
        writeln!(index,
            "Kestrel still image\nCamera ID  {camera}\nAll times in UTC\n\nframe.jpg\nTime  {}\nRecording start  {}\nBytes  {}\nSHA-256  {digest}",
            timestamp(start + offset)?, utc(start)?, jpeg.len(),
        ).map_err(|_| WRITE)?;
        index.finish(stage, control)
    }

    fn sample(self, input: &File, control: &Control) -> Result<gst::Sample> {
        control.check()?;
        let codec = kestrel_wall::mp4::playback_codec(input).unwrap_or(self.fallback_codec);
        control.check()?;
        // JPEG viewers generally assume square pixels. Fit non-square video
        // before encoding unless the operator explicitly overrides the PAR.
        let convert = if self.square {
            "videoconvert ! video/x-raw,format=I420"
        } else {
            "videoconvertscale add-borders=false ! video/x-raw,format=I420,pixel-aspect-ratio=1/1,width=[1,4096],height=[1,4096]"
        };
        let pipeline = gst::parse_launch(&format!(
            "filesrc name=input ! qtdemux name=m m.video_0 ! {codec}parse name=parsed ! \
             video/x-{codec},width=[1,4096],height=[1,4096] ! avdec_{codec} max-threads=2 ! \
             {convert} ! jpegenc quality=95 ! fakesink name=output enable-last-sample=true"
        ))
        .map_err(|_| DECODE)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| DECODE)?;
        pipeline
            .by_name("input")
            .ok_or(DECODE)?
            .set_property("location", format!("/proc/self/fd/{}", input.as_raw_fd()));
        let bus = pipeline.bus().ok_or(DECODE)?;
        let start = Instant::now();
        let preroll = || loop {
            control.check()?;
            if start.elapsed() > Duration::from_secs(10) {
                return Err(DECODE);
            }
            if let Some(message) = bus.timed_pop_filtered(
                gst::ClockTime::from_mseconds(25),
                &[
                    gst::MessageType::Error,
                    gst::MessageType::Eos,
                    gst::MessageType::AsyncDone,
                ],
            ) {
                return if message.type_() == gst::MessageType::AsyncDone {
                    Ok(())
                } else {
                    Err(DECODE)
                };
            }
        };
        let result = (|| {
            control.check()?;
            pipeline.set_state(gst::State::Paused).map_err(|_| DECODE)?;
            preroll()?;
            if self.offset > 0. {
                let target = gst::ClockTime::from_nseconds((self.offset * 1e9).round() as u64);
                if self.exact {
                    crate::video::trim_preroll(&pipeline, target).ok_or(DECODE)?;
                }
                pipeline
                    .seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE, target)
                    .map_err(|_| DECODE)?;
                preroll()?;
            }
            pipeline
                .by_name("output")
                .ok_or(DECODE)?
                .property::<Option<gst::Sample>>("last-sample")
                .ok_or(DECODE)
        })();
        pipeline.set_state(gst::State::Null).map_err(|_| DECODE)?;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_export_follows_the_clip_after_a_profile_codec_change() -> anyhow::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        gst::init()?;
        for (recorded, live, encoder) in [
            ("h264", "h265", "x264enc threads=1"),
            (
                "h265",
                "h264",
                "x265enc option-string=pools=none:frame-threads=1",
            ),
        ] {
            let input = tempfile::tempfile()?;
            let pipeline = gst::parse_launch(&format!(
                "videotestsrc num-buffers=8 pattern=ball ! \
                 video/x-raw,format=I420,width=160,height=90,framerate=5/1 ! \
                 {encoder} tune=zerolatency speed-preset=ultrafast ! {recorded}parse ! \
                 mp4mux ! filesink name=output"
            ))?
            .downcast::<gst::Pipeline>()
            .unwrap();
            pipeline
                .by_name("output")
                .unwrap()
                .set_property("location", format!("/proc/self/fd/{}", input.as_raw_fd()));
            pipeline.set_state(gst::State::Playing)?;
            let message = pipeline.bus().unwrap().timed_pop_filtered(
                gst::ClockTime::from_seconds(6),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            );
            pipeline.set_state(gst::State::Null)?;
            assert_eq!(message.unwrap().type_(), gst::MessageType::Eos);
            let camera = Camera {
                id: "fixture".into(),
                name: "Test".into(),
                url: String::new(),
                codec: live.into(),
                force_square_pixels: false,
            };
            let still = Still::new(&camera, 0.4, true).unwrap();
            let sample = still.sample(&input, &Control::default()).unwrap();
            let frame = sample.buffer().unwrap().map_readable()?;
            assert!(frame.as_slice().starts_with(&[0xff, 0xd8]));
            // A path-only descriptor deterministically fails the optional
            // positional read. filesrc can still read this same fixture.
            let pinned = File::options()
                .read(true)
                .custom_flags(nix::libc::O_PATH)
                .open(format!("/proc/self/fd/{}", input.as_raw_fd()))?;
            assert!(kestrel_wall::mp4::video_codec(&pinned).is_err());
            let matching = Camera {
                codec: recorded.into(),
                ..camera
            };
            let fallback = Still::new(&matching, 0.4, true).unwrap();
            let sample = fallback.sample(&pinned, &Control::default()).unwrap();
            assert!(sample.buffer().unwrap().size() > 0);
        }
        Ok(())
    }
}
