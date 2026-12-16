//! Keep blocking demux and teardown outside the viewer. The child sees a
//! recording descriptor and writes at most one bounded timestamp table to
//! an anonymous file. It never loads a profile or accepts a media path.
use super::times::{demux, MAX_SAMPLES};
use anyhow::{bail, ensure, Context, Result};
use nix::sys::memfd::{memfd_create, MFdFlags};
use std::{
    fs::File,
    io::{Read, Seek, Write},
    process::{Command, Stdio},
    thread,
    time::Duration,
};

const HEADER: &[u8] = b"KestrelPTS\0";
const REQUEST: &str = "KESTREL_FRAME_INDEX";

pub(crate) fn run() -> Result<()> {
    let request = std::env::var(REQUEST)?;
    // Also end a blocked helper if the viewer itself exits abruptly.
    thread::Builder::new().spawn(|| {
        thread::sleep(Duration::from_secs(4));
        std::process::exit(1);
    })?;
    let input = File::open("/proc/self/fd/0")?;
    ensure!(input.metadata()?.is_file(), "Invalid recording descriptor");
    let target = if request == "all" {
        None
    } else {
        Some(request.parse::<u64>()?)
    };
    gst::init()?;
    #[cfg(test)]
    if target == Some(u64::MAX) {
        return stalled_teardown(input);
    }
    let stamps = demux(&input, target)?;
    let mut output = std::io::stdout().lock();
    output.write_all(HEADER)?;
    output.write_all(&(stamps.len() as u32).to_le_bytes())?;
    for time in stamps {
        output.write_all(&time.to_le_bytes())?;
    }
    output.flush()?;
    Ok(())
}

#[cfg(test)]
fn stalled_teardown(file: File) -> Result<()> {
    use gst::prelude::*;
    let pipeline =
        gst::parse::launch("filesrc location=/proc/self/fd/0 ! fakesink name=out sync=false")?
            .downcast::<gst::Pipeline>()
            .unwrap();
    let (running, wait) = std::sync::mpsc::sync_channel(1);
    pipeline
        .by_name("out")
        .unwrap()
        .static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            file.lock().unwrap();
            running.send(()).unwrap();
            thread::sleep(Duration::from_secs(10));
            gst::PadProbeReturn::Remove
        })
        .context("No blocking probe")?;
    pipeline.set_state(gst::State::Playing)?;
    wait.recv_timeout(Duration::from_secs(2))?;
    pipeline.set_state(gst::State::Null)?;
    bail!("Expected a blocked shutdown")
}

// Keep the same plugin search path as the viewer without copying its
// credentials, display session or arbitrary environment into the helper.
pub(super) fn plugin_paths() -> impl Iterator<Item = (&'static str, std::ffi::OsString)> {
    [
        "GST_PLUGIN_SYSTEM_PATH_1_0",
        "GST_PLUGIN_SYSTEM_PATH",
        "GST_PLUGIN_PATH_1_0",
        "GST_PLUGIN_PATH",
    ]
    .into_iter()
    .filter_map(|name| std::env::var_os(name).map(|value| (name, value)))
}

pub(super) fn lookup(
    file: &File,
    target: Option<u64>,
    active: &dyn Fn() -> bool,
) -> Result<Vec<f64>> {
    let mut output = File::from(memfd_create("kestrel-pts", MFdFlags::MFD_CLOEXEC)?);
    let mut command = Command::new("/proc/self/exe");
    command
        .env_clear()
        .envs(plugin_paths())
        .env(
            REQUEST,
            target.map_or_else(|| "all".into(), |ns| ns.to_string()),
        )
        .stdin(file.try_clone()?)
        .stdout(output.try_clone()?)
        .stderr(Stdio::null());
    #[cfg(not(test))]
    command.arg("--kestrel-frame-index");
    #[cfg(test)]
    command.args(["--exact", "review::frames::worker::test_process", "--quiet"]);
    ensure!(active(), "Frame lookup canceled");
    let mut child = command.spawn()?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                ensure!(status.success() && active(), "Frame lookup failed");
                break;
            }
            Ok(None) if active() => thread::sleep(Duration::from_millis(10)),
            _ => {
                // The isolated supervisor owns the permit until reaping,
                // even if a kernel I/O wait delays delivery of SIGKILL.
                let _ = child.kill();
                child.wait()?;
                bail!("Frame lookup interrupted");
            }
        }
    }
    output.rewind()?;
    let mut data = Vec::new();
    output
        .take((MAX_SAMPLES * 8 + 1024) as u64)
        .read_to_end(&mut data)?;
    // libtest wraps the worker result in its own progress output.
    #[cfg(test)]
    let data = &data[data
        .windows(HEADER.len())
        .position(|s| s == HEADER)
        .context("Missing worker reply")?..];
    let mut reply = data
        .strip_prefix(HEADER)
        .context("Missing timestamp table")?;
    let mut count = [0; 4];
    reply.read_exact(&mut count)?;
    let count = u32::from_le_bytes(count) as usize;
    ensure!(
        (1..=MAX_SAMPLES).contains(&count),
        "Invalid timestamp count"
    );
    let mut stamps = Vec::with_capacity(count);
    for _ in 0..count {
        let mut ns = [0; 8];
        reply.read_exact(&mut ns)?;
        stamps.push(u64::from_le_bytes(ns) as f64 / 1e9);
    }
    Ok(stamps)
}

#[test]
fn test_process() -> Result<()> {
    if std::env::var_os(REQUEST).is_some() {
        run()?;
    }
    Ok(())
}
