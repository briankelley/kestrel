//! Small local requests to the existing recorder writer. Never accept paths,
//! SQL or media here. Both processes authenticate the peer's Unix uid.
use super::*;
use crate::model::stream_identity;
use std::{
    collections::VecDeque,
    fs::{self, File},
    io,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
    path::PathBuf,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Action {
    // Do not create a hold through a recorder without guarded release.
    #[serde(rename = "BookmarkV2")]
    Bookmark {
        generation: [u8; 16],
        camera: usize,
        start: f64,
        end: f64,
        title: String,
        protect: bool,
    },
    Protect {
        id: i64,
        generation: [u8; 16],
    },
    Release {
        id: i64,
        generation: [u8; 16],
        activation: [u8; 16],
    },
    Remove {
        id: i64,
        generation: [u8; 16],
    },
    /// Change only the temporary override seen in the matching wall report.
    SetMotion {
        revision: [u8; 16],
        mode: MotionMode,
        sent_us: i64,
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
    HoldChanged,
    Unavailable,
    Invalid,
    Failed,
    NoMotionSamples,
}
impl Answer {
    pub fn message(self) -> &'static str {
        match self {
            Self::Saved => "Saved.",
            Self::Missing => "This selection is no longer available. Refresh the list.",
            Self::Changed => {
                "The recorder or archive changed. Review the updated list before trying again."
            }
            Self::HoldChanged => {
                "Protection changed. Check the refreshed bookmark before confirming release again."
            }
            Self::Unavailable => {
                "The GPU worker or model is unavailable. Check the local installation."
            }
            Self::Invalid => "Check the camera, time range and settings.",
            Self::Failed => "Could not save. Check recorder storage.",
            Self::NoMotionSamples => crate::model::Classifier::NO_SAMPLES,
        }
    }
}

// The store remains private even before login and across separate service
// and desktop sessions. A pathname socket there prevents foreign users
// filling the accept queue before we can check peer credentials.
struct Endpoint {
    directory: File,
    path: PathBuf,
}
impl Endpoint {
    fn open(cfg: &Config, listen: bool) -> Result<Self> {
        let location = crate::storage::Location::for_recorder(cfg)?;
        let dir = location.media().join(".kestrel-control");
        if listen {
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e.into()),
            }
        }
        let directory = File::options()
            .read(true)
            .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW).bits())
            .open(&dir)?;
        let info = directory.metadata()?;
        ensure!(
            info.uid() == Uid::effective().as_raw() && info.mode() & 0o777 == 0o700,
            "Private control directory required"
        );
        // Keep the address below sun_path even for a long recording path.
        let path = PathBuf::from(format!(
            "/proc/self/fd/{}/{}",
            directory.as_raw_fd(),
            name(cfg)?
        ));
        Ok(Self { directory, path })
    }

    fn address(&self) -> Result<UnixAddr> {
        Ok(UnixAddr::new(self.path.as_path())?)
    }

    fn client(cfg: &Config) -> Result<OwnedFd> {
        let endpoint = Self::open(cfg, false)?;
        let client = connected(&endpoint.address()?)?;
        check_peer(&client)?;
        Ok(client)
    }
}

fn name(cfg: &Config) -> Result<String> {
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
    Ok(format!("edit-v1-{:x}", hash.finalize()))
}

/// A timeout is not a cancellation. The recorder owns this connection
/// through the end of the write transaction. A reply or close is a fence
/// after which the viewer can safely reload the affected settings or bookmarks.
pub struct Pending(OwnedFd);
pub enum Confirmation {
    Done(Answer),
    Pending(Pending),
}

/// The connection failed before the recorder could receive any edit.
#[derive(Debug)]
pub struct NotSent;

impl std::fmt::Display for NotSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Could not connect to the recorder. Change not sent.")
    }
}

impl Pending {
    /// A single nonblocking receive. Never wait on storage or the recorder.
    pub fn poll(&self) -> Option<Result<Answer>> {
        let mut data = [0; 64];
        match recv(self.0.as_raw_fd(), &mut data, MsgFlags::MSG_DONTWAIT) {
            Ok(size) => Some(serde_json::from_slice(&data[..size]).map_err(Into::into)),
            Err(Errno::EAGAIN | Errno::EINTR) => None,
            Err(e) => Some(Err(e.into())),
        }
    }
}

pub fn confirm(cfg: &Config, action: &Action) -> Result<Confirmation> {
    request(cfg, action, Duration::from_secs(4))
}

#[derive(Serialize, Deserialize)]
enum Query {
    // Mixed versions keep review and export, but neither desktop can
    // infer a safe release capability from the old barrier.
    BookmarkBarrierV2,
}

