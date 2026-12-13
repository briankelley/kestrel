//! The final splitmuxsink notification can report the last frame's start.
//! Read the movie duration written by mp4mux, skipping the encoded video.
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

fn find(file: &mut File, end: u64, kind: &[u8; 4]) -> Option<u64> {
    for _ in 0..64 {
        let start = file.stream_position().ok()?;
        if end.checked_sub(start)? < 8 {
            return None;
        }
        let mut header = [0u8; 8];
        file.read_exact(&mut header).ok()?;
        let size = match u32::from_be_bytes(header[..4].try_into().ok()?) {
            0 => end - start,
            1 => {
                let mut large = [0; 8];
                file.read_exact(&mut large).ok()?;
                u64::from_be_bytes(large)
            }
            size => size.into(),
        };
        let next = start.checked_add(size)?;
        if next > end || next < file.stream_position().ok()? {
            return None;
        }
        if &header[4..] == kind {
            return Some(next);
        }
        file.seek(SeekFrom::Start(next)).ok()?;
    }
    None
}

pub(super) fn movie_seconds(path: &Path) -> Option<f64> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let movie = find(&mut file, len, b"moov")?;
    let header = find(&mut file, movie, b"mvhd")?;
    if header.checked_sub(file.stream_position().ok()?)? < 32 {
        return None;
    }
    let mut data = [0; 32];
    file.read_exact(&mut data).ok()?;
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
