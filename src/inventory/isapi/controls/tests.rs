use super::*;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::mpsc,
    thread,
    time::Duration,
};

const IMAGE: &str = r#"<ImageChannel xmlns="urn:test">
    <id>1</id><Color><brightnessLevel unit="pct"> 30 </brightnessLevel><contrastLevel>70</contrastLevel></Color>
    <!-- preserve \slashes\ and "quotes" -->
    <Extension mode="1">A &amp; B</Extension>
</ImageChannel>"#;
const CAP: &str = r#"<ImageChannel xmlns="urn:test"><Color><brightnessLevel min="0" max="100" step="5"/></Color></ImageChannel>"#;
const GRID: &str = r#"<MotionDetection><enabled>false</enabled><regionType>grid</regionType>
<Grid><rowGranularity>2</rowGranularity><columnGranularity>10</columnGranularity></Grid>
<MotionDetectionLayout><sensitivityLevel>40</sensitivityLevel><layout>
<gridMap>807F4000</gridMap></layout></MotionDetectionLayout></MotionDetection>"#;
const GRID_CAP: &str = r#"<MotionDetection><enabled opt="true,false"/><MotionDetectionLayout>
<sensitivityLevel min="0" max="100" step="20"/><layout><gridMap/></layout></MotionDetectionLayout></MotionDetection>"#;

fn parse(section: Section, xml: &str, caps: &str) -> Result<Page> {
    Page::parse(section, 101, [0; 32], xml.to_owned(), caps.to_owned())
}

#[test]
fn image_patches_only_the_authorized_scalar_and_preserves_unknown_xml() {
    let page = parse(Section::Image, IMAGE, CAP).unwrap();
    assert_eq!(page.fields().len(), 1);
    let mut draft = page.draft();
    assert!(page.edit(&draft).is_err());
    for invalid in [
        "99",
        "105",
        "-1",
        "0<evil/>",
        "50\n",
        "0005",
        "9999999999999",
    ] {
        draft.values[0] = invalid.to_owned();
        assert!(page.edit(&draft).is_err());
    }
    draft.values[0] = "45".into();
    assert_eq!(page.edit(&draft).unwrap(), IMAGE.replace(" 30 ", " 45 "));
    draft.values.push("20".into());
    assert!(page.edit(&draft).is_err());
}

#[test]
fn unsafe_and_unrelated_settings_are_not_editable() {
    for bad in [
        IMAGE.replace("<id>1", "<id>2"),
        IMAGE.replace("<id>", "<id>1</id><id>"),
        IMAGE.replace("<Color>", "<Color/><Color>"),
        IMAGE.replace("<Color>", "<Color xmlns='urn:foreign'>"),
        IMAGE.replace(" 30 ", "<tag>30</tag>"),
        format!("<!DOCTYPE x [<!ENTITY a 'hello'>]>{IMAGE}"),
    ] {
        assert!(parse(Section::Image, &bad, CAP).is_err());
    }
    assert!(parse(
        Section::Image,
        IMAGE,
        &CAP.replace("step=\"5\"", "step=\"0\"")
    )
    .is_err());
    assert!(parse(Section::Image, IMAGE, &CAP.replace("100", "4294967295")).is_err());
    assert!(parse(Section::Image, IMAGE, "<MotionDetection/>").is_err());
    assert!(parse(
        Section::Image,
        IMAGE,
        &CAP.replace("<Color>", "<id>2</id><Color>")
    )
    .is_err());
}

#[test]
fn unsupported_choices_and_unsafe_uris_are_excluded() {
    let data="<ImageChannel><id>1</id><IrcutFilter><IrcutFilterType>auto</IrcutFilterType></IrcutFilter><Shutter><ShutterLevel>1/60</ShutterLevel></Shutter></ImageChannel>";
    let caps = r#"<ImageChannel><IrcutFilter><IrcutFilterType opt="auto,day,night,schedule,&lt;bad&gt;"/></IrcutFilter><Shutter><ShutterLevel opt="1/60,1/3,1/0"/></Shutter></ImageChannel>"#;
    let page = parse(Section::Image, data, caps).unwrap();
    let mut draft = page.draft();
    assert_eq!(draft.values, ["1/60", "auto"]);
    draft.values[1] = "night".into();
    assert_eq!(page.edit(&draft).unwrap(), data.replace("auto", "night"));
    for invalid in ["schedule", "<bad>", "http://127.0.0.1"] {
        draft.values[1] = invalid.into();
        assert!(page.edit(&draft).is_err());
    }
}

