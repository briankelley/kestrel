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
// A receipt can retain the directory after its lock has been released.
struct LockedDirectory<F: std::borrow::Borrow<std::fs::File> = std::fs::File>(F);

impl<F: std::borrow::Borrow<std::fs::File>> std::ops::Deref for LockedDirectory<F> {
    type Target = std::fs::File;

    fn deref(&self) -> &Self::Target {
        self.0.borrow()
    }
}

impl<F: std::borrow::Borrow<std::fs::File>> Drop for LockedDirectory<F> {
    fn drop(&mut self) {
        let _ = self.0.borrow().unlock();
    }
}
