//! Read-only recorder status. Linux abstract sockets go away with the listener.
//! Each client waits for one fresh packet. The recorder never reads a request.
use crate::model::Config;
use anyhow::{ensure, Result};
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
};

const MAX_PACKET: usize = 4096;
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
}

#[derive(Clone)]
pub struct Address {
    addr: UnixAddr,
    cameras: usize,
}

pub struct Server {
    listener: OwnedFd,
    cameras: usize,
}

fn endpoint() -> Result<OwnedFd> {
    Ok(socket(
        AddressFamily::Unix,
        SockType::SeqPacket,
        FLAGS,
        None,
    )?)
}

fn check_peer(fd: &OwnedFd) -> Result<()> {
    ensure!(
        getsockopt(fd, PeerCredentials)?.uid() == Uid::effective().as_raw(),
        "Unexpected recorder status peer"
    );
    Ok(())
}

impl Address {
    pub fn new(config_path: &Path, config: &Config) -> Result<Self> {
        let cameras = config.camera.len();
        ensure!((1..=36).contains(&cameras), "Invalid camera count");
        let mut hash = Sha256::new();
        let mut field = |bytes: &[u8]| {
            hash.update((bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        };
        field(&Uid::effective().as_raw().to_be_bytes());
        field(config_path.canonicalize()?.as_os_str().as_bytes());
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
        if let Some(uuid) = &config.store_uuid {
            field(uuid.as_bytes());
        }
        if let Some(hours) = config.retention_hours {
            field(&hours.to_be_bytes());
        }
        for camera in &config.camera {
            field(camera.id.as_bytes());
            field(camera.url.as_bytes());
        }
        let name = format!("kestrel-activity-v1-{:x}", hash.finalize());
        Ok(Self {
            addr: UnixAddr::new_abstract(name.as_bytes())?,
            cameras,
        })
    }

    pub fn listen(&self) -> Result<Server> {
        let listener = endpoint()?;
        bind(listener.as_raw_fd(), &self.addr)?;
        listen(&listener, Backlog::new(16)?)?;
        Ok(Server {
            listener,
            cameras: self.cameras,
        })
    }

    /// Call off the UI thread. A full queue fails immediately. Only the single
    /// packet receive can block, so a stalled peer cannot extend the timeout.
    pub fn snapshot(&self) -> Result<Snapshot> {
        let client = endpoint()?;
        connect(client.as_raw_fd(), &self.addr)?;
        self.receive(client)
    }

    fn receive(&self, client: OwnedFd) -> Result<Snapshot> {
        check_peer(&client)?;
        shutdown(client.as_raw_fd(), Shutdown::Write)?;
        setsockopt(&client, ReceiveTimeout, &TimeVal::milliseconds(750))?;
        fcntl(&client, FcntlArg::F_SETFL(OFlag::empty()))?;
        // One extra byte distinguishes an oversized packet with a valid prefix.
        let mut data = [0u8; MAX_PACKET + 1];
        let n = recv(client.as_raw_fd(), &mut data, MsgFlags::empty())?;
        ensure!((1..=MAX_PACKET).contains(&n), "Invalid status packet size");
        let snapshot: Snapshot = serde_json::from_slice(&data[..n])
            .map_err(|_| anyhow::anyhow!("Invalid recorder status"))?;
        ensure!(snapshot.cameras.len() == self.cameras, "Wrong status count");
        Ok(snapshot)
    }
}

impl Server {
    /// Called from the capture loop. Encode at most once and only on demand.
    pub fn publish(&self, snapshot: &Snapshot) -> Result<()> {
        ensure!(snapshot.cameras.len() == self.cameras, "Wrong status count");
        let mut packet = Vec::new();
        for _ in 0..READERS_PER_TICK {
            let client = match accept4(&self.listener, FLAGS) {
                Ok(client) => client,
                Err(Errno::EAGAIN) => break,
                Err(Errno::EINTR | Errno::ECONNABORTED) => continue,
                Err(err) => return Err(err.into()),
            };
            if check_peer(&client).is_err() {
                continue;
            }
            if packet.is_empty() {
                serde_json::to_writer(&mut packet, snapshot)?;
                ensure!(packet.len() <= MAX_PACKET, "Recorder status too large");
            }
            // SOCK_SEQPACKET sends atomically. Disconnected or slow clients
            // miss this update without affecting capture or other readers.
            let _ = send(
                client.as_raw_fd(),
                &packet,
                MsgFlags::MSG_NOSIGNAL | MsgFlags::MSG_DONTWAIT,
            );
        }
        Ok(())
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
        }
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
        cfg.camera.reverse();
        assert_ne!(initial, Address::new(&alias, &cfg)?.addr);
        cfg.camera.reverse();
        cfg.camera[0].url.push('b');
        assert_ne!(initial, Address::new(&alias, &cfg)?.addr);
        // Identical concatenation of ID/URL bytes, different field boundaries.
        cfg.camera[1].id.remove(0);
        assert_ne!(initial, Address::new(&alias, &cfg)?.addr);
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
