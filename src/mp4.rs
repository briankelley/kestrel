//! Bounded MP4 metadata reads for recording and playback.
use std::{fs::File, io, ops::Range, os::unix::fs::FileExt, time::Duration};

// Advance by a complete child box without reading its contents. Every
// length is checked against the current parent before calculating offsets.
struct BoxHeader {
    kind: [u8; 4],
    payload: Range<u64>,
}

struct Scan<'a> {
    file: &'a File,
    remaining: usize,
}

impl<'a> Scan<'a> {
    fn new(file: &'a File) -> Self {
        // In addition to the per-parent limit, bound the whole walk even
        // when a damaged file contains many tracks full of ignored boxes.
        Self {
            file,
            remaining: 256,
        }
    }

    fn next(&mut self, region: &mut Range<u64>) -> io::Result<Option<BoxHeader>> {
        let left = region.end - region.start;
        if left < 8 || self.remaining == 0 {
            return Ok(None);
        }
        self.remaining -= 1;
        let mut header = [0u8; 8];
        self.file.read_exact_at(&mut header, region.start)?;
        let (size, skip) = match u32::from_be_bytes(header[..4].try_into().unwrap()) {
            // A zero-sized box runs to EOF, even when nested.
            0 if region.end != self.file.metadata()?.len() => return Ok(None),
            0 => (left, 8),
            1 if left < 16 => return Ok(None),
            1 => {
                let mut large = [0; 8];
                self.file.read_exact_at(&mut large, region.start + 8)?;
                (u64::from_be_bytes(large), 16)
            }
            size => (size.into(), 8),
        };
        if size > left || size < skip {
            return Ok(None);
        }
        let payload = region.start + skip..region.start + size;
        region.start += size;
        Ok(Some(BoxHeader {
            kind: header[4..].try_into().unwrap(),
            payload,
        }))
    }

    fn find(&mut self, mut region: Range<u64>, kind: &[u8; 4]) -> io::Result<Option<Range<u64>>> {
        for _ in 0..64 {
            let Some(child) = self.next(&mut region)? else {
                break;
            };
            if &child.kind == kind {
                return Ok(Some(child.payload));
            }
        }
        Ok(None)
    }

    fn description(&mut self, mut region: Range<u64>) -> io::Result<Option<&'static str>> {
        for kind in [b"minf", b"stbl", b"stsd"] {
            let Some(child) = self.find(region, kind)? else {
                return Ok(None);
            };
            region = child;
        }
        if region.end - region.start < 8 {
            return Ok(None);
        }
        let mut header = [0; 8];
        self.file.read_exact_at(&mut header, region.start)?;
        let count = u32::from_be_bytes(header[4..].try_into().unwrap());
        if header[..4] != [0; 4] || !(1..=64).contains(&count) {
            return Ok(None);
        }
        region.start += 8;
        let mut codec = None;
        for _ in 0..count {
            let Some(entry) = self.next(&mut region)? else {
                return Ok(None);
            };
            // A VisualSampleEntry has 78 fixed bytes before codec-specific
            // extensions. Leave configuration and frame checks to the decoder.
            if entry.payload.end - entry.payload.start < 78 {
                return Ok(None);
            }
            let next = match &entry.kind {
                b"avc1" | b"avc3" => "h264",
                b"hvc1" | b"hev1" => "h265",
                _ => return Ok(None),
            };
            if codec.is_some_and(|old| old != next) {
                return Ok(None);
            }
            codec = Some(next);
        }
        if region.start != region.end {
            return Ok(None);
        }
        Ok(codec)
    }
}

/// Read a single video track's sample format without seeking or reading
/// encoded media. With multiple video tracks, physical track order need
/// not match the demuxer's video_0 pad. Leave that choice to the caller.
/// Missing, ambiguous and unsupported metadata yield `None`.
pub fn video_codec(file: &File) -> anyhow::Result<Option<&'static str>> {
    let mut scan = Scan::new(file);
    let Some(mut movie) = scan.find(0..file.metadata()?.len(), b"moov")? else {
        return Ok(None);
    };
    let mut video = None;
    for _ in 0..64 {
        let Some(child) = scan.next(&mut movie)? else {
            break;
        };
        if &child.kind != b"trak" {
            continue;
        }
        let Some(media) = scan.find(child.payload, b"mdia")? else {
            return Ok(None);
        };
        let Some(handler) = scan.find(media.clone(), b"hdlr")? else {
            return Ok(None);
        };
        if handler.end - handler.start < 24 {
            return Ok(None);
        }
        let mut header = [0; 12];
        file.read_exact_at(&mut header, handler.start)?;
        if header[0] != 0 {
            return Ok(None);
        }
        if &header[8..] == b"vide" && video.replace(media).is_some() {
            return Ok(None);
        }
    }
    // A malformed tail or an exhausted scan budget could hide another track.
    let Some(media) = video.filter(|_| movie.is_empty()) else {
        return Ok(None);
    };
    Ok(scan.description(media)?)
}

/// Optional decoder hint for an already verified recording. A failed probe
/// leaves the profile codec as a fallback for a fresh pipeline. This hint
/// cannot establish file identity, duration or decoder compatibility.
pub fn playback_codec(file: &File) -> Option<&'static str> {
    video_codec(file).unwrap_or_default()
}

