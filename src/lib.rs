pub mod accounts;
pub mod activity;
pub mod changes;
pub mod hours;
pub mod inventory;
pub mod model;
pub mod mp4;
pub mod options;
pub mod seal;
pub mod storage;
pub mod stream;
pub mod zones;

/// Free space to preserve on the recording volume, with or without a UUID.
pub const RECORDING_RESERVE_BYTES: u64 = 10 << 30;

// A concurrently launched camera helper can briefly inherit the same
// open file description. End each directory lock explicitly before closing
// the local descriptor, including on early returns.
struct LockedDirectory(std::fs::File);

impl std::ops::Deref for LockedDirectory {
    type Target = std::fs::File;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for LockedDirectory {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
