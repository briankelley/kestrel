//! Read-only recorder status and per-camera change masks for testing zones.
//! Linux abstract sockets go away with the listener.
//! Each client waits for a fresh update. The recorder never reads a request.
//! Desktop readers can also receive hit clocks and live wall status.
use crate::{
    changes::{Sample, BYTES},
    model::Config,
};
use anyhow::{ensure, Context, Result};
use nix::{
    errno::Errno,
    fcntl::{fcntl, FcntlArg, OFlag},
    sys::{
        socket::{
            accept4, bind, connect, getsockopt, listen, recv, send, setsockopt, shutdown, socket,
            sockopt::{PeerCredentials, ReceiveTimeout},
            AddressFamily, Backlog, MsgFlags, Shutdown, SockFlag, SockType, UnixAddr,
        },
        time::{TimeVal, TimeValLike},
    },
    unistd::Uid,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
    time::{Duration, Instant},
};

// Leave margin for kernel timer granularity within a 750 ms read budget.
const READ_BUDGET: Duration = Duration::from_millis(650);
const PREFERRED_BUDGET: Duration = Duration::from_millis(400);
const MAX_PACKET: usize = 4096;
const SAMPLE_BYTES: usize = 2 * BYTES;
const NUMBERED_BYTES: usize = SAMPLE_BYTES + 8;
const TIMED_BYTES: usize = NUMBERED_BYTES + 8;
const TIMED_BUDGET: Duration = Duration::from_millis(250);
const BINDING_BYTES: usize = 16 + 32;
const _: () = assert!(TIMED_BYTES + BINDING_BYTES <= MAX_PACKET);
const READERS_PER_TICK: usize = 8;
const FLAGS: SockFlag = SockFlag::SOCK_CLOEXEC.union(SockFlag::SOCK_NONBLOCK);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Connecting,
    Watching,
    Recording,
    Retry,
    Denied,
    Stalled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraStatus {
    pub state: State,
    /// Unix seconds, or None if no motion has been seen in this run.
    #[serde(deserialize_with = "Option::deserialize")]
    pub last_motion: Option<u64>,
    pub invalid_zones: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    /// Same order as the configuration used to derive the socket address.
    pub cameras: Vec<CameraStatus>,
    pub pending: usize,
    /// Present only on the desktop channel, after a successful space check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<Storage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<Pause>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct WallObservation {
    pub snapshot: Snapshot,
    /// Monotonic hit times in camera order, or empty on older recorders.
    pub ticks: Vec<u64>,
    /// None means the recorder did not confirm a motion control state.
    pub motion: Option<MotionStatus>,
}

/// The global gate for new motion hits, independent of storage and stream health.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MotionStatus {
    pub revision: [u8; 16],
    pub mode: MotionMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MotionMode {
    Running,
    Paused,
    /// Remaining seconds, rounded up.
    Timed(u32),
}

// Keep the tag on the packet so a later extension cannot be mistaken for a
// confirmed command revision.
#[derive(Serialize, Deserialize)]
enum WallPacket {
    MotionV1(MotionStatus),
}

impl MotionMode {
    pub const MAX_SECONDS: u32 = 14_400;

    pub fn valid(self) -> bool {
        match self {
            MotionMode::Timed(seconds) => (1..=Self::MAX_SECONDS).contains(&seconds),
            _ => true,
        }
    }
}

impl MotionStatus {
    fn decode(packet: &[u8]) -> Option<Self> {
        let WallPacket::MotionV1(status) = serde_json::from_slice(packet).ok()?;
        status.mode.valid().then_some(status)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Pause {
    Archive,
    Buffer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Storage {
    pub used_bytes: u64,
    /// Effective recording limit after reserving unindexed partial files.
    pub budget_bytes: u64,
    pub available_bytes: u64,
    pub stale: bool,
}

#[derive(Clone)]
pub struct Address {
    login: Login,
    addr: UnixAddr,
    desktop: UnixAddr,
    capture: UnixAddr,
    cameras: usize,
}

pub struct Server {
    login: Login,
    listener: OwnedFd,
    desktop: Option<OwnedFd>,
    capture: Option<OwnedFd>,
    cameras: usize,
}

// The numbered packet keeps its wire format. The top bit distinguishes a
// detector-local sequence from the legacy process-wide monotonic counter.
// A new stream, comparison reset or exhausted low word starts a new series.
const LOCAL: u64 = 1 << 63;
const COUNT: u64 = (1 << 24) - 1;

pub fn next_comparison(previous: u64) -> u64 {
    if previous & LOCAL != 0 && previous & COUNT != COUNT {
        return previous + 1;
    }
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        LazyLock,
    };
    static SERIES: LazyLock<AtomicU64> = LazyLock::new(|| {
        AtomicU64::new(getrandom::u64().unwrap_or_else(|_| glib::monotonic_time() as u64))
    });
    LOCAL | (SERIES.fetch_add(1, Ordering::Relaxed) << 24)
}

pub fn consecutive(previous: u64, current: u64) -> bool {
    previous & LOCAL != 0 && previous & COUNT != COUNT && previous + 1 == current
}

/// One camera's draft-zone data, independent of the status channel.
#[derive(Clone)]
pub struct Probe {
    login: Login,
    addr: UnixAddr,
    numbered: UnixAddr,
    timed: UnixAddr,
}

pub struct ProbeServer {
    login: Login,
    listener: OwnedFd,
    numbered: Option<OwnedFd>,
    timed: Option<OwnedFd>,
}

fn endpoint() -> Result<OwnedFd> {
    Ok(socket(
        AddressFamily::Unix,
        SockType::SeqPacket,
        FLAGS,
        None,
    )?)
}

fn bound(addr: &UnixAddr) -> Result<OwnedFd> {
    let listener = endpoint()?;
    bind(listener.as_raw_fd(), addr)?;
    listen(&listener, Backlog::new(16)?)?;
    Ok(listener)
}

fn connected(addr: &UnixAddr) -> Result<OwnedFd> {
    let client = endpoint()?;
    connect(client.as_raw_fd(), addr)?;
    Ok(client)
}

fn check_peer(fd: &OwnedFd) -> Result<()> {
    ensure!(
        getsockopt(fd, PeerCredentials)?.uid() == Uid::effective().as_raw(),
        "Unexpected recorder status peer"
    );
    Ok(())
}

fn receive_packet<'a>(client: &OwnedFd, data: &'a mut [u8]) -> Result<&'a [u8]> {
    let packet = packet_until(client, data, Instant::now() + READ_BUDGET)?;
    ensure!(!packet.is_empty(), "Recorder data unavailable");
    Ok(packet)
}

