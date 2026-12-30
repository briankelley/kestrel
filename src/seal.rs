//! Recording identity for the storage worker and archive readers.
//! Append a SHA-256 digest to the existing opaque mtime stamp so old
//! journals keep their layout.
//! A metadata-only stamp is never upgraded by trusting today's file.
use anyhow::{ensure, Result};
use nix::fcntl::OFlag;
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    path::Path,
    sync::{Arc, Mutex},
};

const SEPARATOR: &str = ":sha256:";

const CLAIM: &str = ":claim-v1:";

/// Bind pending publication metadata to a file seal. Keep the published
/// stamp unchanged for desktop readers and existing retention journals.
pub fn pending_stamp(content: &str, names: &[&str], values: &[u64]) -> String {
    let mut hash = Sha256::new();
    for text in names.iter().copied().chain([content]) {
        hash.update((text.len() as u64).to_be_bytes());
        hash.update(text.as_bytes());
    }
    for number in values {
        hash.update(number.to_be_bytes());
    }
    format!("{content}{CLAIM}{:x}", hash.finalize())
}

/// Return the underlying seal only for a pending stamp. Callers must still
/// rederive and compare the entire stamp before accepting the claim.
pub fn pending_content(stamp: &str) -> Option<&str> {
    stamp.split_once(CLAIM).map(|(content, _)| content)
}

pub fn present(stamp: &str) -> bool {
    let Some((time, hex)) = stamp.split_once(SEPARATOR) else {
        return false;
    };
    time.rsplit_once('-').is_some_and(|(seconds, nanos)| {
        seconds.parse::<i64>().is_ok() && nanos.parse::<u32>().is_ok_and(|n| n < 1_000_000_000)
    }) && hex.len() == 64
        && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn modified(info: &Metadata) -> String {
    format!("{}-{}", info.mtime(), info.mtime_nsec())
}

pub fn same_time(info: &Metadata, stamp: &str) -> bool {
    stamp
        .split_once(SEPARATOR)
        .is_some_and(|(time, _)| time == modified(info))
}

// ctime changes on rename, so compare it only across one open/read/check,
// never against the long-lived journal.
pub fn unchanged(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}

// Only playback accepts the historical metadata-only stamp. Unknown or
// malformed suffixes must never fall through to the legacy comparison.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum PlaybackStamp {
    Legacy,
    Sealed(Arc<str>),
}

impl PlaybackStamp {
    pub(crate) fn parse(info: &Metadata, stamp: &str) -> Option<Self> {
        if stamp == modified(info) {
            Some(Self::Legacy)
        } else if present(stamp) && same_time(info, stamp) {
            Some(Self::Sealed(Arc::from(stamp)))
        } else {
            None
        }
    }
}

// Cache successful checks within an archive reader or one web session.
// Every open still verifies the current journal and file identity.
// A content edit with restored mtime changes ctime and forces a fresh hash.
const CACHE_LIMIT: usize = 64;
#[derive(Default)]
pub struct PlaybackCache(Mutex<VecDeque<(Metadata, Arc<str>)>>);

impl PlaybackCache {
    pub(crate) fn verify(
        &self,
        file: &File,
        info: &Metadata,
        stamp: &PlaybackStamp,
        active: impl Fn() -> bool,
    ) -> Result<()> {
        ensure!(active(), "Recording check canceled");
        let PlaybackStamp::Sealed(expected) = stamp else {
            return Ok(());
        };
        if self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("Playback cache unavailable"))?
            .iter()
            .any(|(seen, digest)| unchanged(info, seen) && digest == expected)
        {
            ensure!(active(), "Recording check canceled");
            return Ok(());
        }
        ensure!(
            create_while(file, info, &active)? == expected.as_ref(),
            "Recording checksum changed"
        );
        ensure!(active(), "Recording check canceled");
        let mut cache = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("Playback cache unavailable"))?;
        if cache.len() >= CACHE_LIMIT {
            cache.pop_front();
        }
        cache.push_back((info.clone(), expected.clone()));
        Ok(())
    }
}

// Fixed memory and a fixed upper bound on bytes read even when a file grows.
fn digest(size: u64, mut read: impl FnMut(u64, &mut [u8]) -> io::Result<()>) -> io::Result<String> {
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut offset = 0;
    while offset < size {
        let n = (size - offset).min(buffer.len() as u64) as usize;
        read(offset, &mut buffer[..n])?;
        hash.update(&buffer[..n]);
        offset += n as u64;
    }
    Ok(format!("{:x}", hash.finalize()))
}

// Hash the anonymous motion source as it is copied to the private stage.
// This avoids a separate read of the output before the publication check.
pub fn copy(src: &mut impl Read, mut out: &File, size: u64) -> Result<String> {
    let hash = digest(size, |_, block| {
        src.read_exact(block)?;
        out.write_all(block)
    })?;
    let info = out.metadata()?;
    ensure!(info.len() == size, "Incomplete motion clip");
    Ok(format!("{}{SEPARATOR}{hash}", modified(&info)))
}

