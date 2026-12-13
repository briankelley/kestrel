//! The final splitmuxsink notification can report the last frame's start.
//! Read the movie duration written by mp4mux, skipping the encoded video.
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

fn find(file: &mut File, end: u64, kind: &[u8; 4]) -> io::Result<Option<u64>> {
    for _ in 0..64 {
        let start = file.stream_position()?;
        let left = end.saturating_sub(start);
        if left < 8 {
            return Ok(None);
        }
        let mut header = [0u8; 8];
        file.read_exact(&mut header)?;
        let size = match u32::from_be_bytes(header[..4].try_into().unwrap()) {
            0 => left,
            1 if left < 16 => return Ok(None),
            1 => {
                let mut large = [0; 8];
                file.read_exact(&mut large)?;
                u64::from_be_bytes(large)
            }
            size => size.into(),
        };
        if size > left || size < file.stream_position()? - start {
            return Ok(None);
        }
        let next = start + size;
        if &header[4..] == kind {
            return Ok(Some(next));
        }
        file.seek(SeekFrom::Start(next))?;
    }
    Ok(None)
}

// This file is shared with the web playback converter. It declines conversion
// on either missing metadata or I/O failure, while the recorder distinguishes them.
#[allow(dead_code)]
pub(super) fn movie_seconds(path: &Path) -> Option<f64> {
    read_seconds(path).ok().flatten()
}

pub(super) fn read_seconds(path: &Path) -> io::Result<Option<f64>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let Some(movie) = find(&mut file, len, b"moov")? else {
        return Ok(None);
    };
    let Some(header) = find(&mut file, movie, b"mvhd")? else {
        return Ok(None);
    };
    if header.saturating_sub(file.stream_position()?) < 32 {
        return Ok(None);
    }
    let mut data = [0; 32];
    file.read_exact(&mut data)?;
    Ok(seconds(&data))
}

fn seconds(data: &[u8; 32]) -> Option<f64> {
    let (scale, duration) = match data[0] {
        0 => (
            &data[12..16],
            u32::from_be_bytes(data[16..20].try_into().ok()?) as u64,
        ),
        1 => (
            &data[20..24],
            u64::from_be_bytes(data[24..32].try_into().ok()?),
        ),
        _ => return None,
    };
    let seconds = duration as f64 / u32::from_be_bytes(scale.try_into().ok()?) as f64;
    (seconds > 0. && seconds < 3600.).then_some(seconds)
}