#[test]
fn video_validates_channel_and_paired_resolution() {
    let video="<StreamingChannel><id>101</id><Video><videoInputChannelID>1</videoInputChannelID><videoCodecType>H.264</videoCodecType><videoResolutionWidth>1280</videoResolutionWidth><videoResolutionHeight>720</videoResolutionHeight></Video></StreamingChannel>";
    let caps = r#"<StreamingChannel><Video><videoResolutionWidth opt="1280,1920"/><videoResolutionHeight opt="720,1080"/><videoCodecType opt="H.264,H.265,MJPEG"/></Video></StreamingChannel>"#;
    let page = parse(Section::Video, video, caps).unwrap();
    assert_eq!(page.codec(), Some("h264"));
    let fixed = parse(
        Section::Video,
        &video.replace("H.264", "H265"),
        &caps.replace("videoCodecType", "other"),
    )
    .unwrap();
    assert_eq!(fixed.codec(), Some("h265"));
    let other = parse(Section::Video, &video.replace("H.264", "MJPEG"), caps).unwrap();
    assert_eq!(other.codec(), Some("unsupported"));
    let mut draft = page.draft();
    assert_eq!(draft.values, ["1280x720", "H.264"]);
    draft.values[0] = "1920x720".into();
    assert!(page.edit(&draft).is_err());
    draft.values[0] = "1920x1080".into();
    draft.values[1] = "H.265".into();
    assert_eq!(
        page.edit(&draft).unwrap(),
        video
            .replace("1280", "1920")
            .replace("720", "1080")
            .replace("H.264", "H.265")
    );
    assert!(parse(Section::Video, &video.replace(">1<", ">2<"), caps).is_err());
    let malformed = parse(Section::Video, video, &caps.replace(",1080", "")).unwrap();
    assert_eq!(malformed.draft().values, ["H.264"]);
}

#[test]
fn motion_grid_starts_at_upper_left_and_preserves_padding_at_right() {
    let page = parse(Section::Motion, GRID, GRID_CAP).unwrap();
    let mut draft = page.draft();
    let grid = draft.grid.as_mut().unwrap();
    assert_eq!(grid.count(), 3);
    assert!(grid.watched(0, 0));
    assert!(grid.watched(9, 0));
    assert!(grid.watched(1, 1));
    assert!(!grid.watched(10, 0));
    grid.set(10, 0, false);
    grid.set(9, 0, false);
    grid.set(8, 1, true);
    draft.values[0] = "true".into();
    draft.values[1] = "60".into();
    let changed = page.edit(&draft).unwrap();
    assert_eq!(
        changed,
        GRID.replace("false", "true")
            .replace(">40<", ">60<")
            .replace("807F4000", "803F4080")
    );
    let after = parse(Section::Motion, &changed, GRID_CAP).unwrap();
    assert_eq!(
        page.readback(&draft, &after)
            .map(|confirmation| confirmation.status),
        Ok(Readback::Verified)
    );
    let normalized = parse(
        Section::Motion,
        &changed.replace("803F4080", "80004080"),
        GRID_CAP,
    )
    .unwrap();
    assert_eq!(
        page.readback(&draft, &normalized)
            .map(|confirmation| confirmation.status),
        Ok(Readback::Verified)
    );
    let wrong = parse(
        Section::Motion,
        &changed.replace("803F4080", "800040C0"),
        GRID_CAP,
    )
    .unwrap();
    assert_eq!(page.readback(&draft, &wrong), Err(UNCONFIRMED));
    let resized = parse(
        Section::Motion,
        &changed.replace(">10</columnGranularity>", ">11</columnGranularity>"),
        GRID_CAP,
    )
    .unwrap();
    assert_eq!(page.readback(&draft, &resized), Err(UNCONFIRMED));
    assert_eq!(page.readback(&draft, &page), Err(UNCONFIRMED));
    for bad in ["80", "807F40EF00", "GG7F4000", "807F40é"] {
        let partial = parse(Section::Motion, &GRID.replace("807F4000", bad), GRID_CAP).unwrap();
        assert!(partial.grid.is_none());
        assert!(partial.edit(&draft).is_err());
    }
}

