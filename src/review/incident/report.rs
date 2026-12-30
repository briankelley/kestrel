//! Only validated camera IDs, generated local names, timestamps, summaries
//! and checksums belong in the portable bundle. No private paths or URLs.
use super::super::write_error;
use super::{filename, reel, utc, Control, Result, Selection, Spec, Stage, WRITE};
use serde::Serialize;
use std::{io::Write, ops::Range};

#[derive(Serialize)]
struct Span {
    start_unix: f64,
    end_unix: f64,
    start_utc: String,
    end_utc: String,
}

impl Span {
    // Imported clips may extend past the calendar's limits even when
    // their requested excerpts and every point in the window are valid.
    fn recorded(start: f64, end: f64) -> Self {
        let display = |time| utc(time).unwrap_or_else(|_| "Unavailable".to_owned());
        Self {
            start_unix: start,
            end_unix: end,
            start_utc: display(start),
            end_utc: display(end),
        }
    }

    fn new(range: &Range<f64>) -> Result<Self> {
        Ok(Self {
            start_unix: range.start,
            end_unix: range.end,
            start_utc: utc(range.start)?,
            end_utc: utc(range.end)?,
        })
    }
}

#[derive(Serialize)]
struct Camera<'a> {
    id: &'a str,
    coverage: Vec<Span>,
    gaps: Vec<Span>,
}

#[derive(Serialize)]
struct Original<'a> {
    camera: &'a str,
    file: String,
    bytes: u64,
    sha256: &'a str,
    recorded: Span,
    excerpt: Option<Span>,
}

#[derive(Serialize)]
struct Manifest<'a> {
    format: &'static str,
    source: &'static str,
    window: Span,
    policy: &'static str,
    cameras: Vec<Camera<'a>>,
    clips: Vec<Original<'a>>,
    playback_order: Vec<usize>,
    compilation: Option<&'a reel::Video>,
    compilation_unavailable: Option<&'static str>,
}

fn manifest<'a>(
    spec: &'a Spec,
    selection: &'a Selection,
    video: &'a reel::Presentation,
    control: &Control,
) -> Result<Manifest<'a>> {
    let mut cameras = Vec::new();
    for (index, spans) in selection.coverage.iter().enumerate() {
        let mut coverage = Vec::with_capacity(spans.len());
        let mut gaps = vec![];
        let mut point = spec.window.start;
        for span in spans {
            control.check()?;
            if span.start > point {
                gaps.push(Span::new(&(point..span.start))?);
            }
            coverage.push(Span::new(span)?);
            point = span.end;
        }
        if point < spec.window.end {
            gaps.push(Span::new(&(point..spec.window.end))?);
        }
        cameras.push(Camera {
            id: &spec.selected[index].id,
            coverage,
            gaps,
        });
    }
    let mut clips = Vec::with_capacity(selection.parts.len());
    for (i, p) in selection.parts.iter().enumerate() {
        control.check()?;
        clips.push(Original {
            camera: &spec.selected[p.camera].id,
            file: filename(i),
            bytes: p.clip.metadata().len(),
            sha256: &p.digest,
            recorded: Span::recorded(p.clip.start, p.clip.end),
            excerpt: p.play.as_ref().map(Span::new).transpose()?,
        });
    }
    let playback_order = selection.chapters().into_iter().map(|c| c.index).collect();
    Ok(Manifest {
        format: "Kestrel incident 1",
        source: if spec.source.native() {
            "Kestrel"
        } else {
            "Imported archive"
        },
        window: Span::new(&spec.window)?,
        policy: concat!(
            "Half-open ranges in UTC. Coverage uses available indexed clip times, ",
            "not individual frame timestamps. Complete originals may extend beyond ",
            "the requested window. For dates outside the UTC calendar range, ",
            "use the recorded Unix timestamps. Playback order uses zero-based ",
            "clip indices and skips duplicated coverage within each camera. ",
            "SHA-256 hashes describe the exported files."
        ),
        cameras,
        clips,
        playback_order,
        compilation: video.video.as_ref(),
        compilation_unavailable: video.unavailable,
    })
}

fn write_parts(
    stage: &mut Stage,
    name: &str,
    parts: &[&[u8]],
    control: &Control,
    reserve: u64,
) -> Result<()> {
    let mut target = stage.create(name)?;
    let mut left = parts.iter().map(|p| p.len() as u64).sum::<u64>();
    for part in parts {
        for block in part.chunks(256 << 10) {
            control.check()?;
            control.space(&target.file, left, 1, reserve)?;
            control.check()?;
            target.write_all(block).map_err(write_error)?;
            left -= block.len() as u64;
        }
    }
    target.file.sync_all().map_err(write_error)?;
    let prefix = target.prefix.borrow();
    stage.seal_media(name, &target.file, prefix.bytes, &prefix.digest(), control)
}

pub(super) fn write(
    stage: &mut Stage,
    spec: &Spec,
    selection: &Selection,
    video: &reel::Presentation,
    control: &Control,
    reserve: u64,
) -> Result<()> {
    let data = manifest(spec, selection, video, control)?;
    let bytes = serde_json::to_vec_pretty(&data).map_err(|_| WRITE)?;
    write_parts(stage, "manifest.json", &[&bytes, b"\n"], control, reserve)?;
    // The HTML must work from file:// without fetching a local JSON file.
    // Encode '<' even if future manifest fields allow arbitrary text.
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| WRITE)?
        .replace('<', "\\u003c");
    let (prefix, suffix) = include_str!("player.html")
        .split_once("<!--KestrelManifest-->")
        .ok_or(WRITE)?;
    write_parts(
        stage,
        "index.html",
        &[prefix.as_bytes(), text.as_bytes(), suffix.as_bytes()],
        control,
        reserve,
    )
}
