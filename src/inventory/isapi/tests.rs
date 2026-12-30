use super::*;
use std::{
    io::{Read, Write},
    net::TcpListener,
    thread,
    time::{Duration, Instant},
};

fn camera(url: &str) -> Camera {
    Camera {
        id: "test".into(),
        name: "Test".into(),
        url: url.into(),
        codec: "h264".into(),
        force_square_pixels: false,
    }
}

#[test]
fn origin_and_channel_come_from_the_configured_private_stream() {
    let cam = camera("rtsps://172.16.1.2:8554/ISAPI/Streaming/Channels/202/?key=hidden");
    assert_eq!(portal(&cam).as_deref(), Some("https://172.16.1.2/"));
    assert_eq!(channel(&cam), Some(202));
    let cam = camera("rtsp://172.31.2.3/streaming/channels/101");
    assert!(supported(&cam));
    assert_eq!(portal(&cam).as_deref(), Some("http://172.31.2.3/"));
    assert_eq!(survey_origin(&cam).as_deref(), Some("https://172.31.2.3/"));
    for host in [
        "example.invalid",
        "192.0.2.1",
        "169.254.169.254",
        "127.0.0.1",
        "172.16.1.2@172.16.1.3",
        "172.16.1.2:99:88",
        "172.16.1.2:0",
        "172.16.1.2:80@attacker.invalid",
    ] {
        let url = format!("rtsp://{host}/Streaming/Channels/101");
        assert!(portal(&camera(&url)).is_none());
        assert!(!supported(&camera(&url)));
    }
    for path in [
        "video",
        "Streaming/Channels/100",
        "Streaming/Channels/+101",
        "Streaming/Channels/102/extra",
        "Streaming/Channels/../1",
    ] {
        assert!(!supported(&camera(&format!("rtsp://172.16.1.2/{path}"))));
    }
}

const INFO: &str = r#"<DeviceInfo xmlns="urn:example"><serialNumber>HIDDEN</serialNumber><model>CAM-2</model><firmwareVersion>V2.3.4</firmwareVersion></DeviceInfo>"#;
const STREAM: &str = "<StreamingChannel><id>202</id><Video><videoInputChannelID>2</videoInputChannelID><videoCodecType>H.265</videoCodecType><videoResolutionWidth>1920</videoResolutionWidth><videoResolutionHeight>1080</videoResolutionHeight></Video></StreamingChannel>";
const MOTION: &str = "<MotionDetection><enabled>false</enabled><MotionDetectionLayout><sensitivityLevel>0</sensitivityLevel><Grid><columnGranularity>16</columnGranularity><rowGranularity>12</rowGranularity><gridMap>HIDDEN</gridMap></Grid></MotionDetectionLayout></MotionDetection>";
const IMAGE: &str = "<ImageChannel><id>2</id><Color><brightnessLevel>50</brightnessLevel><saturationLevel>35</saturationLevel><contrastLevel>105</contrastLevel></Color><Sharpness><SharpnessLevel>40</SharpnessLevel></Sharpness><powerLineFrequency>60</powerLineFrequency><noSuchControl>HIDDEN</noSuchControl></ImageChannel>";

#[test]
fn only_approved_fields_and_matching_channels_are_reported() {
    let reading = survey(202, |path| {
        Ok(Some(
            match path {
                "System/deviceInfo" => INFO,
                "Streaming/channels/202" => STREAM,
                "System/Video/inputs/channels/2/motionDetection" => MOTION,
                "Image/channels/2" => IMAGE,
                _ => return Err("unexpected route"),
            }
            .into(),
        ))
    })
    .unwrap();
    let survey = reading.survey;
    assert_eq!(survey.model, "CAM-2");
    assert_eq!(survey.codec, "h265");
    assert_eq!((survey.width, survey.height), (1920, 1080));
    assert_eq!(
        survey.motion,
        Some(Motion {
            enabled: false,
            columns: 16,
            rows: 12,
            sensitivity: Some(0)
        })
    );
    assert_eq!(survey.image, ["Color", "Sharpness", "PowerLineFrequency"]);
    assert_eq!(
        reading.levels,
        [("Brightness", 50), ("Saturation", 35), ("Sharpness", 40)]
    );
    assert!(!serde_json::to_string(&survey).unwrap().contains("HIDDEN"));
}