/// A viewer that exited may have lost its pending socket. Wait for the
/// same serial recorder to finish earlier writes before enabling retries.
/// This does not imply that the earlier edit succeeded. Read the list next.
pub fn bookmarks_settled(cfg: &Config) -> bool {
    matches!(
        request(cfg, &Query::BookmarkBarrierV2, Duration::from_secs(4)),
        Ok(Confirmation::Done(Answer::Saved))
    )
}

fn request(cfg: &Config, action: &impl Serialize, wait: Duration) -> Result<Confirmation> {
    let client = Endpoint::client(cfg).context(NotSent)?;
    let packet = serde_json::to_vec(action)?;
    ensure!(packet.len() <= MAX_PACKET, "Edit too long");
    let written = send(client.as_raw_fd(), &packet, MsgFlags::MSG_NOSIGNAL)?;
    ensure!(written == packet.len(), "Incomplete edit");
    let mut data = [0; 64];
    match packet_until(&client, &mut data, Instant::now() + wait) {
        Ok(bytes) => Ok(Confirmation::Done(serde_json::from_slice(bytes)?)),
        Err(_) => Ok(Confirmation::Pending(Pending(client))),
    }
}

/// Run on a background thread. Losing a reply does not imply a failed save.
pub fn change(cfg: &Config, action: &Action) -> Result<Answer> {
    match confirm(cfg, action)? {
        Confirmation::Done(answer) => Ok(answer),
        Confirmation::Pending(_) => anyhow::bail!("Recorder did not confirm the change"),
    }
}

pub struct Desk {
    socket: OwnedFd,
    endpoint: Endpoint,
    inode: u64,
    waiting: VecDeque<(OwnedFd, Instant)>,
}

impl Drop for Desk {
    fn drop(&mut self) {
        let path = &self.endpoint.path;
        if path
            .symlink_metadata()
            .is_ok_and(|m| m.ino() == self.inode && m.file_type().is_socket())
        {
            let _ = fs::remove_file(path);
        }
    }
}