#[test]
fn sensitivity_readback_cannot_silently_erase_the_grid() {
    let page = parse(Section::Motion, GRID, GRID_CAP).unwrap();
    let mut draft = page.draft();
    draft.values[1] = "60".into();
    let edited = page.edit(&draft).unwrap();
    let padded = parse(
        Section::Motion,
        &edited.replace("807F4000", "80404000"),
        GRID_CAP,
    )
    .unwrap();
    assert!(page.readback(&draft, &padded).unwrap().verified());
    let reset = parse(
        Section::Motion,
        &edited.replace("807F4000", "00000000"),
        GRID_CAP,
    )
    .unwrap();
    assert_eq!(
        page.readback(&draft, &reset)
            .map(|confirmation| confirmation.status),
        Ok(Readback::GridChanged)
    );
    let missing = parse(Section::Motion, &edited.replace("807F4000", ""), GRID_CAP).unwrap();
    assert_eq!(
        page.readback(&draft, &missing)
            .map(|confirmation| confirmation.status),
        Ok(Readback::GridChanged)
    );
    let adjusted = parse(Section::Motion, &edited.replace("false", "true"), GRID_CAP).unwrap();
    assert_eq!(
        page.readback(&draft, &adjusted)
            .map(|confirmation| confirmation.status),
        Ok(Readback::Adjusted)
    );
    draft.grid.as_mut().unwrap().set(8, 1, true);
    assert_eq!(page.readback(&draft, &reset), Err(UNCONFIRMED));
}

#[test]
fn malformed_channel_ids_are_never_treated_as_absent() {
    for ids in [
        "<id>1</id><id>2</id>",
        "<id>2<extra/></id>",
        "<id xmlns='urn:other'>1</id>",
    ] {
        let caps = CAP.replace("<Color>", &format!("{ids}<Color>"));
        assert!(parse(Section::Image, IMAGE, &caps).is_err());
    }
    let empty = CAP.replace("<Color>", "<id opt='1,2'/><Color>");
    assert!(parse(Section::Image, IMAGE, &empty).is_ok());
    let nested = IMAGE.replace("<id>", "<id xmlns='urn:other'>");
    assert!(parse(Section::Image, &nested, CAP).is_err());
}

#[test]
fn each_row_of_a_22_column_grid_keeps_its_two_padding_bits() {
    for rows in [15, 18] {
        let original = "000003".repeat(rows);
        let document = GRID
            .replace(">10</columnGranularity>", ">22</columnGranularity>")
            .replace(">2</rowGranularity>", &format!(">{rows}</rowGranularity>"))
            .replace("807F4000", &original);
        let page = parse(Section::Motion, &document, GRID_CAP).unwrap();
        let mut draft = page.draft();
        let grid = draft.grid.as_mut().unwrap();
        assert_eq!(grid.count(), 0);
        grid.set(0, 0, true);
        grid.set(21, rows - 1, true);
        let expected = format!("800003{}000007", "000003".repeat(rows - 2));
        assert_eq!(
            page.edit(&draft).unwrap(),
            document.replace(&original, &expected)
        );
    }
}

#[derive(Clone, Copy)]
enum Behavior {
    Accept,
    ReplaceLate,
    Conditional,
    Ignore,
    Replace,
    Edited,
    Reject,
}

const PROFILE: &str = r#"
username="demo"
password="local-test"
[[camera]]
id="sample"
name="Test"
codec="h264"
url="rtsps://192.168.4.1/Streaming/Channels/101"
"#;

fn plain_profile() -> String {
    format!(
        "allow_insecure_rtsp=true\n{}",
        PROFILE.replace("rtsps://", "rtsp://")
    )
}