/// Verify exactly the bytes handed to a slow reader so the archive file can
/// close before decoding. The destination is private and initially empty.
pub fn verified_copy(src: &File, info: &Metadata, stamp: &str, mut out: &File) -> Result<()> {
    let hash = digest(info.len(), |offset, block| {
        src.read_exact_at(block, offset)?;
        out.write_all(block)
    })?;
    ensure!(
        out.metadata()?.len() == info.len()
            && unchanged(info, &src.metadata()?)
            && format!("{}{SEPARATOR}{hash}", modified(info)) == stamp,
        "Recording changed during copy"
    );
    Ok(())
}

pub fn create(file: &File, info: &Metadata) -> Result<String> {
    create_while(file, info, || true)
}

fn create_while(file: &File, info: &Metadata, active: impl Fn() -> bool) -> Result<String> {
    let hash = sha256_while(file, info, active)?;
    Ok(format!("{}{SEPARATOR}{hash}", modified(info)))
}

/// Hash the bounded contents at a pinned descriptor without moving its
/// cursor. Recheck identity, size and change timestamps after reading.
pub fn sha256_while(file: &File, info: &Metadata, active: impl Fn() -> bool) -> Result<String> {
    ensure!(info.is_file() && info.len() > 0, "Invalid recording file");
    // Leave the caller's file position unchanged.
    let hash = digest(info.len(), |offset, block| {
        if !active() {
            return Err(io::Error::other("Recording check canceled"));
        }
        file.read_exact_at(block, offset)
    })?;
    ensure!(
        unchanged(info, &file.metadata()?),
        "Recording changed while hashing"
    );
    Ok(hash)
}

pub fn verify(path: &Path, info: &Metadata, stamp: &str) -> Result<bool> {
    verify_while(path, info, stamp, || true)
}

/// As with playback, check for cancellation between bounded reads. A caller
/// must defer its operation on cancellation, never treat it as a bad seal.
pub fn verify_while(
    path: &Path,
    info: &Metadata,
    stamp: &str,
    active: impl Fn() -> bool,
) -> Result<bool> {
    ensure!(active(), "Recording check canceled");
    let verdict = verify_path(path, info, stamp, &active);
    ensure!(active(), "Recording check canceled");
    verdict
}

fn verify_path(
    path: &Path,
    info: &Metadata,
    stamp: &str,
    active: impl Fn() -> bool,
) -> Result<bool> {
    if !info.is_file() || !present(stamp) || !same_time(info, stamp) {
        return Ok(false);
    }
    let file = match File::options()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)
    {
        Ok(file) => file,
        Err(_) if !still_at_path(path, info)? => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if !unchanged(info, &file.metadata()?) {
        return Ok(false);
    }
    let hash = create_while(&file, info, &active);
    ensure!(active(), "Recording check canceled");
    if !matches_content(&file, info, stamp, hash)? {
        return Ok(false);
    }
    still_at_path(path, info)
}

// A concurrent edit can cause a short read before create's final stat.
// Hold that claim, but preserve genuine errors on an unchanged recording.
fn matches_content(
    file: &File,
    info: &Metadata,
    stamp: &str,
    result: Result<String>,
) -> Result<bool> {
    match result {
        Ok(seal) => Ok(seal == stamp),
        Err(_) if !unchanged(info, &file.metadata()?) => Ok(false),
        Err(error) => Err(error),
    }
}

