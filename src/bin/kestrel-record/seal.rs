//! Durable media identity on the storage worker. Append a SHA-256 digest
//! to the existing opaque mtime stamp so old journals keep their layout.
//! A metadata-only stamp is never upgraded by trusting today's file.
use anyhow::{ensure, Result};
use nix::fcntl::OFlag;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    path::Path,
};

const SEPARATOR: &str = ":sha256:";

pub(super) fn present(stamp: &str) -> bool {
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

pub(super) fn same_time(info: &Metadata, stamp: &str) -> bool {
    stamp
        .split_once(SEPARATOR)
        .is_some_and(|(time, _)| time == modified(info))
}

// ctime changes on rename, so compare it only across one open/read/check,
// never against the long-lived journal.
fn unchanged(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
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
pub(super) fn copy(src: &mut impl Read, mut out: &File, size: u64) -> Result<String> {
    let hash = digest(size, |_, block| {
        src.read_exact(block)?;
        out.write_all(block)
    })?;
    let info = out.metadata()?;
    ensure!(info.len() == size, "Incomplete motion clip");
    Ok(format!("{}{SEPARATOR}{hash}", modified(&info)))
}

pub(super) fn create(file: &File, info: &Metadata) -> Result<String> {
    ensure!(info.is_file() && info.len() > 0, "Invalid recording file");
    // Leave the caller's file position unchanged.
    let hash = digest(info.len(), |offset, block| {
        file.read_exact_at(block, offset)
    })?;
    ensure!(
        unchanged(info, &file.metadata()?),
        "Recording changed while hashing"
    );
    Ok(format!("{}{SEPARATOR}{hash}", modified(info)))
}

pub(super) fn verify(path: &Path, info: &Metadata, stamp: &str) -> Result<bool> {
    if !info.is_file() || !present(stamp) || !same_time(info, stamp) {
        return Ok(false);
    }
    let file = match File::options()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if !unchanged(info, &file.metadata()?) || create(&file, info)? != stamp {
        return Ok(false);
    }
    Ok(unchanged(info, &fs::symlink_metadata(path)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, Write};

    #[test]
    fn hashes_the_complete_file_independent_of_cursor_position() -> Result<()> {
        let mut clip = tempfile::NamedTempFile::new()?;
        clip.write_all(&vec![1; 2 * 65536 + 1])?;
        let mut file = clip.as_file();
        let info = file.metadata()?;
        let stamp = create(file, &info)?;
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
