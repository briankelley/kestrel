//! One disposable decoder per demanded, recorder-backed camera. A blocked
//! GStreamer transition must not hold a connection needed by the recorder.
//! Only the parent has the recorder channel and grants each new connection.
use super::{run, try_decoders, wanted, Config, Exit, Recorder, Slot, MAX_JPEG};
use anyhow::{ensure, Context, Result};
use nix::sys::{
    prctl,
    signal::Signal,
    socket::{getsockopt, sockopt::PeerCredentials},
};
use nix::{
    sys::time::TimeValLike,
    time::{clock_gettime, ClockId},
};
use std::{
    cell::Cell,
    io::{Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

const OPEN: u8 = 1;
const POLL: u8 = 2;
const IDLE: u8 = 3;
const RETRY: u8 = 4;
const REFUSED: u8 = 5;
const ACTIVE: u8 = 4;
const LIMIT: usize = 8 << 20;
// Longer than the five-second camera TCP timeout. A healthy decoder sends
// polls during negotiation and keyframe waits, even with no JPEG available.
const RESPONSE: Duration = Duration::from_secs(8);

struct Worker(Child);
impl Drop for Worker {
    fn drop(&mut self) {
        // Keep the slot occupied until all camera descriptors are closed.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn packet(mut socket: &UnixStream, limit: usize) -> Result<Vec<u8>> {
    let mut length = [0; 4];
    socket.read_exact(&mut length)?;
    let n = u32::from_le_bytes(length) as usize;
    ensure!(n <= limit, "Oversized preview message");
    let mut data = vec![0; n];
    socket.read_exact(&mut data)?;
    Ok(data)
}

fn send(mut socket: &UnixStream, bytes: &[u8]) -> Result<()> {
    socket.write_all(&u32::try_from(bytes.len())?.to_le_bytes())?;
    socket.write_all(bytes)?;
    Ok(())
}

// Project only the requested input. No paths, passwords or URLs in process
// arguments, environment variables, disk files or diagnostics.
fn input(cfg: &Config, index: usize) -> Result<String> {
    let cam = &cfg.camera[index];
    let data = toml::to_string(&serde_json::json!({
        "username": cfg.username, "password": cfg.password,
        "allow_insecure_rtsp": cfg.allow_insecure_rtsp,
        "camera": [{"id":"preview", "name":"Preview", "url":cam.url,
                    "codec":cam.codec, "force_square_pixels":cam.force_square_pixels}]
    }))?;
    ensure!(data.len() <= LIMIT, "Preview input too large");
    Ok(data)
}

pub(super) fn supervise(
    cfg: &Config,
    camera: usize,
    shared: &Weak<Mutex<Slot>>,
    recorder: &Recorder,
) -> Result<Exit> {
    if !wanted(shared) || !recorder.allows(camera, false) {
        return Ok(Exit::Retry);
    }
    let (channel, peer) = UnixStream::pair()?;
    channel.set_read_timeout(Some(RESPONSE))?;
    channel.set_write_timeout(Some(RESPONSE))?;
    let _worker = Worker(
        Command::new("/proc/self/exe")
            .arg("--kestrel-live-preview")
            .stdin(Stdio::from(OwnedFd::from(peer)))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );
    send(&channel, input(cfg, camera)?.as_bytes())?;
    // If the worker dies while closing, its last camera response might
    // have been a credential refusal. Don't immediately repeat the login.
    Ok(
        serve(&channel, shared, |opening| recorder.allows(camera, opening))
            .unwrap_or(Exit::Uncertain),
    )
}

fn stop(mut channel: &UnixStream, reason: Exit) -> Exit {
    // Give rtspsrc a chance to send TEARDOWN before reaping the helper.
    if channel.write_all(&[0]).is_ok() {
        let _ = channel.read_exact(&mut [0]);
    }
    reason
}

// Instant has no portable wire format. Sample Linux's common monotonic
// clock so time spent suspended in either process counts against freshness.
fn nanos() -> Result<i64> {
    Ok(clock_gettime(ClockId::CLOCK_MONOTONIC)?.num_nanoseconds())
}

fn receive(mut channel: &UnixStream) -> Result<(i64, Vec<u8>)> {
    let mut stamp = [0; 8];
    channel.read_exact(&mut stamp)?;
    Ok((i64::from_le_bytes(stamp), packet(channel, MAX_JPEG)?))
}

fn serve(
    mut channel: &UnixStream,
    shared: &Weak<Mutex<Slot>>,
    grant: impl Fn(bool) -> bool,
) -> Result<Exit> {
    loop {
        let mut request = [0];
        channel.read_exact(&mut request)?;
        match request[0] {
            IDLE => return Ok(Exit::Idle),
            RETRY => return Ok(Exit::Retry),
            REFUSED => return Ok(Exit::Refused),
            OPEN | POLL => (),
            _ => anyhow::bail!("Invalid preview request"),
        }
        let opening = request[0] == OPEN;
        let frames = if opening {
            [(0, Vec::new()), (0, Vec::new())]
        } else {
            [receive(channel)?, receive(channel)?]
        };
        let Some(slot) = shared.upgrade() else {
            return Ok(stop(channel, Exit::Idle));
        };
        if !grant(opening) {
            return Ok(stop(channel, Exit::Retry));
        }
        let demand = {
            let mut slot = slot.lock().ok().context("Unavailable preview")?;
            if slot.requested.elapsed() >= super::IDLE {
                drop(slot);
                return Ok(stop(channel, Exit::Idle));
            }
            let mut mask = ACTIVE;
            let now = Instant::now();
            let stamp = nanos()?;
            for (index, (out, (captured, data))) in slot.outputs.iter_mut().zip(frames).enumerate()
            {
                if !data.is_empty() && out.pending.is_some() {
                    let elapsed = stamp
                        .checked_sub(captured)
                        .context("Invalid frame timestamp")?;
                    let age = Duration::from_nanos(elapsed.try_into()?);
                    if age < super::STALE {
                        out.publish_at(&data, now.checked_sub(age).context("Invalid frame age")?)
                            .context("Cannot publish preview")?;
                    }
                }
                if out.pending.is_some() {
                    mask |= 1 << index;
                }
            }
            mask
        };
        channel.write_all(&[demand])?;
    }
}

fn exchange(mut channel: &UnixStream, shared: &Mutex<Slot>, opening: bool) -> Result<()> {
    let requested = Instant::now();
    if opening {
        channel.write_all(&[OPEN])?;
    } else {
        let frames = shared
            .lock()
            .ok()
            .context("Missing preview")?
            .outputs
            .each_mut()
            .map(|o| o.frame.take());
        channel.write_all(&[POLL])?;
        for frame in frames {
            let stamp = match &frame {
                Some((at, _)) => nanos()? - i64::try_from(at.elapsed().as_nanos())?,
                None => 0,
            };
            channel.write_all(&stamp.to_le_bytes())?;
            send(channel, frame.as_ref().map_or(&[], |(_, f)| &f.jpeg[..]))?;
        }
    }
    let mut mask = [0];
    channel.read_exact(&mut mask)?;
    ensure!(mask[0] & ACTIVE != 0, "Preview stopped");
    let mut slot = shared.lock().ok().context("Missing preview")?;
    let now = Instant::now();
    // A descheduled child must not open a connection on a stale reply.
    ensure!(
        !opening || requested.elapsed() < Duration::from_secs(1),
        "Preview grant expired"
    );
    slot.requested = now;
    for (i, out) in slot.outputs.iter_mut().enumerate() {
        if opening {
            out.frame = None;
            out.pending = None;
        }
        if mask[0] & (1 << i) != 0 {
            out.pending.get_or_insert(now);
        } else {
            out.pending = None;
        }
    }
    Ok(())
}

pub(crate) fn child() -> Result<()> {
    // The socket pair was created by the supervising thread. Check its peer
    // after setting the death signal to cover a parent exit during exec.
    prctl::set_pdeathsig(Signal::SIGKILL)?;
    let mut channel = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    let peer = getsockopt(&channel, PeerCredentials)?;
    ensure!(
        peer.pid() == nix::unistd::getppid().as_raw()
            && peer.uid() == nix::unistd::geteuid().as_raw(),
        "No preview supervisor"
    );
    channel.set_read_timeout(Some(RESPONSE))?;
    channel.set_write_timeout(Some(RESPONSE))?;
    let data = packet(&channel, LIMIT)?;
    let cfg = Config::parse(std::str::from_utf8(&data)?)?;
    ensure!(cfg.camera.len() == 1, "Expected one input");
    cfg.check_transport()?;
    gst::init()?;
    let shared = Arc::new(Mutex::new(Slot::new()));
    let weak = Arc::downgrade(&shared);
    let hardware = super::hardware(&cfg, 0);
    let last = Cell::new(None::<Instant>);
    let poll = |opening: bool| {
        // The bus can emit hundreds of messages during negotiation.
        if !opening
            && last
                .get()
                .is_some_and(|at| at.elapsed() < Duration::from_millis(25))
        {
            return true;
        }
        last.set(Some(Instant::now()));
        exchange(&channel, &shared, opening).is_ok()
    };
    let exit = try_decoders(hardware, &weak, |hw| {
        run(&cfg, 0, None, &weak, hw, Some(&poll))
    })
    .unwrap_or(Exit::Retry);
    channel.write_all(&[match exit {
        Exit::Idle => IDLE,
        Exit::Retry | Exit::Uncertain => RETRY,
        Exit::Refused => REFUSED,
    }])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_receives_only_the_selected_camera_and_no_archive_location() -> Result<()> {
        let mut cfg = Config::load(std::path::Path::new("cameras.example.toml"))?;
        cfg.store = Some("/unused".into());
        cfg.camera[1].force_square_pixels = true;
        let text = input(&cfg, 1)?;
        let selected = Config::parse(&text)?;
        assert_eq!(selected.camera.len(), 1);
        assert_eq!(selected.camera[0].url, cfg.camera[1].url);
        assert_eq!(selected.camera[0].codec, cfg.camera[1].codec);
        assert!(selected.camera[0].force_square_pixels);
        assert!(selected.store.is_none() && !text.contains(&cfg.camera[0].url));
        Ok(())
    }

    #[test]
    fn preview_messages_are_bounded_and_refusal_backoff_survives_worker_loss() -> Result<()> {
        let (left, mut right) = UnixStream::pair()?;
        right.write_all(&u32::MAX.to_le_bytes())?;
        assert!(packet(&left, MAX_JPEG).is_err());
        let now = Instant::now();
        assert!(
            matches!(Exit::Uncertain.after_close(now), super::super::State::Retry(at)
            if at == now + super::super::REFUSAL_RETRY)
        );
        Ok(())
    }

    #[test]
    fn demand_and_frames_cross_the_socket_but_a_revoked_grant_cannot_publish() -> Result<()> {
        let parent = Arc::new(Mutex::new(Slot::new()));
        parent.lock().unwrap().outputs[1].pending = Some(Instant::now());
        let (server, mut client) = UnixStream::pair()?;
        for socket in [&server, &client] {
            socket.set_read_timeout(Some(Duration::from_secs(3)))?;
        }
        let weak = Arc::downgrade(&parent);
        let handle = std::thread::spawn(move || {
            let steps = Cell::new(0);
            serve(&server, &weak, |opening| {
                let n = steps.get();
                assert_eq!(opening, n == 0);
                steps.set(n + 1);
                n < 3
            })
        });
        let worker = Mutex::new(Slot::new());
        worker.lock().unwrap().outputs[0]
            .publish(b"previous decoder")
            .unwrap();
        exchange(&client, &worker, true)?;
        {
            let mut slot = worker.lock().unwrap();
            assert!(slot.outputs[0].pending.is_none() && slot.outputs[1].pending.is_some());
            slot.outputs[1].publish(b"expired").unwrap();
            slot.outputs[1].frame.as_mut().unwrap().0 = Instant::now() - super::super::STALE;
        }
        exchange(&client, &worker, false)?;
        assert!(parent.lock().unwrap().outputs[1].frame.is_none());
        {
            let mut slot = worker.lock().unwrap();
            assert!(slot.outputs[0].frame.is_none());
            assert!(slot.outputs[1].pending.is_some());
            slot.outputs[1].publish(b"first").unwrap();
        }
        exchange(&client, &worker, false)?;
        parent.lock().unwrap().outputs[1].pending = Some(Instant::now());
        worker.lock().unwrap().outputs[1].publish(b"stale").unwrap();
        assert!(exchange(&client, &worker, false).is_err());
        client.write_all(&[RETRY])?;
        assert!(matches!(handle.join().unwrap()?, Exit::Retry));
        assert_eq!(
            parent.lock().unwrap().outputs[1]
                .frame
                .as_ref()
                .unwrap()
                .1
                .jpeg,
            &b"first"[..]
        );
        Ok(())
    }
}
