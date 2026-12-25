//! Bounded MP4 metadata reads for recording and playback.
use std::{fs::File, io, ops::Range, os::unix::fs::FileExt, time::Duration};

// Scan only direct children, skipping their contents (including encoded video).
fn find(file: &File, mut region: Range<u64>, kind: &[u8; 4]) -> io::Result<Option<Range<u64>>> {
    for _ in 0..64 {
        let left = region.end - region.start;
        if left < 8 {
            return Ok(None);
        }
        let mut header = [0u8; 8];
        file.read_exact_at(&mut header, region.start)?;
        let (size, skip) = match u32::from_be_bytes(header[..4].try_into().unwrap()) {
            // A zero-sized box runs to EOF, even when nested.
            0 if region.end != file.metadata()?.len() => return Ok(None),
            0 => (left, 8),
            1 if left < 16 => return Ok(None),
            1 => {
                let mut large = [0; 8];
                file.read_exact_at(&mut large, region.start + 8)?;
                (u64::from_be_bytes(large), 16)
            }
            size => (size.into(), 8),
        };
        if size > left || size < skip {
            return Ok(None);
        }
        if &header[4..] == kind {
            return Ok(Some(region.start + skip..region.start + size));
        }
        region.start += size;
    }
    Ok(None)
}

/// Read the movie duration without moving the caller's file position.
/// Missing or invalid metadata yields `None`. A storage error remains an
/// error so the recorder can distinguish it from a timestamp fallback.
pub fn duration(file: &File) -> io::Result<Option<Duration>> {
    let mut region = 0..file.metadata()?.len();
    for kind in [b"moov", b"mvhd"] {
        let Some(payload) = find(file, region, kind)? else {
            return Ok(None);
        };
        region = payload;
    }
    if region.end - region.start < 32 {
        return Ok(None);
    }
    let mut data = [0; 32];
    file.read_exact_at(&mut data, region.start)?;
    // FullBox fields, rate, volume, matrix, predefined words and next track ID
    // are mandatory even when we only consume the leading timestamp fields.
    let minimum = match data[0] {
        0 => 100,
        1 => 112,
        _ => return Ok(None),
    };
    if region.end - region.start < minimum {
        return Ok(None);
    }
    Ok(movie_duration(&data))
}

fn movie_duration(data: &[u8; 32]) -> Option<Duration> {
    let (scale, duration, unknown) = match data[0] {
        0 => (
            &data[12..16],
            u64::from(u32::from_be_bytes(data[16..20].try_into().ok()?)),
            u64::from(u32::MAX),
        ),
        1 => (
            &data[20..24],
            u64::from_be_bytes(data[24..32].try_into().ok()?),
            u64::MAX,
        ),
        _ => return None,
    };
    // Round the rational movie time once, to the nearest running-time
    // nanosecond. Avoid converting through floating point for selection.
    let scale = u128::from(u32::from_be_bytes(scale.try_into().ok()?));
    // All duration bits set means unknown, even at a timescale where
    // the sentinel would otherwise look like a short, valid movie.
    if scale == 0 || duration == unknown {
        return None;
    }
    let ns = (u128::from(duration) * 1_000_000_000 + scale / 2) / scale;
    (0 < ns && ns < 3_600_000_000_000).then(|| Duration::from_nanos(ns as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};

    fn inspect(bytes: &[u8]) -> io::Result<Option<Duration>> {
        let mut file = tempfile::tempfile()?;
        file.write_all(bytes)?;
        let result = duration(&file)?;
        assert_eq!(file.stream_position()?, bytes.len() as u64);
        file.seek(SeekFrom::Start(8))?;
        assert_eq!(duration(&file)?, result);
        assert_eq!(file.stream_position()?, 8);
        Ok(result)
    }

    fn movie() -> [u8; 116] {
        let mut data = [0; 116];
        data[..16].copy_from_slice(b"\0\0\0\x74moov\0\0\0\x6cmvhd");
        data[28..32].copy_from_slice(&3u32.to_be_bytes());
        data[32..36].copy_from_slice(&2u32.to_be_bytes());
        data
    }

    #[test]
    fn position_independent_reads_skip_media_and_round_both_header_versions() -> io::Result<()> {
        // An apparent movie header inside the video must be skipped even
        // when the file position coincides with it.
        let mut data = b"\0\0\0\x7cmdat".to_vec();
        data.extend(movie());
        data.extend(b"\0\0\0\x01moov");
        data.extend(136u64.to_be_bytes());
        data.extend(b"\0\0\0\x78mvhd");
        let mut v1 = [0u8; 112];
        v1[0] = 1;
        v1[20..24].copy_from_slice(&30_000_000u32.to_be_bytes());
        v1[24..32].copy_from_slice(&6_000_000_001u64.to_be_bytes());
        data.extend(v1);
        assert_eq!(inspect(&data)?, Some(Duration::from_nanos(200_000_000_033)));
        assert_eq!(inspect(&movie())?, Some(Duration::from_nanos(666_666_667)));
        Ok(())
    }

    #[test]
    fn boxes_respect_the_parent_boundary_and_scan_budget() -> io::Result<()> {
        let mut data = b"\0\0\0\x08free".repeat(63);
        data.extend(movie());
        assert!(inspect(&data)?.is_some());
        data.splice(..0, *b"\0\0\0\x08free");
        assert_eq!(inspect(&data)?, None);
        let mut to_end = movie().to_vec();
        to_end[8..12].fill(0);
        assert!(inspect(&to_end)?.is_some());
        to_end.extend(b"\0\0\0\x08free");
        assert_eq!(inspect(&to_end)?, None);
        let mut truncated = movie();
        truncated[3] = 48;
        truncated[11] = 40;
        assert_eq!(inspect(&truncated[..48])?, None);
        let mut bad = movie();
        bad[3] -= 1; // Child extends past moov but remains inside the file.
        assert_eq!(inspect(&bad)?, None);
        assert_eq!(inspect(&movie()[..47])?, None);
        assert_eq!(inspect(b"\0\0\0\x01moov")?, None);
        bad[3] = 1;
        bad[8..16].fill(255);
        assert_eq!(inspect(&bad)?, None);
        Ok(())
    }

    #[test]
    fn unknown_duration_has_the_width_of_the_movie_header_field() -> io::Result<()> {
        let mut data = movie();
        data[28..32].copy_from_slice(&1_000_000_000u32.to_be_bytes());
        data[32..36].fill(255);
        assert_eq!(inspect(&data)?, None);
        let mut v1 = [0; 32];
        v1[0] = 1;
        v1[20..24].copy_from_slice(&1_000_000_000u32.to_be_bytes());
        v1[24..32].fill(255);
        assert_eq!(movie_duration(&v1), None);
        v1[24..28].fill(0);
        assert_eq!(
            movie_duration(&v1),
            Some(Duration::from_nanos(u64::from(u32::MAX)))
        );
        Ok(())
    }

    #[test]
    fn invalid_movie_times_cannot_supply_a_duration() {
        let mut data = [0u8; 32];
        for (version, scale, ticks) in [(0, 0u32, 1u32), (0, 1, 0), (0, 1, 3600), (2, 1, 1)] {
            data[0] = version;
            data[12..16].copy_from_slice(&scale.to_be_bytes());
            data[16..20].copy_from_slice(&ticks.to_be_bytes());
            assert_eq!(movie_duration(&data), None);
        }
    }
}
