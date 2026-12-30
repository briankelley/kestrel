//! Only offer recognized scalar controls that are present in the settings
//! and have usable, bounded options in the corresponding capabilities.
use super::{at, patch_range, scalar, Node, Result, Section, INVALID};
use crate::inventory::isapi::{codec_name, motion_enabled};

const WIDTH: &str = "Video/videoResolutionWidth";
const HEIGHT: &str = "Video/videoResolutionHeight";
pub(super) const CODEC: &str = "Video/videoCodecType";
const FPS: &str = "Video/maxFrameRate";
const GOP: &str = "Video/GovLength";

#[derive(Clone)]
pub enum Limits {
    Range { min: u32, max: u32, step: u32 },
    Options(Vec<String>),
}

impl Limits {
    pub fn accepts(&self, text: &str) -> bool {
        match self {
            Self::Options(options) => options.iter().any(|s| s == text),
            Self::Range { min, max, step } => {
                integer(text).is_some_and(|n| (*min..=*max).contains(&n) && (n - min) % step == 0)
            }
        }
    }
}

#[derive(Clone)]
pub struct Field {
    key: &'static str,
    pub label: &'static str,
    pub limits: Limits,
    current: String,
}

impl Field {
    pub(super) fn key(&self) -> &'static str {
        self.key
    }

    pub fn current(&self) -> &str {
        &self.current
    }

    pub fn codec(&self) -> bool {
        self.key == CODEC
    }

    pub fn frame_rate(&self) -> bool {
        self.key == FPS
    }

    /// Keep the reported number as the unchanged draft. A widget whose
    /// range excludes that number must wait for an explicit replacement.
    pub fn replacement_only(&self) -> bool {
        !self.limits.accepts(self.current())
    }

    pub fn display(&self, text: &str) -> String {
        match text {
            "true" | "open" => "On".into(),
            "false" | "close" => "Off".into(),
            "1" if self.key == "enabled" => "On".into(),
            "0" if self.key == "enabled" => "Off".into(),
            _ if self.key == WIDTH => text.replace('x', " × "),
            _ if self.key == FPS => integer(text)
                .map(|n| format!("{} fps", f64::from(n) / 100.))
                .unwrap_or_default(),
            _ => text.to_owned(),
        }
    }

    // Compare device values, irrespective of which controls the returned
    // capabilities would permit us to edit next.
    pub(super) fn reported(&self, root: Node<'_, '_>, expected: &str) -> bool {
        let decimal = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let matches = |key, value: &str| {
            scalar(root, key).is_some_and(|actual| {
                actual == value
                    || (decimal(value)
                        && decimal(actual)
                        && actual.trim_start_matches('0') == value.trim_start_matches('0'))
            })
        };
        match self.key {
            "enabled" | CODEC => {
                scalar(root, self.key).is_some_and(|actual| equivalent(self.key, actual, expected))
            }
            WIDTH => expected
                .split_once('x')
                .is_some_and(|(w, h)| matches(WIDTH, w) && matches(HEIGHT, h)),
            _ => matches(self.key, expected),
        }
    }

    pub(super) fn patch(
        &self,
        text: &str,
        patch: &mut impl FnMut(&str, &str) -> Result<()>,
    ) -> Result<()> {
        if !self.limits.accepts(text) {
            return Err(INVALID);
        }
        if self.key == WIDTH {
            let (w, h) = text.split_once('x').ok_or(INVALID)?;
            patch(WIDTH, w)?;
            patch(HEIGHT, h)
        } else {
            patch(self.key, text)
        }
    }
}

// These are the only aliases accepted during readback and discovery.
// A draft must still select an exact literal from the advertised list.
fn equivalent(key: &str, actual: &str, expected: &str) -> bool {
    if actual == expected {
        return true;
    }
    match key {
        "enabled" => {
            motion_enabled(expected).is_some_and(|wanted| motion_enabled(actual) == Some(wanted))
        }
        CODEC => codec_name(expected).is_some_and(|wanted| codec_name(actual) == Some(wanted)),
        _ => false,
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Level(u32, u32),
    Choice(&'static [&'static str]),
    Shutter,
    Resolution,
}

use Kind::*;