#[test]
fn partial_readings_and_wrong_channel_replies_stay_off_disk() {
    let mut replies = [Some(INFO), Some(STREAM), None, None].into_iter();
    let partial = survey(202, |_| Ok(replies.next().unwrap().map(str::to_owned))).unwrap();
    assert!(partial.survey.motion.is_none() && partial.survey.image.is_empty());
    let dir = tempfile::tempdir().unwrap();
    let mut full = [INFO, STREAM, MOTION, IMAGE].into_iter();
    let full = survey(202, |_| Ok(full.next().map(str::to_owned))).unwrap();
    let saved = save_complete(
        full,
        dir.path(),
        "fixture".into(),
        super::super::finish_save,
    );
    assert_eq!(saved.state, SaveState::Saved);
    let partial = save_complete(
        partial,
        dir.path(),
        "fixture".into(),
        super::super::finish_save,
    );
    assert_eq!(partial.state, SaveState::Partial);
    let folder = super::super::directory(dir.path(), false).unwrap().unwrap();
    assert_eq!(
        super::super::existing(&folder, "fixture").unwrap(),
        Some(saved.survey)
    );
    for (a, b) in [
        (STREAM.replace("202", "203"), IMAGE.into()),
        (STREAM.replace(">2<", ">3<"), IMAGE.into()),
        (STREAM.into(), IMAGE.replace(">2<", ">3<")),
    ] {
        let mut replies = [INFO.into(), a, MOTION.into(), b].into_iter();
        assert_eq!(survey(202, |_| Ok(replies.next())).err(), Some(MISMATCH));
    }
}

#[test]
fn out_of_range_motion_preserves_other_details_and_the_last_complete_survey() {
    use super::super::{finish_save, load_at};
    let dir = tempfile::tempdir().unwrap();
    let read = |motion: &str| {
        let mut replies = [INFO, STREAM, motion, IMAGE].into_iter();
        let result = survey(202, |_| Ok(replies.next().map(str::to_owned))).unwrap();
        save_complete(result, dir.path(), "test".into(), finish_save)
    };
    let valid = MOTION
        .replace(">16<", ">256<")
        .replace(">12<", ">1<")
        .replace(">0<", ">100<");
    let complete = read(&valid);
    assert_eq!(complete.state, SaveState::Saved);
    for invalid in [
        MOTION.replace(">12<", ">257<"),
        MOTION.replace(">12<", ">0<"),
        MOTION.replace(">16<", ">257<"),
        MOTION.replace(">16<", ">0<"),
        MOTION.replace(">0<", ">101<"),
    ] {
        let partial = read(&invalid);
        assert_eq!(partial.state, SaveState::Partial);
        assert!(partial.survey.motion.is_none());
        assert_eq!(partial.survey.codec, "h265");
        assert_eq!((partial.survey.width, partial.survey.height), (1920, 1080));
        assert_eq!(partial.survey.image, complete.survey.image);
        assert_eq!(partial.levels, complete.levels);
        assert_eq!(
            load_at(dir.path(), "test").unwrap().as_ref(),
            Some(&complete.survey)
        );
    }
}

