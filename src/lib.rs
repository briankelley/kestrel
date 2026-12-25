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