const PERCENT: Kind = Level(0, 100);
const SWITCH: Kind = Choice(&["true", "false"]);
const AUTO: Kind = Choice(&["auto", "manual"]);
type Spec = (&'static str, &'static str, Kind);
const IMAGE: &[Spec] = &[
    ("Color/brightnessLevel", "Brightness", PERCENT),
    ("Color/contrastLevel", "Contrast", PERCENT),
    ("Color/saturationLevel", "Saturation", PERCENT),
    ("Sharpness/SharpnessLevel", "Sharpness", PERCENT),
    ("Exposure/ExposureType", "Exposure", AUTO),
    ("Shutter/ShutterLevel", "Shutter · seconds", Shutter),
    ("Gain/GainLevel", "Gain", PERCENT),
    (
        "IrcutFilter/IrcutFilterType",
        "Day / night",
        Choice(&["day", "night", "auto"]),
    ),
    (
        "IrcutFilter/nightToDayFilterLevel",
        "Day switch level",
        Level(0, 10),
    ),
    (
        "IrcutFilter/nightToDayFilterTime",
        "Day delay · s",
        Level(0, 600),
    ),
    (
        "IrcutFilter/dayToNightFilterLevel",
        "Night switch level",
        Level(0, 10),
    ),
    (
        "IrcutFilter/dayToNightFilterTime",
        "Night delay · s",
        Level(0, 600),
    ),
    ("Exposure/OverexposeSuppress/enabled", "Smart IR", SWITCH),
    ("Exposure/OverexposeSuppress/Type", "Smart IR mode", AUTO),
    (
        "Exposure/OverexposeSuppress/DistanceLevel",
        "IR distance",
        PERCENT,
    ),
    (
        "WDR/mode",
        "Dynamic range",
        Choice(&["open", "close", "auto"]),
    ),
    ("WDR/WDRLevel", "WDR strength", PERCENT),
    (
        "WhiteBalance/WhiteBalanceStyle",
        "White balance",
        Choice(&[
            "auto",
            "auto1",
            "auto2",
            "manual",
            "locked",
            "daylightLamp",
            "incandescentlight",
            "warmlight",
            "naturallight",
        ]),
    ),
    ("WhiteBalance/WhiteBalanceRed", "Red balance", PERCENT),
    ("WhiteBalance/WhiteBalanceBlue", "Blue balance", PERCENT),
    (
        "NoiseReduce/mode",
        "Noise reduction",
        Choice(&["close", "general", "advanced"]),
    ),
    (
        "NoiseReduce/GeneralMode/generalLevel",
        "Noise reduction level",
        PERCENT,
    ),
];
const VIDEO: &[Spec] = &[
    (WIDTH, "Resolution", Resolution),
    (
        CODEC,
        "Encoding",
        Choice(&["H.264", "H.265", "H264", "H265"]),
    ),
    (FPS, "Frame rate", Level(1, 24000)),
    (
        "Video/videoQualityControlType",
        "Rate control",
        Choice(&["CBR", "VBR"]),
    ),
    ("Video/constantBitRate", "CBR · kb/s", Level(1, 500000)),
    ("Video/vbrUpperCap", "VBR limit · kb/s", Level(1, 500000)),
    ("Video/fixedQuality", "Quality", PERCENT),
    (GOP, "Keyframe interval", Level(1, 4096)),
];
const MOTION: &[Spec] = &[
    (
        "enabled",
        "Motion detection",
        Choice(&["true", "false", "0", "1"]),
    ),
    (
        "MotionDetectionLayout/sensitivityLevel",
        "Sensitivity",
        PERCENT,
    ),
    ("enableHighlight", "Highlight motion", SWITCH),
];

fn integer(text: &str) -> Option<u32> {
    let n = text.parse::<u32>().ok()?;
    (n.to_string() == text).then_some(n)
}

impl Kind {
    fn valid_option(self, text: &str) -> bool {
        match self {
            Level(min, max) => integer(text).is_some_and(|n| (min..=max).contains(&n)),
            Choice(values) => values.iter().any(|v| v.eq_ignore_ascii_case(text)),
            Shutter => text
                .split_once('/')
                .is_some_and(|(a, b)| a == "1" && Level(1, 1_000_000).valid_option(b)),
            Resolution => false,
        }
    }

    fn limits(self, node: Node<'_, '_>) -> Option<Limits> {
        if let Some(opts) = node.attribute("opt") {
            let values = options(opts)?
                .into_iter()
                .filter(|v| self.valid_option(v))
                .map(str::to_owned)
                .collect();
            return Some(Limits::Options(values));
        }
        let Level(low, high) = self else { return None };
        let min = integer(node.attribute("min")?)?;
        let max = integer(node.attribute("max")?)?;
        let step = integer(node.attribute("step").unwrap_or("1"))?;
        (min >= low && max <= high && min < max && step > 0 && step <= max - min)
            // GTK can snap to the raw upper bound even when off-step.
            .then(|| Limits::Range {
                min,
                max: min + ((max - min) / step) * step,
                step,
            })
    }
}

fn options(text: &str) -> Option<Vec<&str>> {
    const MAX: usize = 128;
    let values = text
        .split(',')
        .take(MAX + 1)
        .map(str::trim)
        .collect::<Vec<_>>();
    (values.len() <= MAX).then_some(values)
}

fn editable<'a>(root: Node<'a, '_>, key: &str) -> Option<&'a str> {
    root.document().input_text().get(patch_range(root, key)?)
}