#[test]
fn accepting_plain_rtsp_does_not_grant_plain_settings_access() {
    let cfg = Config::parse(&plain_profile()).unwrap();
    let new = || Target::new(Path::new("demo"), &cfg, 0).unwrap();
    let mut target = new();
    assert!(target.origin.starts_with("https://"));
    assert!(!target.legacy_http());
    assert!(!target.offer_legacy_http(CONFIG));
    assert!(!target.offer_legacy_http(UNSUPPORTED));
    assert!(target.offer_legacy_http(transport::FAILED));
    target.enable_legacy_http().unwrap();
    assert!(target.legacy_http());
    assert_eq!(Some(target.origin.clone()), portal(&cfg.camera[0]));
    assert!(!target.offer_legacy_http(transport::FAILED));
    assert!(!new().legacy_http());

    let secure = Config::parse(PROFILE).unwrap();
    let mut target = Target::new(Path::new("demo"), &secure, 0).unwrap();
    assert!(!target.offer_legacy_http(transport::FAILED));
    assert!(target.enable_legacy_http().is_err());
    assert!(target.origin.starts_with("https://"));
}

#[test]
fn verified_settings_reject_http_before_contact_and_never_retry_in_plaintext() {
    use transport::WriteMode::VerifiedHttps;
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    for url in [
        format!("http://{address}/"),
        format!("https://{address}/\nurl = http://{address}"),
    ] {
        assert_eq!(
            transport::put(&url, "user", "test", IMAGE, None, VerifiedHttps),
            Err(INVALID)
        );
    }
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let client = thread::spawn(move || {
        transport::put(
            &format!("https://{address}/"),
            "user",
            "test",
            IMAGE,
            None,
            VerifiedHttps,
        )
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut stream = loop {
        if let Ok((stream, _)) = listener.accept() {
            break stream;
        }
        assert!(std::time::Instant::now() < deadline && !client.is_finished());
        thread::sleep(Duration::from_millis(5));
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut prefix = [0; 3];
    stream.read_exact(&mut prefix).unwrap();
    assert_eq!(prefix[..2], [0x16, 0x03]); // TLS handshake record
    drop(stream);
    assert!(client.join().unwrap().is_err());
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

fn respond(listener: &TcpListener, request: &str, reply: &str) -> String {
    let (stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut stream = BufReader::new(stream);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert!(stream.read_line(&mut headers).unwrap() > 0);
    }
    assert!(headers.starts_with(request));
    assert!(!headers.contains("local-test"));
    let count = headers
        .lines()
        .find_map(|s| s.strip_prefix("Content-Length: "))
        .map(|s| s.parse().unwrap())
        .unwrap_or(0);
    let mut body = vec![0; count];
    stream.read_exact(&mut body).unwrap();
    stream.get_mut().write_all(reply.as_bytes()).unwrap();
    if reply.starts_with("HTTP/1.1 412") {
        assert!(headers.contains("If-Match: \"rev1\"\r\n"));
    }
    if reply.starts_with("HTTP/1.1 200") {
        assert!(headers.contains("Authorization: Digest "));
    }
    String::from_utf8(body).unwrap()
}

// Exercise the actual Digest exchange, including curl's initial empty PUT,
// in a synthetic private profile. Production origins cannot target loopback.
fn simulate(behavior: Behavior) -> Result<(Page, Confirmation)> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("demo.toml");
    let profile = plain_profile();
    std::fs::write(&path, &profile).unwrap();
    let mut target = Target::new(&path, &Config::parse(&profile).unwrap(), 0).unwrap();
    target.enable_legacy_http()?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    target.origin = format!("http://{}/", listener.local_addr().unwrap());
    let (send, done) = mpsc::channel();
    thread::spawn(move || {
        let exchange = |request: &str, reply: &str| {
            let challenge="HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"fixture\", nonce=\"nonce\", algorithm=SHA-256, qop=\"auth\"\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
            assert!(respond(&listener, request, challenge).is_empty());
            let conditional = matches!(behavior, Behavior::Conditional);
            let status = if conditional && request.starts_with("PUT ") {
                "412 Precondition Failed"
            } else {
                "200 OK"
            };
            let tag = if conditional {
                "ETag: \"rev1\"\r\n"
            } else {
                ""
            };
            let response = format!(
                "HTTP/1.1 {status}\r\n{tag}Content-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            respond(&listener, request, &response)
        };
        let read = |serial: &str, image: &str| {
            exchange(
                "GET /ISAPI/System/deviceInfo ",
                &format!("<DeviceInfo><serialNumber>{serial}</serialNumber></DeviceInfo>"),
            );
            exchange("GET /ISAPI/Image/channels/1 ", image);
            exchange("GET /ISAPI/Image/channels/1/capabilities ", CAP);
        };
        read("a", IMAGE);
        let updated = IMAGE.replace(" 30 ", " 45 ");
        match behavior {
            Behavior::Replace => read("b", IMAGE),
            Behavior::Edited => read("a", &updated),
            Behavior::ReplaceLate => {
                read("a", IMAGE);
                exchange(
                    "GET /ISAPI/System/deviceInfo ",
                    "<DeviceInfo><serialNumber>b</serialNumber></DeviceInfo>",
                );
            }
            _ => {
                read("a", IMAGE);
                exchange(
                    "GET /ISAPI/System/deviceInfo ",
                    "<DeviceInfo><serialNumber>a</serialNumber></DeviceInfo>",
                );
                let code = if matches!(behavior, Behavior::Reject) {
                    4
                } else {
                    1
                };
                let reply =
                    format!("<ResponseStatus><statusCode>{code}</statusCode></ResponseStatus>");
                let received = exchange("PUT /ISAPI/Image/channels/1 ", &reply);
                assert_eq!(received, updated);
                if code == 1 && !matches!(behavior, Behavior::Conditional) {
                    read(
                        "a",
                        if matches!(behavior, Behavior::Accept) {
                            &updated
                        } else {
                            IMAGE
                        },
                    );
                }
            }
        }
        send.send(()).unwrap();
    });
    let page = target.read(Section::Image).unwrap();
    let mut draft = page.draft();
    draft.values[0] = "45".into();
    let result = target.apply(&page, &draft);
    done.recv_timeout(Duration::from_secs(5)).unwrap();
    result
}

#[test]
fn digest_put_requires_unchanged_origin_and_verified_readback() {
    let (page, result) = simulate(Behavior::Accept).unwrap();
    assert_eq!(page.draft().values, ["45"]);
    assert!(result.verified());
    for failure in [
        Behavior::Replace,
        Behavior::Edited,
        Behavior::ReplaceLate,
        Behavior::Conditional,
    ] {
        assert_eq!(simulate(failure).err(), Some(CHANGED));
    }
    for failure in [Behavior::Ignore, Behavior::Reject] {
        assert_eq!(simulate(failure).err(), Some(UNCONFIRMED));
    }
}

#[test]
fn changed_profile_or_missing_credentials_stop_before_contact() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("demo.toml");
    let mut cfg = Config::parse(PROFILE).unwrap();
    let target = Target::new(&path, &cfg, 0).unwrap();
    std::fs::write(&path, PROFILE.replace("local-test", "changed")).unwrap();
    assert_eq!(target.check().err(), Some(CONFIG));
    cfg.password.clear();
    assert!(Target::new(&path, &cfg, 0).is_err());
    assert!(transport::put(
        "https://127.0.0.1:1/",
        "demo",
        "demo",
        "@file",
        None,
        transport::WriteMode::VerifiedHttps
    )
    .is_err());
}

#[test]
fn one_writer_per_device_across_channels_profiles_and_protocols() {
    let cfg = Config::parse(PROFILE).unwrap();
    let mut target = Target::new(Path::new("test"), &cfg, 0).unwrap();
    let local = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    target.origin = format!("http://{}/", local.local_addr().unwrap());
    let mut other = target.clone();
    other.id = 102;
    other.profile = "other".into();
    other.origin = other.origin.replace("http:", "https:");
    let guard = target.reserve().unwrap();
    let page = parse(Section::Image, IMAGE, CAP).unwrap();
    let mut draft = page.draft();
    draft.values[0] = "45".into();
    assert_eq!(other.apply(&page, &draft).err(), Some(BUSY));
    drop(guard);
    // Parallel tests may briefly inherit the socket between fork and exec.
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while other.reserve().is_err() {
        assert!(std::time::Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn range_endpoint_and_combined_timing_match_the_recorders_limits() {
    let video="<StreamingChannel><id>101</id><Video><videoInputChannelID>1</videoInputChannelID><maxFrameRate>1000</maxFrameRate><GovLength>31</GovLength></Video></StreamingChannel>";
    let caps = r#"<StreamingChannel><Video><maxFrameRate opt="500,1000,2000"/><GovLength min="1" max="4096" step="10"/></Video></StreamingChannel>"#;
    let page = parse(Section::Video, video, caps).unwrap();
    assert!(matches!(
        page.fields()[1].limits,
        Limits::Range { max: 4091, .. }
    ));
    let mut draft = page.draft();
    draft.values[1] = "151".into();
    assert!(page.review(&draft).unwrap().is_some());
    draft.values[0] = "500".into();
    assert!(page.review(&draft).is_err());
    assert!(page.edit(&draft).is_err());
    draft.values[0] = "2000".into();
    assert_eq!(page.review(&draft), Ok(None));
    let fixed = caps.replace("<maxFrameRate opt=\"500,1000,2000\"/>", "");
    let page = parse(Section::Video, video, &fixed).unwrap();
    let mut draft = page.draft();
    draft.values[0] = "301".into();
    assert!(page.edit(&draft).is_err());
    draft.values[0] = "291".into();
    let body = page.edit(&draft).unwrap();
    let after = parse(Section::Video, &body.replace(">1000<", ">500<"), &fixed).unwrap();
    assert!(page.readback(&draft, &after).is_err());
}

#[test]
fn unsafe_revision_values_stop_before_contact() {
    for revision in [
        "*",
        "W/\"foo\"",
        "\"foo\r\nInjected: true\"",
        "\"a\\b\"",
        "\"a\",\"b\"",
    ] {
        assert_eq!(
            transport::put(
                "https://127.0.0.1:1/",
                "user",
                "test",
                IMAGE,
                Some(revision),
                transport::WriteMode::VerifiedHttps
            ),
            Err(INVALID)
        );
    }
}

#[test]
fn timing_changes_by_firmware_are_checked_even_after_a_codec_only_edit() {
    let source="<StreamingChannel><id>101</id><Video><videoInputChannelID>1</videoInputChannelID><videoCodecType>H.264</videoCodecType><maxFrameRate>1000</maxFrameRate><GovLength>31</GovLength></Video></StreamingChannel>";
    let caps = r#"<StreamingChannel><Video><videoCodecType opt="H.264,H.265"/><maxFrameRate opt="1000,2000"/></Video></StreamingChannel>"#;
    let page = parse(Section::Video, source, caps).unwrap();
    let mut codec = page.draft();
    codec.values[0] = "H.265".into();
    let edited = page.edit(&codec).unwrap();
    let after = |xml: &str| parse(Section::Video, xml, caps).unwrap();
    assert!(page
        .readback(&codec, &after(&edited.replace(">31<", ">300<")))
        .is_err());
    let long = page
        .readback(&codec, &after(&edited.replace(">31<", ">151<")))
        .unwrap();
    assert!(!long.verified());
    assert!(long.timing_warning.unwrap().contains("10 seconds"));
    let mut fps = page.draft();
    fps.values[1] = "2000".into();
    let edited = page.edit(&fps).unwrap();
    assert!(page.readback(&fps, &after(&edited)).unwrap().verified());
    let missing = page
        .readback(
            &fps,
            &after(&edited.replace("<GovLength>31</GovLength>", "")),
        )
        .unwrap();
    assert_eq!(missing.status, Readback::Verified);
    assert!(!missing.verified());
    assert!(missing.timing_warning.unwrap().contains("omitted"));
}
