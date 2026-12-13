//! Exercise the installed viewer's import path without a desktop, decoder or recorder.
use std::{fs, io::Write, process::Command};

#[test]
fn offline_survey_belongs_to_one_config_and_one_stream() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = tmp.path().join("cameras.toml");
    let link = tmp.path().join("launch");
    // A live launch must reject this transport. Import has no camera or display dependency.
    let contents = format!(
        "username='viewer'\n{}",
        include_str!("../cameras.example.toml")
    );
    fs::write(&cfg, &contents).unwrap();
    std::os::unix::fs::symlink(&cfg, &link).unwrap();
    let mut file = tempfile::NamedTempFile::new_in(tmp.path()).unwrap();
    file.write_all(br#"{"observed_at":1700000000,"model":"CAM-A","firmware":"V1.2","width":640,"height":480,"codec":"h264","image":[]}"#).unwrap();
    let run = |config: &std::path::Path, id: &str| {
        Command::new(env!("CARGO_BIN_EXE_kestrel"))
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env("XDG_STATE_HOME", tmp.path())
            .arg(config)
            .args(["--import-device", id])
            .arg(file.path())
            .output()
            .unwrap()
    };
    let devices = tmp.path().join("kestrel/devices");
    let invalid = run(&link, "unknown-camera");
    assert!(!invalid.status.success());
    assert!(!String::from_utf8_lossy(&invalid.stderr).contains("unknown-camera"));
    assert!(!devices.exists());
    assert!(run(&link, "gate").status.success());
    assert!(run(&cfg, "gate").status.success());
    assert_eq!(devices.read_dir().unwrap().count(), 1);
    let first = devices.read_dir().unwrap().next().unwrap().unwrap().path();
    let data = fs::read_to_string(first).unwrap();
    assert!(!data.contains("gate") && !data.contains("rtsp") && !data.contains("viewer"));
    assert!(run(&cfg, "garage").status.success());
    fs::write(&cfg, contents.replace("/stream", "/other")).unwrap();
    assert!(run(&cfg, "gate").status.success());
    assert_eq!(devices.read_dir().unwrap().count(), 3);
}
