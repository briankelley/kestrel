//! Read-only recorder status and per-camera change masks for testing zones.
//! Linux abstract sockets go away with the listener.
//! Each client waits for a fresh update. The recorder never reads a request.
//! The desktop can read a second, optional packet of hit clocks.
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
const BINDING_BYTES: usize = 16 + 32;
const _: () = assert!(NUMBERED_BYTES + BINDING_BYTES <= MAX_PACKET);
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
    cameras: usize,
}

pub struct Server {
    login: Login,
    listener: OwnedFd,
    desktop: Option<OwnedFd>,
    cameras: usize,
}

/// One camera's draft-zone data, independent of the status channel.
#[derive(Clone)]
pub struct Probe {
    login: Login,
    addr: UnixAddr,
    numbered: UnixAddr,
}

pub struct ProbeServer {
    login: Login,
    listener: OwnedFd,
    numbered: Option<OwnedFd>,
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

/// No allocation or payload work until the first verified reader. A missing
/// sample closes all pending readers for this tick without sending a packet.
fn send_updates(
    listener: &OwnedFd,
    encode: impl FnOnce(&mut Vec<u8>, &mut Vec<u8>) -> Result<()>,
) -> Result<()> {
    let mut encode = Some(encode);
    let mut packet = Vec::new();
    let mut clocks = Vec::new();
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
            encode(&mut packet, &mut clocks)?;
            ensure!(
                packet.len().max(clocks.len()) <= MAX_PACKET,
                "Recorder packet too large"
            );
        }
        for bytes in [&packet, &clocks] {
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
        self.send_frames(listener, |packet, _| encode(packet))
    }