fn still_at_path(path: &Path, info: &Metadata) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(current) => Ok(unchanged(info, &current)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, Write};

    #[test]
    fn playback_accepts_only_exact_legacy_or_sealed_stamps() -> Result<()> {
        let mut file = tempfile::tempfile()?;
        file.write_all(b"fixture")?;
        let info = file.metadata()?;
        let old = modified(&info);
        assert!(matches!(
            PlaybackStamp::parse(&info, &old),
            Some(PlaybackStamp::Legacy)
        ));
        let stamp = create(&file, &info)?;
        assert!(matches!(
            PlaybackStamp::parse(&info, &stamp),
            Some(PlaybackStamp::Sealed(_))
        ));
        for bad in [
            format!("{old}:"),
            format!("{old}:sha256:"),
            format!("{old}:sha256:{}", "X".repeat(64)),
            format!("{stamp}0"),
            format!("0{stamp}"),
            stamp.to_uppercase(),
        ] {
            assert!(PlaybackStamp::parse(&info, &bad).is_none());
        }
        Ok(())
    }

    #[test]
    fn playback_cache_is_bounded_and_checks_the_complete_stamp() -> Result<()> {
        let mut file = tempfile::tempfile()?;
        let cache = PlaybackCache::default();
        for i in 0..CACHE_LIMIT + 1 {
            file.write_all(&[i as u8])?;
            let info = file.metadata()?;
            let stamp = create(&file, &info)?;
            let expected = PlaybackStamp::parse(&info, &stamp).unwrap();
            cache.verify(&file, &info, &expected, || true)?;
            cache.verify(&file, &info, &expected, || true)?;
            assert!(cache.verify(&file, &info, &expected, || false).is_err());
            assert_eq!(cache.0.lock().unwrap().len(), (i + 1).min(CACHE_LIMIT));
            let wrong = PlaybackStamp::Sealed(Arc::from(format!(
                "{}:sha256:{}",
                modified(&info),
                "0".repeat(64)
            )));
            assert!(cache.verify(&file, &info, &wrong, || true).is_err());
        }
        Ok(())
    }

    #[test]
    fn cancellation_overrides_even_an_invalid_or_completed_seal() -> Result<()> {
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(b"clip")?;
        let info = file.as_file().metadata()?;
        let stamp = create(file.as_file(), &info)?;
        assert!(!verify(file.path(), &info, "bad")?);
        assert!(verify_while(file.path(), &info, "bad", || false).is_err());
        let calls = std::cell::Cell::new(0);
        assert!(verify_while(file.path(), &info, &stamp, || {
            calls.set(calls.get() + 1);
            calls.get() < 4
        })
        .is_err());
        assert!(verify(file.path(), &info, &stamp)?);
        Ok(())
    }

    #[test]
    fn canceled_legacy_and_final_block_cannot_succeed() -> Result<()> {
        let mut file = tempfile::tempfile()?;
        file.write_all(b"test")?;
        let info = file.metadata()?;
        let cache = PlaybackCache::default();
        let stamp = PlaybackStamp::Sealed(create(&file, &info)?.into());
        let last = std::cell::Cell::new(0);
        assert!(cache
            .verify(&file, &info, &stamp, || {
                last.set(last.get() + 1);
                last.get() <= 2
            })
            .is_err());
        assert!(cache.0.lock().unwrap().is_empty());
        assert!(cache
            .verify(&file, &info, &PlaybackStamp::Legacy, || false)
            .is_err());
        Ok(())
    }

    #[test]
    fn a_symlink_substituted_after_stat_is_held_without_following_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("clip");
        fs::write(&path, b"verified")?;
        let f = File::open(&path)?;
        let info = f.metadata()?;
        let stamp = create(&f, &info)?;
        let moved = temp.path().join("moved");
        fs::rename(&path, &moved)?;
        std::os::unix::fs::symlink(&moved, &path)?;
        assert!(!verify(&path, &info, &stamp)?);
        assert_eq!(fs::read(moved)?, b"verified");
        Ok(())
    }

    #[test]
    fn truncated_claim_is_held_but_unchanged_read_errors_propagate() -> Result<()> {
        let mut file = tempfile::tempfile()?;
        file.write_all(b"example")?;
        let info = file.metadata()?;
        let stamp = create(&file, &info)?;
        assert!(matches_content(
            &file,
            &info,
            &stamp,
            Err(io::Error::other("read failed").into())
        )
        .is_err());
        file.set_len(3)?;
        let short = create(&file, &info);
        assert!(short.is_err());
        assert!(!matches_content(&file, &info, &stamp, short)?);
        Ok(())
    }

    #[test]
    fn vanished_after_hashing_is_unverified() -> Result<()> {
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(b"sample")?;
        let info = file.as_file().metadata()?;
        create(file.as_file(), &info)?;
        assert!(still_at_path(file.path(), &info)?);
        fs::remove_file(file.path())?;
        assert!(!still_at_path(file.path(), &info)?);
        Ok(())
    }

    #[test]
    fn hashes_the_complete_file_independent_of_cursor_position() -> Result<()> {
        let mut clip = tempfile::NamedTempFile::new()?;
        clip.write_all(&vec![1; 2 * 65536 + 1])?;
        let mut file = clip.as_file();
        let info = file.metadata()?;
        let stamp = create(file, &info)?;
        assert_eq!(file.stream_position()?, info.len());
        let checks = std::cell::Cell::new(0);
        let cache = PlaybackCache::default();
        let expected = PlaybackStamp::parse(&info, &stamp).unwrap();
        assert!(cache
            .verify(file, &info, &expected, || {
                checks.set(checks.get() + 1);
                checks.get() < 2
            })
            .is_err());
        assert_eq!(checks.get(), 2);
        assert!(cache.0.lock().unwrap().is_empty());
        cache.verify(file, &info, &expected, || true)?;
        assert_eq!(file.stream_position()?, info.len());
        assert!(verify(clip.path(), &info, &stamp)?);
        file.write_all_at(&[2], info.len() - 1)?;
        file.set_modified(info.modified()?)?;
        assert!(!verify(clip.path(), &file.metadata()?, &stamp)?);
        assert!(!present(&modified(&info)));
        assert!(!present("0-0:sha256:1234"));
        Ok(())
    }
}