fn resolution(root: Node<'_, '_>, caps: Node<'_, '_>) -> Option<(String, Limits)> {
    // The two lists are parallel. Offering their Cartesian product would
    // expose resolutions that the device never advertised.
    let widths = options(at(caps, WIDTH)?.attribute("opt")?)?;
    let heights = options(at(caps, HEIGHT)?.attribute("opt")?)?;
    if widths.len() != heights.len() || at(caps, "Video/videoDiffResolutionList").is_some() {
        return None;
    }
    let pairs = widths
        .into_iter()
        .zip(heights)
        .filter(|(w, h)| Level(1, 16384).valid_option(w) && Level(1, 16384).valid_option(h))
        .map(|(w, h)| format!("{w}x{h}"))
        .collect();
    Some((
        format!("{}x{}", editable(root, WIDTH)?, editable(root, HEIGHT)?),
        Limits::Options(pairs),
    ))
}

fn specs(section: Section) -> &'static [Spec] {
    match section {
        Section::Image => IMAGE,
        Section::Video => VIDEO,
        Section::Motion => MOTION,
    }
}

// Show only recognized, bounded values from the settings document.
// These are labels, never additional options or writable fields.
pub(super) fn readings(
    section: Section,
    root: Node<'_, '_>,
    fields: &[Field],
) -> Vec<(&'static str, String)> {
    let number = |key| {
        scalar(root, key)
            .filter(|text| text.bytes().all(|b| b.is_ascii_digit()))?
            .parse::<u64>()
            .ok()
    };
    specs(section)
        .iter()
        .filter(|(key, _, _)| !fields.iter().any(|field| field.key == *key))
        .filter_map(|&(key, label, kind)| {
            let value = scalar(root, key)?;
            let shown = match key {
                WIDTH => format!("{} × {}", number(WIDTH)?, number(HEIGHT)?),
                CODEC => match codec_name(value) {
                    Some("h264") => "H.264".into(),
                    Some("h265") => "H.265".into(),
                    _ => "Unsupported".into(),
                },
                "enabled" => if motion_enabled(value)? { "On" } else { "Off" }.into(),
                FPS => {
                    let n = number(FPS)?;
                    let fps = format!("{}.{:02}", n / 100, n % 100);
                    format!("{} fps", fps.trim_end_matches('0').trim_end_matches('.'))
                }
                _ if matches!(kind, Level(..)) => number(key)?.to_string(),
                _ if kind.valid_option(value) => match value {
                    "true" | "open" => "On".into(),
                    "false" | "close" => "Off".into(),
                    _ => value.to_owned(),
                },
                _ => return None,
            };
            Some((label, shown))
        })
        .collect()
}

pub(super) fn discover(section: Section, root: Node<'_, '_>, caps: Node<'_, '_>) -> Vec<Field> {
    specs(section)
        .iter()
        .filter_map(|&(key, label, kind)| {
            let (current, limits) = if matches!(kind, Resolution) {
                resolution(root, caps)?
            } else {
                (
                    editable(root, key)?.to_owned(),
                    kind.limits(at(caps, key)?)?,
                )
            };
            // A firmware reset can leave the GOP outside the advertised
            // choices. Allow replacing a literal decimal, never adding the
            // reported number to the device's permitted outgoing values.
            let repair = key == GOP
                && current.len() <= 20
                && current.bytes().all(|b| b.is_ascii_digit())
                && current.parse::<u64>().is_ok()
                && !matches!(&limits, Limits::Options(options) if options.is_empty());
            let current = if limits.accepts(&current) || repair {
                current
            } else {
                let Limits::Options(options) = &limits else {
                    return None;
                };
                options
                    .iter()
                    .find(|value| equivalent(key, &current, value))?
                    .clone()
            };
            Some(Field {
                key,
                label,
                limits,
                current,
            })
        })
        .collect()
}

// Check the effective pair even when only one field is editable. Frame
// rates use hundredths of fps. splitmuxsink can need the next complete
// GOP to close its first fragment, so allow two intervals before the
// recorder's 60s MUX_TIMEOUT. Warn above its 10s segment target.
pub(super) fn timing(root: Node<'_, '_>) -> Result<Option<&'static str>> {
    // Firmware can report zero-padded numbers and values outside the
    // advertised edit range. Keep the outgoing integer parser strict.
    let read = |key: &str| -> Result<Option<u128>> {
        let Some(value) =
            scalar(root, key).filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        else {
            return Ok(None);
        };
        let n = value
            .parse::<u64>()
            .map_err(|_| "Camera timing exceeds the supported numeric range.")?;
        Ok((n > 0).then_some(u128::from(n)))
    };
    let (Some(rate), Some(frames)) = (read(FPS)?, read(GOP)?) else {
        return Ok(Some("The camera omitted timing details. Check the keyframe interval and verify a new recording."));
    };
    if frames * 100 * 2 >= rate * 60 {
        return Err(
            "Keep keyframes under 30 seconds apart. Lower the interval or raise the frame rate.",
        );
    }
    Ok((frames * 100 > rate * 10).then_some(
        "Keyframes are over 10 seconds apart. Recording may be delayed. Verify a new clip.",
    ))
}

pub(super) fn changes_timing(fields: &[Field], values: &[String]) -> bool {
    fields
        .iter()
        .zip(values)
        .any(|(f, new)| matches!(f.key(), FPS | GOP) && f.current() != new)
}
