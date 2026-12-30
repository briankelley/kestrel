//! On-demand camera surveys and explicit native controls for configured devices.
use super::{Camera, Motion, Survey, CONTROLS};
use roxmltree::{Document, Node, ParsingOptions};
use std::{
    net::Ipv4Addr,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

pub mod controls;
#[cfg(test)]
mod tests;
mod transport;

type Result<T> = std::result::Result<T, &'static str>;
const INVALID: &str = "The camera returned an unsupported survey.";
const MISMATCH: &str = "The camera returned details for a different channel.";

/// No userinfo, DNS, stream port, path or query is forwarded to the browser.
pub fn portal(camera: &Camera) -> Option<String> {
    let (scheme, address) = camera.url.split_once("://")?;
    let scheme = match scheme {
        "rtsp" => "http",
        "rtsps" => "https",
        _ => return None,
    };
    let authority = address.split(['/', '?', '#']).next()?;
    let (host, port) = authority.split_once(':').unwrap_or((authority, "554"));
    let ip = host.parse::<Ipv4Addr>().ok()?;
    (ip.is_private() && port.parse::<u16>().ok()? != 0).then(|| format!("{scheme}://{ip}/"))
}

fn channel(camera: &Camera) -> Option<u16> {
    let (_, address) = camera.url.split_once("://")?;
    let (_, path) = address.split(['?', '#']).next()?.split_once('/')?;
    let path = path.trim_end_matches('/').to_ascii_lowercase();
    let path = path.strip_prefix("isapi/").unwrap_or(&path);
    let raw = path.strip_prefix("streaming/channels/")?;
    let id = raw.parse::<u16>().ok()?;
    (id >= 101 && id % 100 > 0 && raw == id.to_string()).then_some(id)
}

/// A browser link may use HTTP. A survey sends the stream login and
/// always targets HTTPS, including when the video itself uses RTSP.
pub fn survey_origin(camera: &Camera) -> Option<String> {
    channel(camera)?;
    Some(portal(camera)?.replacen("http://", "https://", 1))
}

pub fn supported(camera: &Camera) -> bool {
    survey_origin(camera).is_some()
}

pub struct Reading {
    pub survey: Survey,
    /// Measured values stay in this view. Disk snapshots keep the original format.
    pub levels: Vec<(&'static str, u8)>,
    pub state: SaveState,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum SaveState {
    Partial,
    NotSaved,
    /// The current readable snapshot, if any. Durability is unknown.
    Unconfirmed(Option<Survey>),
    Saved,
}

/// Perform all I/O on a worker. Reuse only the configured stream login.
pub fn refresh(config: &Path, camera: &Camera, user: &str, password: &str) -> Result<Reading> {
    let origin = survey_origin(camera).ok_or(INVALID)?;
    let channel = channel(camera).ok_or(INVALID)?;
    let reading = survey(channel, |path| {
        transport::get(&format!("{origin}ISAPI/{path}"), user, password)
    })?;
    Ok(save_complete(
        reading,
        &super::state_dir(),
        super::binding(config, camera),
        super::finish_save,
    ))
}

fn save_complete(
    mut reading: Reading,
    state: &Path,
    binding: String,
    finish: impl FnOnce(&Path, &std::fs::File) -> anyhow::Result<()>,
) -> Reading {
    // A partial response can still be inspected, but should never erase
    // a previously saved grid or set of controls.
    if reading.survey.motion.is_some() && !reading.survey.image.is_empty() {
        reading.state = match super::publish(state, binding.clone(), reading.survey.clone(), finish)
        {
            Ok(super::Publication::Confirmed) => SaveState::Saved,
            Err(_) => SaveState::NotSaved,
            Ok(super::Publication::Unconfirmed(_)) => {
                // Reopen through the active directory with the same checks as
                // a fresh panel visit. Never infer persistence from a rename.
                SaveState::Unconfirmed(super::load_at(state, &binding).ok().flatten())
            }
        };
    }
    reading
}

fn xml<'a>(input: &'a str, name: &str) -> Result<Document<'a>> {
    let doc = Document::parse_with_options(
        input,
        ParsingOptions {
            allow_dtd: false,
            nodes_limit: 4096,
            entity_resolver: None,
        },
    )
    .map_err(|_| INVALID)?;
    if doc.root_element().tag_name().name() != name {
        return Err(INVALID);
    }
    Ok(doc)
}

fn child<'a, 'i>(root: Node<'a, 'i>, key: &str) -> Option<Node<'a, 'i>> {
    let mut matches = root.children().filter(|n| n.tag_name().name() == key);
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn value<'a>(root: Node<'a, '_>, key: &str) -> Option<&'a str> {
    let node = child(root, key)?;
    if node.children().count() != 1 {
        return None;
    }
    node.text().map(str::trim)
}

fn number(root: Node<'_, '_>, key: &str) -> Result<u16> {
    value(root, key).and_then(|v| v.parse().ok()).ok_or(INVALID)
}

fn motion_enabled(text: &str) -> Option<bool> {
    match text {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

fn grid(input: &str) -> Option<Motion> {
    let doc = xml(input, "MotionDetection").ok()?;
    let root = doc.root_element();
    let enabled = motion_enabled(value(root, "enabled")?)?;
    // Older ISAPI devices nest the grid in MotionDetectionLayout.
    let area = root
        .descendants()
        .find(|e| child(*e, "rowGranularity").is_some())?;
    let sensitivity = root
        .descendants()
        .find_map(|n| value(n, "sensitivityLevel"));
    let motion = Motion {
        enabled,
        columns: number(area, "columnGranularity").ok()?,
        rows: number(area, "rowGranularity").ok()?,
        sensitivity: sensitivity.map(str::parse).transpose().ok()?,
    };
    motion.valid().then_some(motion)
}

fn codec_name(value: &str) -> Option<&'static str> {
    match value.to_ascii_uppercase().as_str() {
        "H.264" | "H264" => Some("h264"),
        "H.265" | "H265" => Some("h265"),
        _ => None,
    }
}

fn survey(id: u16, mut get: impl FnMut(&str) -> Result<Option<String>>) -> Result<Reading> {
    let observed_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| INVALID)?
        .as_secs() as i64;
    let device = get("System/deviceInfo")?.ok_or("ISAPI device information is unavailable.")?;
    let device = xml(&device, "DeviceInfo")?;
    let device = device.root_element();
    let stream = get(&format!("Streaming/channels/{id}"))?
        .ok_or("The camera did not report this stream.")?;
    let stream = xml(&stream, "StreamingChannel")?;
    let stream = stream.root_element();
    if number(stream, "id")? != id {
        return Err(MISMATCH);
    }
    let video = child(stream, "Video").ok_or(INVALID)?;
    let codec = value(video, "videoCodecType")
        .and_then(codec_name)
        .ok_or(INVALID)?;
    let input = id / 100;
    if video
        .children()
        .any(|n| n.tag_name().name() == "videoInputChannelID")
        && number(video, "videoInputChannelID")? != input
    {
        return Err(MISMATCH);
    }
    let mut snapshot = Survey {
        observed_at,
        model: value(device, "model").ok_or(INVALID)?.to_owned(),
        firmware: value(device, "firmwareVersion").ok_or(INVALID)?.to_owned(),
        width: number(video, "videoResolutionWidth")?,
        height: number(video, "videoResolutionHeight")?,
        codec: codec.into(),
        motion: None,
        image: Vec::new(),
    };
    snapshot.validate().map_err(|_| INVALID)?;
    snapshot.motion = get(&format!(
        "System/Video/inputs/channels/{input}/motionDetection"
    ))?
    .as_deref()
    .and_then(grid);
    let mut levels = Vec::new();
    if let Some(text) = get(&format!("Image/channels/{input}"))? {
        let doc = xml(&text, "ImageChannel")?;
        let root = doc.root_element();
        if number(root, "id")? != input {
            return Err(MISMATCH);
        }
        for &key in CONTROLS {
            if root
                .children()
                .any(|n| n.tag_name().name().eq_ignore_ascii_case(key))
            {
                snapshot.image.push(key.to_owned());
            }
        }
        for (group, key, label) in [
            ("Color", "brightnessLevel", "Brightness"),
            ("Color", "contrastLevel", "Contrast"),
            ("Color", "saturationLevel", "Saturation"),
            ("Sharpness", "SharpnessLevel", "Sharpness"),
        ] {
            let Some(group) = child(root, group) else {
                continue;
            };
            let Some(field) = group
                .children()
                .find(|n| n.tag_name().name().eq_ignore_ascii_case(key))
            else {
                continue;
            };
            if let Ok(level @ 0..=100) = number(group, field.tag_name().name()) {
                levels.push((label, level as u8));
            }
        }
    }
    snapshot.validate().map_err(|_| INVALID)?;
    Ok(Reading {
        survey: snapshot,
        levels,
        state: SaveState::Partial,
    })
}