impl Desk {
    pub fn listen(cfg: &Config) -> Result<Self> {
        let endpoint = Endpoint::open(cfg, true)?;
        // Only the listener holding this directory lock can retire a stale
        // socket after a crash. Never follow links or remove a regular file.
        endpoint.directory.try_lock()?;
        match endpoint.path.symlink_metadata() {
            Ok(m) => {
                ensure!(
                    m.file_type().is_socket() && m.uid() == Uid::effective().as_raw(),
                    "Unexpected control socket"
                );
                fs::remove_file(&endpoint.path)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        let socket = bound(&endpoint.address()?)?;
        let inode = endpoint.path.symlink_metadata()?.ino();
        Ok(Self {
            socket,
            endpoint,
            inode,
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
        // The writer calls next_edit synchronously, after the previous
        // transaction has committed or rolled back. A read barrier never
        // invokes the edit callback or touches the catalog itself.
        let status = match serde_json::from_slice(&data[..size]) {
            Ok(action) => apply(action),
            Err(_) if serde_json::from_slice::<Query>(&data[..size]).is_ok() => Answer::Saved,
            Err(_) => Answer::Invalid,
        };
        if let Ok(packet) = serde_json::to_vec(&status) {
            let _ = send(peer.as_raw_fd(), &packet, MsgFlags::MSG_NOSIGNAL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Result<(tempfile::TempDir, Config)> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(
            "[[camera]]\nid='cam'\nname='cam'\nurl='rtsp://127.0.0.1/live'\ncodec='h264'",
        )?;
        cfg.store = Some(temp.path().join("store"));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(cfg.store.as_ref().unwrap())?;
        Ok((temp, cfg))
    }

    #[test]
    fn private_control_socket_reclaims_only_its_own_stale_socket() -> Result<()> {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let (_temp, cfg) = fixture()?;
        let endpoint = Endpoint::open(&cfg, true)?;
        let stale = bound(&endpoint.address()?)?;
        drop(stale);
        let desk = Desk::listen(&cfg)?;
        assert!(Desk::listen(&cfg).is_err());
        assert!(Endpoint::client(&cfg).is_ok());
        drop(desk);
        assert!(!endpoint.path.exists());
        let other = cfg.store.as_ref().unwrap().join("keep");
        fs::write(&other, b"keep")?;
        symlink(&other, &endpoint.path)?;
        assert!(Desk::listen(&cfg).is_err());
        assert_eq!(fs::read(&other)?, b"keep");
        fs::remove_file(&endpoint.path)?;
        endpoint
            .directory
            .set_permissions(fs::Permissions::from_mode(0o755))?;
        assert!(Desk::listen(&cfg).is_err());
        Ok(())
    }

    #[test]
    fn a_timeout_preserves_the_same_edit_until_reply_or_cancellation() -> Result<()> {
        let (_temp, cfg) = fixture()?;
        for edit in [
            Action::Classify {
                camera: 0,
                threshold: Some(55),
            },
            Action::Bookmark {
                generation: [7; 16],
                camera: 0,
                start: 1.,
                end: 2.,
                title: "Door".into(),
                protect: true,
            },
        ] {
            let failed = confirm(&cfg, &edit).err().context("No listener")?;
            assert!(failed.is::<NotSent>());
            for cancelled in [false, true] {
                let mut desk = Desk::listen(&cfg)?;
                let Confirmation::Pending(pending) =
                    request(&cfg, &edit, Duration::from_millis(10))?
                else {
                    anyhow::bail!("Unprocessed change appeared complete");
                };
                assert!(pending.poll().is_none());
                if !cancelled {
                    desk.next_edit(|action| {
                        assert_eq!(action, edit);
                        assert!(pending.poll().is_none());
                        Answer::Saved
                    });
                }
                drop(desk);
                let reply = pending.poll().context("Lost completion")?;
                if cancelled {
                    assert!(!reply.unwrap_err().is::<NotSent>());
                } else {
                    assert_eq!(reply?, Answer::Saved);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn bookmark_barrier_follows_a_previous_viewers_abandoned_edit() -> Result<()> {
        let (_temp, cfg) = fixture()?;
        let mut desk = Desk::listen(&cfg)?;
        let prior = Action::Bookmark {
            generation: [5; 16],
            camera: 0,
            start: 2.,
            end: 5.,
            title: "Door".into(),
            protect: true,
        };
        let wait = Duration::from_millis(10);
        let Confirmation::Pending(lost) = request(&cfg, &prior, wait)? else {
            anyhow::bail!("Previous edit did not wait");
        };
        drop(lost);
        let Confirmation::Pending(barrier) = request(&cfg, &Query::BookmarkBarrierV2, wait)? else {
            anyhow::bail!("Barrier completed early");
        };
        let mut edits = 0;
        desk.next_edit(|action| {
            assert_eq!(action, prior);
            assert!(barrier.poll().is_none());
            edits += 1;
            Answer::Saved
        });
        assert_eq!(edits, 1);
        assert!(barrier.poll().is_none());
        desk.next_edit(|_| panic!("A read barrier cannot apply an edit"));
        assert_eq!(barrier.poll().context("Missing barrier")??, Answer::Saved);
        drop(desk);
        assert!(!bookmarks_settled(&cfg));
        Ok(())
    }

    #[test]
    fn unbound_bookmark_edits_are_rejected() {
        for request in [
            r#"{"Bookmark":{"camera":0,"start":1,"end":2,"title":"Door","protect":true}}"#,
            r#"{"Protect":{"id":1,"protect":false}}"#,
            r#"{"Remove":{"id":1}}"#,
            r#"{"Protect":{"id":1,"protect":true,"generation":[0]}}"#,
        ] {
            assert!(serde_json::from_str::<Action>(request).is_err());
        }
    }

    #[test]
    fn only_guarded_releases_cross_the_bookmark_protocol() -> Result<()> {
        let generation = [1_u8; 16];
        for protect in [true, false] {
            let legacy =
                serde_json::json!({"Protect":{"id":4,"generation":generation,"protect":protect}});
            assert!(serde_json::from_value::<Action>(legacy).is_err());
        }
        let missing = serde_json::json!({"Release":{"id":4,"generation":generation}});
        assert!(serde_json::from_value::<Action>(missing).is_err());
        assert!(serde_json::from_str::<Query>(r#""BookmarkBarrier""#).is_err());
        let edit = Action::Release {
            id: 4,
            generation,
            activation: [7; 16],
        };
        let packet = serde_json::to_vec(&edit)?;
        assert_eq!(serde_json::from_slice::<Action>(&packet)?, edit);
        Ok(())
    }

    #[test]
    fn an_older_recorder_cannot_create_a_hold_it_cannot_release() -> Result<()> {
        // The first desktop protocol rejected unknown fields. Even if the
        // store still has a generation after a downgrade, the request fails.
        #[derive(Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        enum Legacy {
            Bookmark {
                camera: usize,
                start: f64,
                end: f64,
                title: String,
                protect: bool,
            },
        }
        let edit = Action::Bookmark {
            generation: [7; 16],
            camera: 0,
            start: 1.,
            end: 2.,
            title: "Door".into(),
            protect: true,
        };
        let packet = serde_json::to_vec(&edit)?;
        assert_eq!(serde_json::from_slice::<Action>(&packet)?, edit);
        assert!(serde_json::from_slice::<Legacy>(&packet).is_err());
        Ok(())
    }

    #[test]
    fn command_requires_its_own_profile_and_a_silent_peer_never_blocks() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(
            "[[camera]]\nid='cam'\nname='cam'\nurl='rtsp://127.0.0.1/live'\ncodec='h264'",
        )?;
        cfg.store = Some(temp.path().join("long-store".repeat(14)));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(cfg.store.as_ref().unwrap())?;
        let mut desk = Desk::listen(&cfg)?;
        let _silent = Endpoint::client(&cfg)?;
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