#[test]
fn unconfirmed_replace_reloads_the_active_snapshot_without_claiming_durability() {
    use super::super::{finish_save, load_at};
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let reading = |when| {
        let mut full = [INFO, STREAM, MOTION, IMAGE].into_iter();
        let mut result = survey(202, |_| Ok(full.next().map(str::to_owned))).unwrap();
        result.survey.observed_at = when;
        result
    };
    let save = |at| save_complete(reading(at), state, "test".into(), finish_save);
    let first = save(100);
    assert_eq!(first.state, SaveState::Saved);
    assert_eq!(save(99).state, SaveState::NotSaved);
    assert_eq!(load_at(state, "test").unwrap(), Some(first.survey));
    let second = save_complete(reading(101), state, "test".into(), |_, _| {
        anyhow::bail!("Simulated directory sync failure")
    });
    let active = load_at(state, "test").unwrap();
    assert_eq!(active, Some(second.survey));
    assert_eq!(second.state, SaveState::Unconfirmed(active));

    // A replaced directory can leave the renamed snapshot visible only
    // through the retired descriptor. The UI must clear its cached copy.
    let retired = save_complete(reading(102), state, "test".into(), |state, folder| {
        std::fs::rename(state.join("kestrel/devices"), state.join("retired"))?;
        finish_save(state, folder)
    });
    assert_eq!(retired.state, SaveState::Unconfirmed(None));
    assert_eq!(load_at(state, "test").unwrap(), None);
}

#[test]
fn bad_input_stays_private_and_no_more_requests_follow_a_denial() {
    let mut calls = 0;
    let error = survey(101, |_| {
        calls += 1;
        Err("denied")
    })
    .err();
    assert_eq!(error, Some("denied"));
    assert_eq!(calls, 1);
    for text in [
        "<DeviceInfo>HIDDEN".to_string(),
        "<!DOCTYPE DeviceInfo><DeviceInfo/>".to_string(),
        format!("<DeviceInfo>{}</DeviceInfo>", "<n/>".repeat(4100)),
    ] {
        assert_eq!(xml(&text, "DeviceInfo").err(), Some(INVALID));
    }
}

pub(super) fn fixture_password() -> String {
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).unwrap();
    format!("{:032x}", u128::from_ne_bytes(random))
}

fn exchange(responses: Vec<String>, password: &str) -> (Result<Option<String>>, Vec<String>) {
    exchange_with(responses, |url| {
        transport::loopback(url, "fixture", password)
    })
}

fn exchange_with<T>(responses: Vec<String>, get: impl FnOnce(&str) -> T) -> (T, Vec<String>) {
    assert!(
        std::path::Path::new("/usr/bin/curl").is_file(),
        "Install curl at /usr/bin/curl to exercise the camera survey"
    );
    let server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!(
        "http://{}/ISAPI/System/deviceInfo",
        server.local_addr().unwrap()
    );
    server.set_nonblocking(true).unwrap();
    let worker = thread::spawn(move || {
        let mut requests = vec![];
        let deadline = Instant::now() + Duration::from_secs(5);
        for response in responses {
            let mut client = loop {
                if let Ok((client, _)) = server.accept() {
                    break client;
                }
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(3));
            };
            client.set_nonblocking(false).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut data = Vec::new();
            while !data.ends_with(b"\r\n\r\n") && data.len() < 4096 {
                let mut buf = [0; 512];
                let n = client.read(&mut buf).unwrap();
                assert_ne!(n, 0);
                data.extend_from_slice(&buf[..n]);
            }
            requests.push(String::from_utf8(data).unwrap());
            client.write_all(response.as_bytes()).unwrap();
        }
        requests
    });
    let reading = get(&url);
    (reading, worker.join().unwrap())
}