fn packet_until<'a>(client: &OwnedFd, data: &'a mut [u8], deadline: Instant) -> Result<&'a [u8]> {
    check_peer(client)?;
    shutdown(client.as_raw_fd(), Shutdown::Write)?;
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .as_millis();
    // A zero SO_RCVTIMEO disables the timeout entirely.
    ensure!(remaining > 0, "Recorder read timed out");
    setsockopt(
        client,
        ReceiveTimeout,
        &TimeVal::milliseconds(remaining.try_into()?),
    )?;
    fcntl(client, FcntlArg::F_SETFL(OFlag::empty()))?;
    let n = recv(client.as_raw_fd(), data, MsgFlags::empty())?;
    // Callers provide one extra byte to catch an oversized valid prefix.
    ensure!(n < data.len(), "Oversized recorder packet");
    Ok(&data[..n])
}

// A snapshot or probe, optionally followed by clocks and wall extensions.
type Frames = [Vec<u8>; 3];

/// No allocation or payload work until the first verified reader. A missing
/// sample closes all pending readers for this tick without sending a packet.
fn send_updates(listener: &OwnedFd, encode: impl FnOnce(&mut Frames) -> Result<()>) -> Result<()> {
    let mut encode = Some(encode);
    let mut frames = Frames::default();
    for _ in 0..READERS_PER_TICK {
        let client = match accept4(listener, FLAGS) {
            Ok(client) => client,
            Err(Errno::EAGAIN) => break,
            Err(Errno::EINTR | Errno::ECONNABORTED) => continue,
            Err(err) => return Err(err.into()),
        };
        if check_peer(&client).is_err() {
            continue;
        }
        if let Some(encode) = encode.take() {
            encode(&mut frames)?;
            ensure!(
                frames.iter().all(|packet| packet.len() <= MAX_PACKET),
                "Recorder packet too large"
            );
        }
        for bytes in &frames {
            // SOCK_SEQPACKET sends atomically. Disconnected or slow clients
            // miss this update without affecting capture or other readers.
            if bytes.is_empty()
                || send(
                    client.as_raw_fd(),
                    bytes,
                    MsgFlags::MSG_NOSIGNAL | MsgFlags::MSG_DONTWAIT,
                )
                .is_err()
            {
                break;
            }
        }
    }
    Ok(())
}

// Names in the Linux abstract namespace are public. Match the effective
// login only inside the same-UID connection. A fresh salt keeps a stable
// password fingerprint out of the packet. Peer credentials remain the access
// check, this binding only detects stale configuration. Anonymous profiles
// retain the original addresses and packet format.
#[derive(Clone, Copy)]
struct Login(Option<[u8; 32]>);

impl Login {
    fn send(
        &self,
        listener: &OwnedFd,
        encode: impl FnOnce(&mut Vec<u8>) -> Result<()>,
    ) -> Result<()> {
        self.send_frames(listener, |[packet, ..]| encode(packet))
    }

    fn send_frames(
        &self,
        listener: &OwnedFd,
        encode: impl FnOnce(&mut Frames) -> Result<()>,
    ) -> Result<()> {
        send_updates(listener, |frames| {
            encode(frames)?;
            for packet in frames {
                if let Some(id) = self.0.filter(|_| !packet.is_empty()) {
                    let mut salt = [0u8; 16];
                    getrandom::fill(&mut salt)
                        .map_err(|_| anyhow::anyhow!("Recorder nonce unavailable"))?;
                    let proof = Sha256::new().chain_update(salt).chain_update(id).finalize();
                    packet.extend_from_slice(&salt);
                    packet.extend_from_slice(&proof);
                }
            }
            Ok(())
        })
    }

    fn payload<'a>(&self, packet: &'a [u8]) -> Result<&'a [u8]> {
        use subtle::ConstantTimeEq;
        if let Some(id) = self.0 {
            let (payload, binding) = packet
                .split_last_chunk::<BINDING_BYTES>()
                .context("Missing capture identity")?;
            let (salt, proof) = binding.split_at(16);
            let expected = Sha256::new().chain_update(salt).chain_update(id).finalize();
            ensure!(
                bool::from(proof.ct_eq(&expected)),
                "Recorder configuration changed"
            );
            Ok(payload)
        } else {
            Ok(packet)
        }
    }
}

impl Address {
    pub fn new(config_path: &Path, config: &Config) -> Result<Self> {
        Self::from_resolved(&config_path.canonicalize()?, config)
    }

