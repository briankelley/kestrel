use kestrel_wall::model::Config;

fn rejection(s: &str) -> String {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(tmp.path(), s).unwrap();
    let error = Config::load(tmp.path())
        .err()
        .expect("accepted invalid settings");
    format!("{error:#}")
}

#[test]
fn errors_do_not_echo_secrets_or_camera_urls() {
    let settings = include_str!("../cameras.example.toml");
    for input in [
        format!("password = 'secret-token\n{settings}"),
        settings.replace(
            "gate.example.invalid",
            "guest:secret-token@gate.example.invalid",
        ),
        settings.replace("rtsp://", "https://secret-token/"),
    ] {
        let message = rejection(&input);
        assert!(!message.contains("secret-token") && !message.contains("gate.example.invalid"));
    }
}

#[test]
fn unsafe_ids_and_empty_hosts_are_rejected() {
    let settings = include_str!("../cameras.example.toml");
    for id in ["..", "/tmp", "%01d", "a/b", "", "a b", "garage"] {
        rejection(&settings.replace("'gate'", &format!("'{id}'")));
    }
    rejection(&settings.replace("gate.example.invalid", ""));
    rejection(&settings.replace("gate.example.invalid", "bad host"));
}

#[test]
fn square_pixel_correction_only_applies_to_the_selected_camera() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let settings = include_str!("../cameras.example.toml");
    std::fs::write(
        file.path(),
        format!("{settings}\nforce_square_pixels = true\n"),
    )
    .unwrap();
    let cfg = Config::load(file.path()).unwrap();
    assert!(!cfg.camera[0].force_square_pixels);
    assert!(cfg.camera[1].force_square_pixels);
}

#[test]
fn plain_rtsp_with_a_login_requires_opt_in() {
    let cfg = Config::load(std::path::Path::new("cameras.example.toml")).unwrap();
    assert!(cfg.check_transport().is_ok());
    let mut cfg = cfg;
    cfg.username = "viewer".into();
    assert!(cfg.check_transport().is_err());
    cfg.allow_insecure_rtsp = true;
    assert!(cfg.check_transport().is_ok());
    cfg.allow_insecure_rtsp = false;
    for cam in &mut cfg.camera {
        cam.url = cam.url.replace("rtsp://", "rtsps://");
    }
    assert!(cfg.check_transport().is_ok());
}

#[test]
fn username_with_empty_password_sets_both_properties() {
    use gst::prelude::*;
    gst::init().unwrap();
    let mut cfg = Config::load(std::path::Path::new("cameras.example.toml")).unwrap();
    cfg.username = "viewer".into();
    let source = gst::ElementFactory::make("rtspsrc").build().unwrap();
    kestrel_wall::stream::configure(&source, &cfg, &cfg.camera[0]);
    assert_eq!(
        source.property::<Option<String>>("user-pw").as_deref(),
        Some("")
    );
}

#[test]
fn store_guard_needs_a_uuid_and_absolute_path() {
    let cameras = include_str!("../cameras.example.toml");
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        file.path(),
        format!("store='/srv/store'\nstore_uuid='1234-5678'\n{cameras}"),
    )
    .unwrap();
    let config = Config::load(file.path()).unwrap();
    assert_eq!(
        config.store.as_deref(),
        Some(std::path::Path::new("/srv/store"))
    );
    assert_eq!(config.store_uuid.as_deref(), Some("1234-5678"));
    for bad in ["", "../1234", "/dev/sda", "not a uuid"] {
        rejection(&format!(
            "store='/srv/store'\nstore_uuid='{bad}'\n{cameras}"
        ));
    }
    rejection(&format!("store_uuid='1234-5678'\n{cameras}"));
    rejection(&format!(
        "store='relative'\nstore_uuid='1234-5678'\n{cameras}"
    ));
}

#[test]
fn retention_is_explicit_and_motion_only() {
    let example = include_str!("../cameras.example.toml");
    for bad in [
        "retention_hours=72",
        "motion_only=true\nretention_hours=0",
        "motion_only=true\nretention_hours=8761",
    ] {
        rejection(&format!("{bad}\n{example}"));
    }
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        file.path(),
        format!("motion_only=true\nretention_hours=72\n{example}"),
    )
    .unwrap();
    let cfg = Config::load(file.path()).unwrap();
    assert!(cfg.motion_only);
    assert_eq!(cfg.retention_hours, Some(72));
}

#[test]
fn explicit_profile_is_bounded_before_desktop_startup() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("large.toml");
    let settings = include_str!("../cameras.example.toml");
    let mut split = format!("{settings}\n# private-comment ");
    split.push_str(&"x".repeat(1024 * 1024 - split.len()));
    split.push('é');
    std::fs::write(&path, split).unwrap();
    let err = kestrel_wall::model::Config::load(&path)
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("maximum 1 MiB") && !err.contains("private-comment"));
    std::fs::write(
        &path,
        format!("{settings}\n# private-comment {}", "x".repeat(1024 * 1024)),
    )
    .unwrap();
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_kestrel"))
        .arg("--sample")
        .arg(&path)
        .env("XDG_CONFIG_HOME", root.path())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .unwrap();
    assert!(!result.status.success());
    let message = String::from_utf8(result.stderr).unwrap();
    assert!(message.contains("maximum 1 MiB") && !message.contains("private-comment"));
}
