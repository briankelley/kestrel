//! Small local requests to the existing recorder writer. Never accept paths,
//! SQL or media here. Both processes authenticate the peer's Unix uid.
use super::*;
use crate::model::stream_identity;
use std::collections::VecDeque;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Action {
    Bookmark {
        camera: usize,
        start: f64,
        end: f64,
        title: String,
        protect: bool,
    },
    Protect {
        id: i64,
        generation: [u8; 16],
        protect: bool,
    },
    Remove {
        id: i64,
        generation: [u8; 16],
    },
    Classify {
        camera: usize,
        threshold: Option<u8>,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Answer {
    Saved,
    Missing,
    Changed,
    Unavailable,
    Invalid,
    Failed,
}
impl Answer {
    pub fn message(self) -> &'static str {
        match self {
            Self::Saved => "Saved.",
            Self::Missing => "This selection is no longer available. Refresh the list.",
            Self::Changed => {
                "The recorder or archive changed. Review the updated list before trying again."
            }
            Self::Unavailable => {
                "The GPU worker or model is unavailable. Check the local installation."
            }
            Self::Invalid => "Check the camera, time range and settings.",
            Self::Failed => "Could not save. Check recorder storage.",
        }
    }
}

fn address(cfg: &Config) -> Result<UnixAddr> {
    let mut hash = Sha256::new();
    hash.update(Uid::effective().as_raw().to_be_bytes());
    let path = cfg.store.as_ref().context("Recording is not configured")?;
    hash.update(path.as_os_str().as_bytes());
    hash.update([0]);
    hash.update(cfg.store_uuid.as_deref().unwrap_or(""));
    for camera in &cfg.camera {
        hash.update([0]);
        hash.update(&camera.id);
        hash.update(stream_identity(camera));
    }
    Ok(UnixAddr::new_abstract(
        format!("kestrel-desktop-v1-{:x}", hash.finalize()).as_bytes(),
    )?)
}

/// Run on a background thread. Losing a reply does not imply that a save
/// failed. The caller must refresh before retrying an uncertain operation.
pub fn change(cfg: &Config, action: &Action) -> Result<Answer> {
    let client = connected(&address(cfg)?)?;
    check_peer(&client)?;
    let packet = serde_json::to_vec(action)?;
    ensure!(packet.len() <= MAX_PACKET, "Edit too long");
    let written = send(client.as_raw_fd(), &packet, MsgFlags::MSG_NOSIGNAL)?;
    ensure!(written == packet.len(), "Incomplete edit");
    let mut data = [0; 64];
    let bytes = packet_until(&client, &mut data, Instant::now() + Duration::from_secs(4))?;
    Ok(serde_json::from_slice(bytes)?)
}

pub struct Desk {
    socket: OwnedFd,
    waiting: VecDeque<(OwnedFd, Instant)>,
}
impl Desk {
    pub fn listen(cfg: &Config) -> Result<Self> {
        Ok(Self {
            socket: bound(&address(cfg)?)?,
            waiting: VecDeque::new(),
        })
    }

    /// One command at most per pass. A connected but silent peer cannot
    /// delay recording or another request.
    pub fn next_edit(&mut self, apply: impl FnOnce(Action) -> Answer) {
        if self.waiting.len() < 8 {
            if let Ok(fd) = accept4(&self.socket, FLAGS) {
                if check_peer(&fd).is_ok() {
                    self.waiting.push_back((fd, Instant::now()));
                }
            }
        }
        let Some((peer, start)) = self.waiting.pop_front() else {
            return;
        };
        if start.elapsed() >= Duration::from_secs(2) {
            return;
        }
        let mut data = [0; MAX_PACKET + 1];
        let size = match recv(peer.as_raw_fd(), &mut data, MsgFlags::empty()) {
            Ok(n) if (1..=MAX_PACKET).contains(&n) => n,
            Err(Errno::EAGAIN) => {
                self.waiting.push_back((peer, start));
                return;
            }
            _ => return,
        };
        let status = serde_json::from_slice(&data[..size])
            .map(apply)
            .unwrap_or(Answer::Invalid);
        if let Ok(packet) = serde_json::to_vec(&status) {
            let _ = send(peer.as_raw_fd(), &packet, MsgFlags::MSG_NOSIGNAL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unbound_bookmark_edits_are_rejected() {
        for request in [
            r#"{"Protect":{"id":1,"protect":false}}"#,
            r#"{"Remove":{"id":1}}"#,
            r#"{"Protect":{"id":1,"protect":true,"generation":[0]}}"#,
        ] {
            assert!(serde_json::from_str::<Action>(request).is_err());
        }
    }

    #[test]
    fn command_requires_its_own_profile_and_a_silent_peer_never_blocks() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(
            "[[camera]]\nid='cam'\nname='cam'\nurl='rtsp://127.0.0.1/live'\ncodec='h264'",
        )?;
        cfg.store = Some(temp.path().to_owned());
        let mut desk = Desk::listen(&cfg)?;
        let _silent = connected(&address(&cfg)?)?;
        let edit = Action::Classify {
            camera: 0,
            threshold: Some(55),
        };
        let mut other = cfg.clone();
        other.camera[0].url.push('2');
        assert!(change(&other, &edit).is_err());
        let input = edit.clone();
        let worker = std::thread::spawn(move || change(&cfg, &input));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !worker.is_finished() && Instant::now() < deadline {
            desk.next_edit(|action| {
                assert_eq!(action, edit);
                Answer::Saved
            });
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(worker.join().unwrap()?, Answer::Saved);
        Ok(())
    }
}