    /// Derive the address without filesystem I/O from the concrete path
    /// already resolved at startup. Do not follow a later replacement link.
    pub fn from_resolved(config_path: &Path, config: &Config) -> Result<Self> {
        ensure!(
            config_path.is_absolute(),
            "Expected a resolved configuration path"
        );
        let cameras = config.camera.len();
        ensure!((1..=36).contains(&cameras), "Invalid camera count");
        let mut hash = Sha256::new();
        let mut field = |bytes: &[u8]| {
            hash.update((bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        };
        field(&Uid::effective().as_raw().to_be_bytes());
        field(config_path.as_os_str().as_bytes());
        if !config.username.is_empty() {
            field(b"kestrel-private-login-v1");
        }
        // Hash configured storage choices without opening or even resolving
        // the recording disk. An absent option differs from an empty value.
        field(&[
            u8::from(config.motion_only),
            u8::from(config.store.is_some()),
            u8::from(config.store_uuid.is_some()),
            u8::from(config.retention_hours.is_some()),
        ]);
        if let Some(store) = &config.store {
            field(store.as_os_str().as_bytes());
        }
        if let Some(identity) = &config.store_identity {
            field(b"checked-folder-v1");
            field(identity.as_bytes());
        }
        if let Some(uuid) = &config.store_uuid {
            field(uuid.as_bytes());
        }
        if let Some(hours) = config.retention_hours {
            field(&hours.to_be_bytes());
        }
        for camera in &config.camera {
            field(camera.id.as_bytes());
            field(camera.url.as_bytes());
            field(camera.codec.as_bytes());
        }
        // Keep the address stable for profiles that predate overrides.
        if !config.recording.is_empty() {
            field(b"kestrel-camera-recording-v1");
            field(&serde_json::to_vec(&config.recording)?);
        }
        let key = format!("{:x}", hash.finalize());
        let login = Login((!config.username.is_empty()).then(|| {
            Sha256::new()
                .chain_update(key.as_bytes())
                .chain_update((config.username.len() as u64).to_be_bytes())
                .chain_update(config.username.as_bytes())
                .chain_update(config.password.as_bytes())
                .finalize()
                .into()
        }));
        Ok(Self {
            login,
            addr: UnixAddr::new_abstract(format!("kestrel-activity-v1-{key}").as_bytes())?,
            capture: UnixAddr::new_abstract(format!("kestrel-activity-v3-{key}").as_bytes())?,
            desktop: UnixAddr::new_abstract(format!("kestrel-activity-v2-{key}").as_bytes())?,
            cameras,
        })
    }

    pub fn listen(&self) -> Result<Server> {
        Ok(Server {
            login: self.login,
            listener: bound(&self.addr)?,
            desktop: bound(&self.desktop).ok(),
            capture: bound(&self.capture).ok(),
            cameras: self.cameras,
        })
    }

    pub fn probe(&self, camera: usize) -> Result<Probe> {
        ensure!(camera < self.cameras, "Invalid probe camera");
        let mut hash = Sha256::new();
        hash.update(
            self.addr
                .as_abstract()
                .context("Missing recorder address")?,
        );
        hash.update((camera as u64).to_be_bytes());
        let key = format!("{:x}", hash.finalize());
        Ok(Probe {
            login: self.login,
            addr: UnixAddr::new_abstract(format!("kestrel-probe-v1-{key}").as_bytes())?,
            numbered: UnixAddr::new_abstract(format!("kestrel-probe-v2-{key}").as_bytes())?,
            timed: UnixAddr::new_abstract(format!("kestrel-probe-v3-{key}").as_bytes())?,
        })
    }

    /// Call off the UI thread. A full queue fails immediately. Only the single
    /// packet receive can block, so a stalled peer cannot extend the timeout.
    pub fn snapshot(&self) -> Result<Snapshot> {
        self.receive(connected(&self.addr)?)
    }

    /// The optional extended listener can be occupied by a silent or
    /// incompatible peer. Reserve time for v1 within a single read budget.
    pub fn desktop_snapshot(&self) -> Result<Snapshot> {
        self.desktop_observation().map(|(snapshot, _)| snapshot)
    }

    /// Same snapshot, with the recorder's monotonic microseconds for each
    /// last hit when available. Old recorders close after the first packet.
    pub fn desktop_observation(&self) -> Result<(Snapshot, Vec<u64>)> {
        let report = self.observe(false)?;
        Ok((report.snapshot, report.ticks))
    }

    /// Read the live wall's status on the same connection and within
    /// the same deadline as the snapshot. Only the v3 listener can send it.
    pub fn wall_observation(&self) -> Result<WallObservation> {
        self.observe(true)
    }

    fn observe(&self, include_wall: bool) -> Result<WallObservation> {
        let start = Instant::now();
        connected(&self.capture)
            .and_then(|client| {
                self.receive_observation(client, start + PREFERRED_BUDGET, include_wall)
            })
            .or_else(|_| {
                self.receive_observation(
                    connected(&self.desktop)?,
                    start + Duration::from_millis(525),
                    false,
                )
            })
            .or_else(|_| {
                Ok(WallObservation {
                    snapshot: self.receive_until(&connected(&self.addr)?, start + READ_BUDGET)?,
                    ticks: Vec::new(),
                    motion: None,
                })
            })
    }

    fn receive_observation(
        &self,
        client: OwnedFd,
        deadline: Instant,
        include_wall: bool,
    ) -> Result<WallObservation> {
        let snapshot = self.receive_until(&client, deadline)?;
        let mut data = [0u8; MAX_PACKET + 1];
        let ticks: Vec<u64> = packet_until(&client, &mut data, deadline)
            .and_then(|packet| self.login.payload(packet))
            .ok()
            .filter(|bytes| bytes.len() == self.cameras * 8)
            .map(|bytes| {
                bytes
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .copied()
                    .map(u64::from_le_bytes)
                    .collect()
            })
            .unwrap_or_default();
        let mut report = WallObservation {
            snapshot,
            ticks,
            motion: None,
        };
        // Some v3 recorders insert one capture byte per camera before motion.
        // Skip only a complete, recognized vector. A bad extension must never
        // discard the earlier packets or grant permission to change a pause.
        if include_wall && !report.ticks.is_empty() {
            for slot in 0..2 {
                let Ok(bytes) = packet_until(&client, &mut data, deadline)
                    .and_then(|packet| self.login.payload(packet))
                else {
                    break;
                };
                if slot == 0
                    && bytes.len() == self.cameras
                    && bytes.iter().all(|b| matches!(b, b'C' | b'I' | b'R' | b'D'))
                {
                    continue;
                }
                report.motion = MotionStatus::decode(bytes);
                break;
            }
        }
        Ok(report)
    }

    fn receive(&self, client: OwnedFd) -> Result<Snapshot> {
        self.receive_until(&client, Instant::now() + READ_BUDGET)
    }

    fn receive_until(&self, client: &OwnedFd, deadline: Instant) -> Result<Snapshot> {
        let mut data = [0u8; MAX_PACKET + 1];
        let packet = packet_until(client, &mut data, deadline)?;
        let snapshot: Snapshot = serde_json::from_slice(self.login.payload(packet)?)
            .map_err(|_| anyhow::anyhow!("Invalid recorder status"))?;
        ensure!(snapshot.cameras.len() == self.cameras, "Wrong status count");
        Ok(snapshot)
    }
}

impl Server {
    /// Called from the capture loop. Encode only on demand for each channel.
    pub fn publish(&self, snapshot: &Snapshot) -> Result<()> {
        self.publish_observation(snapshot, std::iter::empty())
    }

    /// Only desktop readers get optional hit clocks, after the original
    /// complete snapshot. Older clients can still read exactly one packet.
    pub fn publish_observation(
        &self,
        snapshot: &Snapshot,
        ticks: impl Iterator<Item = u64> + Clone,
    ) -> Result<()> {
        self.publish_motion(snapshot, ticks, None)
    }

    /// Only v3 wall clients receive the extra packet. Existing readers can
    /// stop after any of the preceding packets.
    pub fn publish_motion(
        &self,
        snapshot: &Snapshot,
        ticks: impl Iterator<Item = u64> + Clone,
        motion: Option<MotionStatus>,
    ) -> Result<()> {
        ensure!(snapshot.cameras.len() == self.cameras, "Wrong status count");
        self.login.send(&self.listener, |packet| {
            // Explicit v1 allowlist for old clients and the web companion.
            #[derive(Serialize)]
            struct Basic<'a> {
                cameras: &'a [CameraStatus],
                pending: usize,
            }
            serde_json::to_writer(
                packet,
                &Basic {
                    cameras: &snapshot.cameras,
                    pending: snapshot.pending,
                },
            )?;
            Ok(())
        })?;
        for (listener, legacy) in [(&self.capture, false), (&self.desktop, true)] {
            let Some(listener) = listener else { continue };
            self.login
                .send_frames(listener, |[packet, clocks, extra]| {
                    // Older desktops reject any unknown field in the first packet.
                    if legacy && snapshot.paused.is_some() {
                        let mut status = snapshot.clone();
                        status.paused = None;
                        serde_json::to_writer(packet, &status)?;
                    } else {
                        serde_json::to_writer(packet, snapshot)?;
                    }
                    for tick in ticks.clone().take(self.cameras + 1) {
                        clocks.extend_from_slice(&tick.to_le_bytes());
                    }
                    ensure!(
                        clocks.is_empty() || clocks.len() == 8 * self.cameras,
                        "Wrong clock count"
                    );
                    if !legacy && !clocks.is_empty() {
                        if let Some(status) = motion.filter(|s| s.mode.valid()) {
                            serde_json::to_writer(extra, &WallPacket::MotionV1(status))?;
                        }
                    }
                    Ok(())
                })?;
        }
        Ok(())
    }
}

impl Probe {
    pub fn listen(&self) -> Result<ProbeServer> {
        Ok(ProbeServer {
            login: self.login,
            listener: bound(&self.addr)?,
            numbered: bound(&self.numbered).ok(),
            timed: None,
        })
    }