/// Read the movie duration without moving the caller's file position.
/// Missing or invalid metadata yields `None`. A storage error remains an
/// error so the recorder can distinguish it from a timestamp fallback.
pub fn duration(file: &File) -> io::Result<Option<Duration>> {
    let mut scan = Scan::new(file);
    let mut region = 0..file.metadata()?.len();
    for kind in [b"moov", b"mvhd"] {
        let Some(payload) = scan.find(region, kind)? else {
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

    fn atom(name: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut result = ((8 + payload.len()) as u32).to_be_bytes().to_vec();
        result.extend(name);
        result.extend(payload);
        result
    }

    fn track(handler: &[u8; 4], descriptions: &[&[u8; 4]]) -> Vec<u8> {
        let mut header = [0; 24];
        header[8..12].copy_from_slice(handler);
        let mut entries = vec![0; 4];
        entries.extend((descriptions.len() as u32).to_be_bytes());
        for name in descriptions {
            entries.extend(atom(name, &[0; 78]));
        }
        let mut media = atom(b"hdlr", &header);
        media.extend(atom(b"minf", &atom(b"stbl", &atom(b"stsd", &entries))));
        atom(b"trak", &atom(b"mdia", &media))
    }

    fn codec(bytes: &[u8]) -> anyhow::Result<Option<&'static str>> {
        let mut file = tempfile::tempfile()?;
        file.write_all(bytes)?;
        file.seek(SeekFrom::Start(7))?;
        let result = video_codec(&file)?;
        assert_eq!(file.stream_position()?, 7);
        Ok(result)
    }

    #[test]
    fn codec_skips_media_and_audio_for_a_single_video_track() -> anyhow::Result<()> {
        for (kind, expected) in [
            (b"avc1", "h264"),
            (b"avc3", "h264"),
            (b"hvc1", "h265"),
            (b"hev1", "h265"),
        ] {
            let fake = atom(b"moov", &track(b"vide", &[b"junk"]));
            let mut input = atom(b"mdat", &fake);
            let mut tracks = track(b"soun", &[b"mp4a"]);
            tracks.extend(track(b"vide", &[kind]));
            input.extend(b"\0\0\0\x01moov");
            input.extend((16 + tracks.len() as u64).to_be_bytes());
            input.extend(tracks);
            assert_eq!(codec(&input)?, Some(expected));
        }
        assert_eq!(
            codec(&atom(b"moov", &track(b"vide", &[b"avc1", b"avc3"])))?,
            Some("h264")
        );
        Ok(())
    }

    #[test]
    fn multiple_video_tracks_and_incomplete_movie_walks_are_inconclusive() -> anyhow::Result<()> {
        for extra in [b"hvc1", b"avc1", b"junk"] {
            let mut tracks = track(b"vide", &[b"avc1"]);
            tracks.extend(track(b"vide", &[extra]));
            assert_eq!(codec(&atom(b"moov", &tracks))?, None);
        }
        let mut tracks = track(b"vide", &[b"avc1"]);
        tracks.extend(atom(b"free", &[]).repeat(64));
        tracks.extend(track(b"vide", &[b"hvc1"]));
        assert_eq!(codec(&atom(b"moov", &tracks))?, None);
        let mut malformed = track(b"vide", &[b"hvc1"]);
        malformed.push(0);
        assert_eq!(codec(&atom(b"moov", &malformed))?, None);
        Ok(())
    }

    #[test]
    fn damaged_or_ambiguous_video_descriptions_are_inconclusive() -> anyhow::Result<()> {
        for tracks in [
            track(b"soun", &[b"avc1"]),
            track(b"vide", &[]),
            track(b"vide", &[b"avc1", b"hvc1"]),
            track(b"vide", &[b"avc1"; 65]),
            [track(b"vide", &[b"av01"]), track(b"vide", &[b"avc1"])].concat(),
        ] {
            assert_eq!(codec(&atom(b"moov", &tracks))?, None);
        }
        let original = atom(b"moov", &track(b"vide", &[b"avc1"]));
        assert_eq!(codec(&original[..original.len() - 1])?, None);
        let entry = original.len() - 86;
        for size in [7u32, 85, 87, u32::MAX] {
            let mut invalid = original.clone();
            invalid[entry..entry + 4].copy_from_slice(&size.to_be_bytes());
            assert_eq!(codec(&invalid)?, None);
        }
        let mut truncated = original.clone();
        truncated[entry - 4..entry].copy_from_slice(&2u32.to_be_bytes());
        assert_eq!(codec(&truncated)?, None);
        let mut buried = atom(b"free", &[]).repeat(64);
        buried.extend(original);
        assert_eq!(codec(&buried)?, None);
        Ok(())
    }

    #[test]
    fn track_walk_shares_one_scan_budget_across_nested_boxes() -> anyhow::Result<()> {
        // Each track is individually within the per-parent bound. A movie
        // cannot multiply that work by filling every track with padding.
        let mut handler = [0; 24];
        handler[8..12].copy_from_slice(b"soun");
        let mut media = atom(b"free", &[]).repeat(63);
        media.extend(atom(b"hdlr", &handler));
        let audio = atom(b"trak", &atom(b"mdia", &media));
        for (count, expected) in [(3, Some("h264")), (4, None)] {
            let mut tracks = audio.repeat(count);
            tracks.extend(track(b"vide", &[b"avc1"]));
            assert_eq!(codec(&atom(b"moov", &tracks))?, expected);
        }
        Ok(())
    }

    #[test]
    fn codec_does_not_treat_a_real_read_error_as_missing_metadata() -> anyhow::Result<()> {
        let tmp = tempfile::NamedTempFile::new()?;
        let mut file = File::options().write(true).open(tmp.path())?;
        file.write_all(&atom(b"moov", &track(b"vide", &[b"avc1"])))?;
        assert!(video_codec(&file).is_err());
        assert_eq!(playback_codec(&file), None);
        assert!(duration(&file).is_err());
        Ok(())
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