#[test]
fn loopback_digest_get_never_sends_a_clear_password_or_follows_a_redirect() {
    let challenge = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"test\", nonce=\"abc\", algorithm=SHA-256, qop=\"auth\"\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
    let ok = format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{INFO}",
        INFO.len()
    );
    let marker = fixture_password();
    let password = format!(r#"{marker}\"value"#);
    let (result, requests) = exchange(vec![challenge.into(), ok], &password);
    assert_eq!(result.as_ref().ok().and_then(|s| s.as_deref()), Some(INFO));
    assert!(requests
        .iter()
        .all(|r| r.starts_with("GET /ISAPI/System/deviceInfo ") && !r.contains(&marker)));
    assert!(!requests[0].contains("Authorization:"));
    // Verify what curl received after unescaping the config, including
    // the literal backslash and quote in the fixture password.
    use sha2::{Digest, Sha256};
    let auth = requests[1]
        .lines()
        .find_map(|line| line.strip_prefix("Authorization: Digest "))
        .unwrap();
    let fields: std::collections::HashMap<_, _> = auth
        .split(',')
        .filter_map(|field| field.trim().split_once('='))
        .map(|(key, value)| (key, value.trim_matches('"')))
        .collect();
    let hash = |text: &str| format!("{:x}", Sha256::digest(text));
    // Build the server's RFC 7616 A1 from the original test data.
    // Encode the two special bytes independently of the string passed
    // to curl so that a mistake in that string cannot change both sides.
    let a1 = Sha256::new()
        .chain_update(b"fixture:test:")
        .chain_update(marker.as_bytes())
        .chain_update(b"\\\"value")
        .finalize();
    let request = hash("GET:/ISAPI/System/deviceInfo");
    let (count, nonce) = (fields["nc"], fields["cnonce"]);
    assert_eq!(fields["username"], "fixture");
    assert_eq!(
        fields["response"],
        hash(&format!("{a1:x}:abc:{count}:{nonce}:auth:{request}"))
    );
    let basic = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"test\"\r\nConnection: close\r\n\r\n";
    assert!(exchange(vec![basic.into()], &password)
        .0
        .unwrap_err()
        .contains("denied"));
    let redirect = "HTTP/1.1 302 Found\r\nLocation: /other\r\nConnection: close\r\n\r\n";
    assert!(exchange(vec![redirect.into()], &password)
        .0
        .unwrap_err()
        .contains("redirect"));
}

#[test]
fn plaintext_survey_never_connects_or_exposes_a_login() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!(
        "http://{}/ISAPI/System/deviceInfo",
        listener.local_addr().unwrap()
    );
    listener.set_nonblocking(true).unwrap();
    assert!(transport::get(&url, "fixture", &fixture_password()).is_err());
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn unsupported_logins_are_refused_before_process_launch() {
    let password = fixture_password();
    let multiline = format!("{password}\nnext");
    for (user, pw) in [
        ("u:name", &password),
        ("user", &multiline),
        ("user\r", &password),
    ] {
        let failure = transport::get("https://127.0.0.1:1/", user, pw).unwrap_err();
        assert!(failure.contains("format") && !failure.contains(&password));
    }
}

pub(super) fn assert_anonymous(headers: &str, marker: &str) {
    assert!(!headers.contains(marker));
    assert!(!headers.to_ascii_lowercase().contains("\nauthorization:"));
}

fn anonymous_page(reply: String) -> Result<transport::Response> {
    // An empty username must omit the login even with a nonempty password.
    let marker = fixture_password();
    let (response, requests) = exchange_with(vec![reply], |url| {
        transport::page(url, "", &marker, transport::WriteMode::LegacyHttp)
    });
    assert_eq!(requests.len(), 1);
    assert_anonymous(&requests[0], &marker);
    response
}

#[test]
fn a_large_etag_never_consumes_the_xml_budget() {
    let xml = format!("<i>{}</i>", "x".repeat(64 * 1024 - 7));
    for n in [256, 257, 16384] {
        let tag = format!("\"{}\"", "z".repeat(n - 2));
        let reply = format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\nETag: {tag}\r\n\r\n{xml}", xml.len());
        let response = anonymous_page(reply).unwrap();
        assert_eq!(response.text.len(), xml.len());
        assert!(response.text == xml);
        assert_eq!(response.revision, (n == 256).then_some(tag));
    }
    let oversized = "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 65537\r\n\r\n";
    let response = anonymous_page(oversized.into());
    assert_eq!(response.err(), Some(INVALID));
}

#[test]
fn unsupported_settings_are_distinct_from_connection_failure() {
    for status in [404, 405, 501] {
        let reply = format!(
            "HTTP/1.1 {status} Unsupported\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
        );
        let response = anonymous_page(reply);
        assert_eq!(response.err(), Some(controls::UNSUPPORTED));
    }
}