    /// Preserve both older endpoints for readers with fixed packet sizes.
    pub fn listen_timed(&self) -> Result<ProbeServer> {
        let mut server = self.listen()?;
        server.timed = bound(&self.timed).ok();
        Ok(server)
    }

    /// Call off the UI thread. The only payload is two packed change masks.
    pub fn read(&self) -> Result<Sample> {
        self.receive(connected(&self.addr)?)
    }

    /// A detector can report the same comparison across several polls.
    /// Older recorders have masks but no identity for de-duplicating them.
    pub fn read_numbered(&self) -> Result<(Option<u64>, Sample)> {
        self.read_numbered_since(Instant::now())
    }

    /// Stream running time accompanies the exact comparison scored by the
    /// recorder. All three protocol versions share one read deadline.
    pub fn read_timed(&self) -> Result<(Option<u64>, Option<Duration>, Sample)> {
        let start = Instant::now();
        match connected(&self.timed)
            .and_then(|client| self.receive_timed(client, start + TIMED_BUDGET))
        {
            Ok(Some((id, running, sample))) => Ok((Some(id), Some(running), sample)),
            Ok(None) => anyhow::bail!("Recorder data unavailable"),
            Err(_) => self
                .read_numbered_since(start)
                .map(|(id, sample)| (id, None, sample)),
        }
    }

    fn read_numbered_since(&self, start: Instant) -> Result<(Option<u64>, Sample)> {
        // The recorder can keep serving v1 if v2 is occupied. Reserve
        // part of a single read budget for that independent endpoint.
        match connected(&self.numbered)
            .and_then(|client| self.receive_numbered(client, start + PREFERRED_BUDGET))
        {
            Ok(Some((id, sample))) => Ok((Some(id), sample)),
            // Clean EOF is the recorder's explicit no-sample reply.
            Ok(None) => anyhow::bail!("Recorder data unavailable"),
            Err(_) => {
                let client = connected(&self.addr)?;
                let mut data = [0u8; SAMPLE_BYTES + BINDING_BYTES + 1];
                let packet = packet_until(&client, &mut data, start + READ_BUDGET)?;
                Ok((None, Self::decode(self.login.payload(packet)?)?))
            }
        }
    }

    fn receive_timed(
        &self,
        client: OwnedFd,
        deadline: Instant,
    ) -> Result<Option<(u64, Duration, Sample)>> {
        let mut data = [0u8; TIMED_BYTES + BINDING_BYTES + 1];
        let packet = packet_until(&client, &mut data, deadline)?;
        if packet.is_empty() {
            return Ok(None);
        }
        let packet = self.login.payload(packet)?;
        ensure!(
            packet.len() == TIMED_BYTES,
            "Invalid timed comparison length"
        );
        let (id, rest) = packet.split_at(8);
        let (nanos, sample) = rest.split_at(8);
        Ok(Some((
            u64::from_be_bytes(id.try_into()?),
            Duration::from_nanos(u64::from_be_bytes(nanos.try_into()?)),
            Self::decode(sample)?,
        )))
    }

    fn receive_numbered(
        &self,
        client: OwnedFd,
        deadline: Instant,
    ) -> Result<Option<(u64, Sample)>> {
        let mut data = [0u8; NUMBERED_BYTES + BINDING_BYTES + 1];
        let packet = packet_until(&client, &mut data, deadline)?;
        if packet.is_empty() {
            return Ok(None);
        }
        let packet = self.login.payload(packet)?;
        ensure!(packet.len() == NUMBERED_BYTES, "Invalid comparison length");
        let (id, sample) = packet.split_at(8);
        Ok(Some((
            u64::from_be_bytes(id.try_into()?),
            Self::decode(sample)?,
        )))
    }

    fn receive(&self, client: OwnedFd) -> Result<Sample> {
        let mut data = [0u8; SAMPLE_BYTES + BINDING_BYTES + 1];
        Self::decode(self.login.payload(receive_packet(&client, &mut data)?)?)
    }