    fn send_frames(
        &self,
        listener: &OwnedFd,
        encode: impl FnOnce(&mut Vec<u8>, &mut Vec<u8>) -> Result<()>,
    ) -> Result<()> {
        send_updates(listener, |packet, clocks| {
            encode(packet, clocks)?;
            for packet in [packet, clocks] {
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
            desktop: UnixAddr::new_abstract(format!("kestrel-activity-v2-{key}").as_bytes())?,
            cameras,
        })
    }

    pub fn listen(&self) -> Result<Server> {
        Ok(Server {
            login: self.login,
            listener: bound(&self.addr)?,
            desktop: bound(&self.desktop).ok(),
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
        let start = Instant::now();
        connected(&self.desktop)
            .and_then(|client| self.receive_observation(client, start + PREFERRED_BUDGET))
            .or_else(|_| {
                Ok((
                    self.receive_until(&connected(&self.addr)?, start + READ_BUDGET)?,
                    Vec::new(),
                ))
            })
    }

    fn receive_observation(
        &self,
        client: OwnedFd,
        deadline: Instant,
    ) -> Result<(Snapshot, Vec<u64>)> {
        let snapshot = self.receive_until(&client, deadline)?;
        let mut data = [0u8; MAX_PACKET + 1];
        let clocks = packet_until(&client, &mut data, deadline)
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
        Ok((snapshot, clocks))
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
        ticks: impl Iterator<Item = u64>,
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
        if let Some(desktop) = &self.desktop {
            self.login.send_frames(desktop, |packet, clocks| {
                serde_json::to_writer(packet, snapshot)?;
                for tick in ticks.take(self.cameras + 1) {
                    clocks.extend_from_slice(&tick.to_le_bytes());
                }
                ensure!(
                    clocks.is_empty() || clocks.len() == 8 * self.cameras,
                    "Wrong clock count"
                );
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
        })
    }

    /// Call off the UI thread. The only payload is two packed change masks.
    pub fn read(&self) -> Result<Sample> {
        self.receive(connected(&self.addr)?)
    }

    /// A detector can report the same comparison across several polls.
    /// Older recorders have masks but no identity for de-duplicating them.
    pub fn read_numbered(&self) -> Result<(Option<u64>, Sample)> {
        let start = Instant::now();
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
    fn numbered_comparisons_share_the_sample_with_legacy_readers() -> Result<()> {
        let probe = address(&config()?)?.probe(0)?;
        let server = probe.listen()?;
        server.publish_numbered(|| panic!("No active readers"))?;
        let v1 = connected(&probe.addr)?;
        let v2 = connected(&probe.numbered)?;
        let mut sample = Sample::default();
        sample.current[2] = 17;
        server.publish_numbered(|| Some((0x102030405060708, sample)))?;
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
                    send_updates(&occupied, |packet, _| {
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
        let _server = probe.listen()?;
        let start = Instant::now();
        assert!(probe.read_numbered().is_err());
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
    fn status_and_both_probes_reject_stale_logins_privately() -> Result<()> {
        let path = tempfile::NamedTempFile::new()?;
        let mut cfg = config()?;
        let anonymous = Address::new(path.path(), &cfg)?;
        cfg.username = "synthetic".into();
        cfg.password = "test-only".into();
        let running = Address::new(path.path(), &cfg)?;
        assert_ne!(anonymous.addr, running.addr);
        let status = running.listen()?;
        let detector = running.probe(0)?.listen()?;
        cfg.camera[0].name.push_str(" renamed");
        for expected in [true, false, false] {
            let client = Address::new(path.path(), &cfg)?;
            assert_eq!(client.addr, running.addr);
            let probe = client.probe(0)?;
            let web = connected(&client.addr)?;
            let desktop = connected(&client.desktop)?;
            let v1 = connected(&probe.addr)?;
            let v2 = connected(&probe.numbered)?;
            status.publish(&snapshot(2))?;
            detector.publish_numbered(|| Some((7, Sample::default())))?;
            assert_eq!(client.receive(web).is_ok(), expected);
            assert_eq!(client.receive(desktop).is_ok(), expected);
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
        assert_ne!(derive(&cfg)?, day);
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
        let web = connected(&addr.addr)?;
        let desktop = connected(&addr.desktop)?;
        server.publish(&full)?;
        let mut data = [0; MAX_PACKET + 1];
        let basic = receive_packet(&web, &mut data)?;
        assert_eq!(basic, serde_json::to_vec(&snapshot(36))?);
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
        server.publish_observation(&full, 1..=36)?;
        assert_eq!(addr.receive(old)?, full);
        assert_eq!(
            addr.receive_until(&web, Instant::now() + READ_BUDGET)?,
            full
        );
        assert!(receive_packet(&web, &mut [0; MAX_PACKET + 1]).is_err());
        let read = |fd| addr.receive_observation(fd, Instant::now() + PREFERRED_BUDGET);
        assert_eq!(read(new)?, (full.clone(), (1..=36).collect()));
        let client = connected(&addr.desktop)?;
        server.publish(&full)?;
        assert_eq!(read(client)?, (full.clone(), vec![]));
        // A partial extension cannot shift a stamp to another camera or
        // discard an otherwise valid status report.
        let short = connected(&addr.desktop)?;
        server
            .login
            .send_frames(server.desktop.as_ref().unwrap(), |packet, clocks| {
                serde_json::to_writer(packet, &full)?;
                clocks.extend_from_slice(&99_u64.to_le_bytes());
                Ok(())
            })?;
        assert_eq!(read(short)?, (full, vec![]));
        Ok(())
    }

    #[test]
    fn desktop_uses_the_basic_listener_if_another_peer_occupies_v2() -> Result<()> {
        for silent in [false, true] {
            let addr = address(&config()?)?;
            let other = bound(&addr.desktop)?;
            let server = addr.listen()?;
            assert!(server.desktop.is_none());
            let client = addr.clone();
            let start = Instant::now();
            let reader = thread::spawn(move || client.desktop_snapshot());
            while !reader.is_finished() {
                if !silent {
                    send_updates(&other, |packet, _| {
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
