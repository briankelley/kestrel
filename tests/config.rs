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