    fn decode(packet: &[u8]) -> Result<Sample> {
        ensure!(packet.len() == SAMPLE_BYTES, "Invalid change mask length");
        let (previous, current) = packet.split_at(BYTES);
        Ok(Sample {
            previous: previous.try_into()?,
            current: current.try_into()?,
        })
    }
}

impl ProbeServer {
    /// Read one detector snapshot for all active clients of this tick.
    pub fn publish_timed(
        &self,
        current: impl FnOnce() -> Option<(u64, Duration, Sample)>,
    ) -> Result<()> {
        let value = std::cell::LazyCell::new(current);
        self.publish_numbered(|| value.as_ref().map(|(id, _, sample)| (*id, *sample)))?;
        if let Some(listener) = &self.timed {
            self.login.send(listener, |packet| {
                if let Some((id, running, sample)) = value.as_ref() {
                    let nanos = u64::try_from(running.as_nanos())?;
                    packet.reserve_exact(TIMED_BYTES);
                    packet.extend_from_slice(&id.to_be_bytes());
                    packet.extend_from_slice(&nanos.to_be_bytes());
                    packet.extend_from_slice(&sample.previous);
                    packet.extend_from_slice(&sample.current);
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    /// The browser and older viewers require the exact v1 packet length.
    /// Read the detector once, lazily, even if both channels have readers.
    pub fn publish_numbered(&self, current: impl FnOnce() -> Option<(u64, Sample)>) -> Result<()> {
        let value = std::cell::LazyCell::new(current);
        self.publish(|| value.as_ref().map(|(_, sample)| *sample))?;
        if let Some(listener) = &self.numbered {
            self.login.send(listener, |packet| {
                if let Some((id, sample)) = value.as_ref() {
                    packet.reserve_exact(NUMBERED_BYTES);
                    packet.extend_from_slice(&id.to_be_bytes());
                    packet.extend_from_slice(&sample.previous);
                    packet.extend_from_slice(&sample.current);
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Called once per capture poll. Only fetch a sample for an active editor.
    pub fn publish(&self, current: impl FnOnce() -> Option<Sample>) -> Result<()> {
        self.login.send(&self.listener, |packet| {
            if let Some(sample) = current() {
                packet.reserve_exact(SAMPLE_BYTES);
                packet.extend_from_slice(&sample.previous);
                packet.extend_from_slice(&sample.current);
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn comparison_series_are_local_and_break_on_restart_or_wrap() {
        let a = next_comparison(0);
        let b = next_comparison(0);
        let next = next_comparison(a);
        assert!(consecutive(a, next));
        assert!(!consecutive(a, b));
        assert!(!consecutive(a, next_comparison(next)));
        assert!(!consecutive(u64::MAX, next_comparison(u64::MAX)));
        assert!(!consecutive(42, 43));
    }

    use super::*;
    use nix::sys::socket::socketpair;
    use std::{
        os::unix::fs::symlink,
        thread,
        time::{Duration, Instant},
    };

    fn config() -> Result<Config> {
        Ok(toml::from_str(
            r#"
camera = [
  { id = "a", name = "First", codec = "h264", url = "rtsps://127.0.0.1/private" },
  { id = "bc", name = "Second", codec = "h265", url = "rtsps://127.0.0.1/second" },
]
"#,
        )?)
    }

    fn address(config: &Config) -> Result<Address> {
        Address::new(tempfile::NamedTempFile::new()?.path(), config)
    }

    fn snapshot(n: usize) -> Snapshot {
        Snapshot {
            cameras: vec![
                CameraStatus {
                    state: State::Connecting,
                    last_motion: Some(u64::MAX),
                    invalid_zones: false,
                };
                n
            ],
            pending: usize::MAX,
            storage: None,
            paused: None,
        }
    }

    #[test]
    fn probes_are_scoped_to_one_camera_and_independent_of_status() -> Result<()> {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Probe>();
        let addr = address(&config()?)?;
        assert!(addr.probe(2).is_err());
        assert!(addr.probe(usize::MAX).is_err());
        let a = addr.probe(0)?;
        let b = addr.probe(1)?;
        let first = a.listen()?;
        assert!(a.listen().is_err());
        assert!(addr.snapshot().is_err());
        assert!(b.read().is_err());
        let second = b.listen()?;
        let b_reader = connected(&b.addr)?;
        first.publish(|| panic!("No editor on this camera"))?;
        let a_reader = connected(&a.addr)?;
        let a_another = connected(&a.addr)?;
        let mut moving = Sample::default();
        moving.previous[0] = 0x20;
        moving.current[BYTES - 1] = 0x40;
        second.publish(|| Some(moving))?;
        first.publish(|| Some(Sample::default()))?;
        assert_eq!(b.receive(b_reader)?, moving);
        assert_eq!(a.receive(a_reader)?, Sample::default());
        assert_eq!(a.receive(a_another)?, Sample::default());

        let status = addr.listen()?;
        let status_reader = connected(&addr.addr)?;
        first.publish(|| panic!("Status readers never request change masks"))?;
        drop(first);
        drop(second);
        assert!(a.read().is_err());
        status.publish(&snapshot(2))?;
        assert_eq!(addr.receive(status_reader)?, snapshot(2));
        Ok(())
    }

    #[test]
    fn timed_comparisons_share_the_sample_with_legacy_readers() -> Result<()> {
        let probe = address(&config()?)?.probe(0)?;
        let server = probe.listen_timed()?;
        server.publish_timed(|| panic!("No active readers"))?;
        let v1 = connected(&probe.addr)?;
        let v2 = connected(&probe.numbered)?;
        let v3 = connected(&probe.timed)?;
        let mut sample = Sample::default();
        sample.current[2] = 17;
        let running = Duration::from_nanos(66_333_222_111);
        server.publish_timed(|| Some((0x102030405060708, running, sample)))?;
        assert_eq!(
            probe.receive_timed(v3, Instant::now() + TIMED_BUDGET)?,
            Some((0x102030405060708, running, sample))
        );
        for len in [NUMBERED_BYTES, TIMED_BYTES - 1, TIMED_BYTES + 1] {
            let (sender, client) =
                socketpair(AddressFamily::Unix, SockType::SeqPacket, None, FLAGS)?;
            send(sender.as_raw_fd(), &vec![0u8; len], MsgFlags::MSG_NOSIGNAL)?;
            assert!(probe
                .receive_timed(client, Instant::now() + TIMED_BUDGET)
                .is_err());
        }
        assert_eq!(probe.receive(v1)?, sample);
        assert_eq!(
            probe.receive_numbered(v2, Instant::now() + PREFERRED_BUDGET)?,
            Some((0x102030405060708, sample))
        );
        for len in [SAMPLE_BYTES, NUMBERED_BYTES - 1, NUMBERED_BYTES + 1] {
            let (sender, client) =
                socketpair(AddressFamily::Unix, SockType::SeqPacket, None, FLAGS)?;
            send(sender.as_raw_fd(), &vec![0u8; len], MsgFlags::MSG_NOSIGNAL)?;
            assert!(probe
                .receive_numbered(client, Instant::now() + PREFERRED_BUDGET)
                .is_err());
        }
        Ok(())
    }

    #[test]
    fn timed_reads_keep_older_comparison_numbers_and_respect_no_sample() -> Result<()> {
        for timed in [false, true] {
            let probe = address(&config()?)?.probe(0)?;
            let server = if timed {
                probe.listen_timed()?
            } else {
                probe.listen()?
            };
            let reader = thread::spawn(move || probe.read_timed());
            while !reader.is_finished() {
                if let Some(listener) = &server.timed {
                    send_updates(listener, |_| Ok(()))?;
                }
                server.publish_numbered(|| Some((17, Sample::default())))?;
                thread::sleep(Duration::from_millis(2));
            }
            let result = reader.join().unwrap();
            if timed {
                assert!(result.is_err());
            } else {
                assert_eq!(result?, (Some(17), None, Sample::default()));
            }
        }
        Ok(())
    }

    #[test]
    fn an_older_motion_recorder_provides_polls_without_a_comparison_id() -> Result<()> {
        let probe = address(&config()?)?.probe(0)?;
        let mut server = probe.listen()?;
        drop(server.numbered.take());
        let reader = thread::spawn(move || probe.read_numbered());
        while !reader.is_finished() {
            server.publish(|| Some(Sample::default()))?;
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(reader.join().unwrap()?, (None, Sample::default()));
        Ok(())
    }

    #[test]
    fn occupied_numbered_probe_can_fall_back_but_no_sample_is_final() -> Result<()> {
        for payload in [None, Some(&b"bad"[..]), Some(&b""[..])] {
            let probe = address(&config()?)?.probe(0)?;
            let occupied = bound(&probe.numbered)?;
            let server = probe.listen()?;
            assert!(server.numbered.is_none());
            let reader = thread::spawn(move || probe.read_numbered());
            while !reader.is_finished() {
                if let Some(payload) = payload {
                    send_updates(&occupied, |[packet, ..]| {
                        packet.extend_from_slice(payload);
                        Ok(())
                    })?;
                }
                server.publish(|| Some(Sample::default()))?;
                thread::sleep(Duration::from_millis(2));
            }
            let result = reader.join().unwrap();
            if payload == Some(&b""[..]) {
                assert!(result.is_err());
            } else {
                assert_eq!(result?, (None, Sample::default()));
            }
        }
        Ok(())
    }

    #[test]
    fn stalled_probe_endpoints_share_one_read_budget() -> Result<()> {
        let probe = address(&config()?)?.probe(0)?;
        let _server = probe.listen_timed()?;
        let start = Instant::now();
        assert!(probe.read_timed().is_err());
        assert!(start.elapsed() < Duration::from_secs(1));
        Ok(())
    }

    #[test]
    fn fresh_probe_read_succeeds_and_no_sample_never_replays_old_data() -> Result<()> {
        let probe = address(&config()?)?.probe(1)?;
        let server = probe.listen()?;
        let client = probe.clone();
        let reader = thread::spawn(move || client.read());
        while !reader.is_finished() {
            server.publish(|| Some(Sample::default()))?;
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(reader.join().unwrap()?, Sample::default());
        let one = connected(&probe.addr)?;
        let two = connected(&probe.addr)?;
        server.publish(|| None)?;
        for client in [one, two] {
            let error = probe.receive(client).unwrap_err();
            assert!(error.to_string().contains("unavailable"));
        }
        Ok(())
    }

    #[test]
    fn change_masks_require_both_exact_length_planes_in_one_packet() -> Result<()> {
        let probe = address(&config()?)?.probe(0)?;
        for len in [BYTES, SAMPLE_BYTES - 1, SAMPLE_BYTES + 1, MAX_PACKET + 20] {
            let (sender, client) =
                socketpair(AddressFamily::Unix, SockType::SeqPacket, None, FLAGS)?;
            send(sender.as_raw_fd(), &vec![0u8; len], MsgFlags::MSG_NOSIGNAL)?;
            assert!(probe.receive(client).is_err());
        }
        Ok(())
    }

    #[test]
    fn address_scopes_to_canonical_config_and_ordered_stream_identities() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = tempfile::NamedTempFile::new_in(&dir)?;
        let alias = dir.path().join("alias");
        symlink(path.path(), &alias)?;
        let mut cfg = config()?;
        let initial = Address::new(path.path(), &cfg)?.addr;
        let name = std::str::from_utf8(initial.as_abstract().unwrap())?;
        assert!(!name.contains('/') && !name.contains("private"));
        assert_ne!(initial, address(&cfg)?.addr);
        cfg.camera[0].name.push_str(" renamed");
        assert_eq!(initial, Address::new(&alias, &cfg)?.addr);
        let probe = Address::new(&alias, &cfg)?.probe(0)?.numbered;
        cfg.camera[0].codec = "h265".into();
        let changed = Address::new(&alias, &cfg)?;
        assert_ne!(initial, changed.addr);
        assert_ne!(probe, changed.probe(0)?.numbered);
        cfg.camera[0].codec = "h264".into();
        cfg.camera.reverse();
        assert_ne!(initial, Address::new(&alias, &cfg)?.addr);
        cfg.camera.reverse();
        cfg.camera[0].url.push('b');
        assert_ne!(initial, Address::new(&alias, &cfg)?.addr);
        // The same unframed URL, codec and ID bytes must not alias.
        cfg.camera[0].url = "rtsp://127.0.0.1/live".into();
        cfg.camera[1].id = "h265bc".into();
        let key = Address::new(&alias, &cfg)?.addr;
        let joined = |cfg: &Config| {
            format!(
                "{}{}{}",
                cfg.camera[0].url, cfg.camera[0].codec, cfg.camera[1].id
            )
        };
        let before = joined(&cfg);
        cfg.camera[0].url.push_str("h264");
        cfg.camera[0].codec = "h265".into();
        cfg.camera[1].id = "bc".into();
        assert_eq!(before, joined(&cfg));
        assert_ne!(key, Address::new(&alias, &cfg)?.addr);
        Ok(())
    }

    #[test]
    fn status_and_all_probes_reject_stale_logins_privately() -> Result<()> {
        let path = tempfile::NamedTempFile::new()?;
        let mut cfg = config()?;
        let anonymous = Address::new(path.path(), &cfg)?;
        cfg.username = "synthetic".into();
        cfg.password = "test-only".into();
        let running = Address::new(path.path(), &cfg)?;
        assert_ne!(anonymous.addr, running.addr);
        let status = running.listen()?;
        let detector = running.probe(0)?.listen_timed()?;
        cfg.camera[0].name.push_str(" renamed");
        for expected in [true, false, false] {
            let client = Address::new(path.path(), &cfg)?;
            assert_eq!(client.addr, running.addr);
            let probe = client.probe(0)?;
            let web = connected(&client.addr)?;
            let desktop = connected(&client.desktop)?;
            let capture = connected(&client.capture)?;
            let v1 = connected(&probe.addr)?;
            let v2 = connected(&probe.numbered)?;
            let v3 = connected(&probe.timed)?;
            status.publish(&snapshot(2))?;
            detector.publish_timed(|| Some((7, Duration::ZERO, Sample::default())))?;
            assert_eq!(
                probe
                    .receive_timed(v3, Instant::now() + TIMED_BUDGET)
                    .is_ok(),
                expected
            );
            assert_eq!(client.receive(web).is_ok(), expected);
            assert_eq!(client.receive(desktop).is_ok(), expected);
            assert_eq!(client.receive(capture).is_ok(), expected);
            assert_eq!(probe.receive(v1).is_ok(), expected);
            assert_eq!(
                probe
                    .receive_numbered(v2, Instant::now() + PREFERRED_BUDGET)
                    .is_ok(),
                expected
            );
            if expected {
                cfg.password.push('x');
            } else {
                cfg.password.pop();
                cfg.username.push('x');
            }
        }
        Ok(())
    }

    #[test]
    fn recording_policy_and_storage_changes_isolate_running_instances() -> Result<()> {
        let path = tempfile::NamedTempFile::new()?;
        let derive = |cfg: &Config| Address::new(path.path(), cfg).map(|address| address.addr);
        let mut cfg = config()?;
        let initial = derive(&cfg)?;
        cfg.motion_only = true;
        let motion = derive(&cfg)?;
        assert_ne!(motion, initial);
        cfg.store = Some("/synthetic/missing-store".into());
        let store = derive(&cfg)?;
        assert_ne!(store, motion);
        cfg.store_uuid = Some("0000-0123".into());
        let disk = derive(&cfg)?;
        assert_ne!(disk, store);
        cfg.retention_hours = Some(24);
        let day = derive(&cfg)?;
        assert_ne!(day, disk);
        cfg.retention_hours = Some(48);
        let inherited = derive(&cfg)?;
        assert_ne!(inherited, day);
        let mut override_rule = cfg.recording_default();
        override_rule.post_trigger_seconds = 30;
        cfg.recording
            .insert(cfg.camera[0].id.clone(), override_rule);
        assert_ne!(derive(&cfg)?, inherited);
        Ok(())
    }

    #[test]
    fn desktop_storage_fits_full_wall_and_is_excluded_from_the_original_protocol() -> Result<()> {
        let mut cfg = config()?;
        cfg.camera.resize(36, cfg.camera[0].clone());
        let addr = address(&cfg)?;
        let server = addr.listen()?;
        let mut full = snapshot(36);
        full.storage = Some(Storage {
            used_bytes: u64::MAX,
            budget_bytes: u64::MAX,
            available_bytes: u64::MAX,
            stale: false,
        });
        full.paused = Some(Pause::Buffer);
        let current = connected(&addr.capture)?;
        let web = connected(&addr.addr)?;
        let desktop = connected(&addr.desktop)?;
        server.publish(&full)?;
        let mut data = [0; MAX_PACKET + 1];
        let basic = receive_packet(&web, &mut data)?;
        assert_eq!(basic, serde_json::to_vec(&snapshot(36))?);
        assert_eq!(addr.receive(current)?, full);
        full.paused = None;
        assert_eq!(addr.receive(desktop)?, full);
        Ok(())
    }

    #[test]
    fn desktop_hit_clocks_are_optional_and_never_change_legacy_packets() -> Result<()> {
        let mut cfg = config()?;
        cfg.camera.resize(36, cfg.camera[0].clone());
        let mut addr = address(&cfg)?;
        addr.login = Login(Some([7; 32]));
        let server = addr.listen()?;
        let full = snapshot(36);
        let web = connected(&addr.addr)?;
        let old = connected(&addr.desktop)?;
        let new = connected(&addr.desktop)?;
        let current = connected(&addr.capture)?;
        let mut paused = full.clone();
        paused.paused = Some(Pause::Archive);
        let motion = MotionStatus {
            revision: [255; 16],
            mode: MotionMode::Timed(MotionMode::MAX_SECONDS),
        };
        let client = addr.clone();
        let reader = thread::spawn(move || client.wall_observation());
        while !reader.is_finished() {
            server.publish_motion(&paused, 1..=36, Some(motion))?;
            thread::sleep(Duration::from_millis(2));
        }
        let wall = reader.join().unwrap()?;
        assert_eq!(wall.motion, Some(motion));
        assert_eq!(wall.snapshot, paused);
        assert_eq!(wall.ticks, (1..=36).collect::<Vec<_>>());
        assert_eq!(addr.receive(old)?, full);
        assert_eq!(
            addr.receive_until(&web, Instant::now() + READ_BUDGET)?,
            full
        );
        assert!(receive_packet(&web, &mut [0; MAX_PACKET + 1]).is_err());
        let read = |fd| {
            addr.receive_observation(fd, Instant::now() + PREFERRED_BUDGET, false)
                .map(|report| (report.snapshot, report.ticks))
        };
        // Even a reader looking for extensions finds none on the v2 socket.
        let v2 = addr.receive_observation(new, Instant::now() + PREFERRED_BUDGET, true)?;
        assert_eq!(v2.snapshot, full);
        assert_eq!(v2.ticks, (1..=36).collect::<Vec<_>>());
        assert_eq!(v2.motion, None);
        assert_eq!(read(current)?, (paused, (1..=36).collect()));
        let client = connected(&addr.desktop)?;
        server.publish(&full)?;
        assert_eq!(read(client)?, (full.clone(), vec![]));
        // A partial extension cannot shift a stamp to another camera or
        // discard an otherwise valid status report.
        let short = connected(&addr.desktop)?;
        server
            .login
            .send_frames(server.desktop.as_ref().unwrap(), |[packet, clocks, ..]| {
                serde_json::to_writer(packet, &full)?;
                clocks.extend_from_slice(&99_u64.to_le_bytes());
                Ok(())
            })?;
        assert_eq!(read(short)?, (full, vec![]));
        Ok(())
    }

    #[test]
    fn motion_status_accepts_both_wall_formats_and_rejects_bad_extensions() -> Result<()> {
        let addr = address(&config()?)?;
        let full = snapshot(2);
        let read = |extra: &[&[u8]]| -> Result<WallObservation> {
            let (sender, client) =
                socketpair(AddressFamily::Unix, SockType::SeqPacket, None, FLAGS)?;
            let write = |bytes: &[u8]| send(sender.as_raw_fd(), bytes, MsgFlags::MSG_NOSIGNAL);
            write(&serde_json::to_vec(&full)?)?;
            write(&[0; 16])?;
            for packet in extra {
                write(packet)?;
            }
            drop(sender);
            let report =
                addr.receive_observation(client, Instant::now() + PREFERRED_BUDGET, true)?;
            assert_eq!(report.snapshot, full);
            assert_eq!(report.ticks, [0, 0]);
            Ok(report)
        };

        let status = |mode| MotionStatus {
            revision: [8; 16],
            mode,
        };
        let packet = |mode| serde_json::to_vec(&WallPacket::MotionV1(status(mode)));
        for mode in [
            MotionMode::Running,
            MotionMode::Paused,
            MotionMode::Timed(1),
        ] {
            let bytes = packet(mode)?;
            let basic = read(&[&bytes])?;
            assert_eq!(basic.motion, Some(status(mode)));
            let extended = read(&[b"ID", &bytes])?;
            assert_eq!(extended.motion, basic.motion);
        }
        let missing = read(&[])?;
        assert_eq!(missing.motion, None);
        let valid = packet(MotionMode::Running)?;
        for bad in [
            b"{".to_vec(),
            b"I?".to_vec(),
            serde_json::to_vec(&status(MotionMode::Running))?,
            packet(MotionMode::Timed(0))?,
            packet(MotionMode::Timed(MotionMode::MAX_SECONDS + 1))?,
        ] {
            assert_eq!(read(&[&bad, &valid])?, missing);
            assert_eq!(read(&[b"ID", &bad])?, read(&[b"ID"])?);
        }
        Ok(())
    }

    #[test]
    fn desktop_uses_the_basic_listener_if_another_peer_occupies_v2() -> Result<()> {
        for silent in [false, true] {
            let addr = address(&config()?)?;
            let other = bound(&addr.desktop)?;
            let mut server = addr.listen()?;
            server.capture = None;
            assert!(server.desktop.is_none());
            let client = addr.clone();
            let start = Instant::now();
            let reader = thread::spawn(move || client.desktop_snapshot());
            while !reader.is_finished() {
                if !silent {
                    send_updates(&other, |[packet, ..]| {
                        packet.extend_from_slice(b"invalid");
                        Ok(())
                    })?;
                }
                server.publish(&snapshot(2))?;
                thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(reader.join().unwrap()?, snapshot(2));
            assert!(start.elapsed() < Duration::from_secs(1));
        }
        Ok(())
    }

    #[test]
    fn resolved_address_does_not_reopen_the_config() -> Result<()> {
        let cfg = config()?;
        let file = tempfile::NamedTempFile::new()?;
        let path = file.path().canonicalize()?;
        let original = Address::new(&path, &cfg)?;
        file.close()?;
        assert_eq!(
            Address::from_resolved(&path, &cfg)?.desktop,
            original.desktop
        );
        Ok(())
    }

    #[test]
    fn desktop_distinguishes_zero_storage_from_a_legacy_recorder() -> Result<()> {
        let addr = address(&config()?)?;
        let mut server = addr.listen()?;
        let mut status = snapshot(2);
        status.storage = Some(Storage {
            used_bytes: 0,
            budget_bytes: 100,
            available_bytes: 0,
            stale: false,
        });
        server.capture = None;
        for legacy in [false, true] {
            if legacy {
                server.desktop = None;
            }
            let client = addr.clone();
            let reader = thread::spawn(move || client.desktop_snapshot());
            while !reader.is_finished() {
                server.publish(&status)?;
                thread::sleep(Duration::from_millis(2));
            }
            let actual = reader.join().unwrap()?;
            assert_eq!(actual.storage, if legacy { None } else { status.storage });
            assert_eq!(actual.cameras, status.cameras);
        }
        Ok(())
    }

    #[test]
    fn fresh_readers_share_an_update_and_listener_expires_on_drop() -> Result<()> {
        let mut cfg = config()?;
        cfg.camera.resize(36, cfg.camera[0].clone());
        let addr = address(&cfg)?;
        assert!(addr.snapshot().is_err());
        let server = addr.listen()?;
        assert!(addr.listen().is_err());
        let expected = snapshot(36);
        let readers: Vec<_> = (0..2)
            .map(|_| {
                let addr = addr.clone();
                thread::spawn(move || addr.snapshot())
            })
            .collect();
        while readers.iter().any(|reader| !reader.is_finished()) {
            server.publish(&expected)?;
            thread::sleep(Duration::from_millis(2));
        }
        for reader in readers {
            assert_eq!(reader.join().unwrap()?, expected);
        }
        drop(server);
        assert!(addr.snapshot().is_err());
        addr.listen()?;
        Ok(())
    }

    #[test]
    fn recorder_bounds_work_per_tick_and_ignores_dropped_readers() -> Result<()> {
        let addr = address(&config()?)?;
        let server = addr.listen()?;
        let mut readers = Vec::new();
        for _ in 0..=READERS_PER_TICK {
            let fd = endpoint()?;
            connect(fd.as_raw_fd(), &addr.addr)?;
            readers.push(fd);
        }
        readers.remove(0);
        let last = readers.pop().unwrap();
        assert!(server.publish(&snapshot(1)).is_err());
        server.publish(&snapshot(2))?;
        assert_eq!(
            recv(last.as_raw_fd(), &mut [0u8; 1], MsgFlags::MSG_DONTWAIT),
            Err(Errno::EAGAIN)
        );
        for reader in readers {
            assert_eq!(addr.receive(reader)?, snapshot(2));
        }
        let mut next = snapshot(2);
        next.cameras[0].state = State::Recording;
        next.cameras[1].last_motion = None;
        server.publish(&next)?;
        assert_eq!(addr.receive(last)?, next);
        Ok(())
    }

    #[test]
    fn rejects_oversized_malformed_and_mismatched_packets() -> Result<()> {
        let addr = address(&config()?)?;
        let mut oversized = serde_json::to_vec(&snapshot(2))?;
        oversized.resize(MAX_PACKET + 20, b' ');
        let mut extra_field = serde_json::to_value(snapshot(2))?;
        extra_field["unexpected"] = true.into();
        for packet in [
            oversized,
            serde_json::to_vec(&snapshot(1))?,
            serde_json::to_vec(&extra_field)?,
            b"{".to_vec(),
        ] {
            let (sender, client) =
                socketpair(AddressFamily::Unix, SockType::SeqPacket, None, FLAGS)?;
            send(sender.as_raw_fd(), &packet, MsgFlags::MSG_NOSIGNAL)?;
            assert!(addr.receive(client).is_err());
        }
        Ok(())
    }

    #[test]
    fn stalled_recorder_times_out() -> Result<()> {
        let addr = address(&config()?)?;
        let _server = addr.listen()?;
        let start = Instant::now();
        let error = addr.snapshot().unwrap_err();
        assert_eq!(error.downcast_ref::<Errno>(), Some(&Errno::EAGAIN));
        assert!(start.elapsed() < Duration::from_secs(1));
        Ok(())
    }
}

/// Desktop edits have a distinct endpoint. The telemetry and web paths
/// stay read-only and never deserialize commands.
pub mod desk;
