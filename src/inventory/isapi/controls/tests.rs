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

const MISMATCHED: Confirmation = Confirmation {
    status: Readback::Mismatch,
    timing_warning: None,
};

fn parse(section: Section, xml: &str, caps: &str) -> Result<Page> {
    Page::parse(section, 101, [0; 32], xml.to_owned(), Some(caps.to_owned()))?.editable()
}

#[test]
fn confirmation_checks_the_size_of_the_final_patched_body() {
    let mut body = IMAGE.to_owned();
    body.push_str(&" ".repeat(transport::MAX_XML - body.len()));
    let page = parse(Section::Image, &body, CAP).unwrap();
    let mut draft = page.draft();
    draft.values[0] = "45".into();
    assert_eq!(page.review(&draft), Ok(None));
    assert_eq!(page.edit(&draft).unwrap().len(), transport::MAX_XML);
    draft.values[0] = "100".into();
    assert!(page.review(&draft).unwrap_err().contains("too large"));
    assert!(page.edit(&draft).is_err());
}

#[test]
fn equivalent_readback_keeps_only_advertised_choices_editable() {
    let motion = GRID.replace("false", "1");
    let page = parse(Section::Motion, &motion, GRID_CAP).unwrap();
    let mut draft = page.draft();
    assert_eq!(draft.values, ["true", "40"]);
    draft.values[0] = "0".into();
    assert_eq!(page.edit(&draft), Err(INVALID));
    draft.values[0] = "false".into();
    assert_eq!(page.edit(&draft).unwrap(), GRID);

    let video = VIDEO.replace("H.264", "H265");
    let page = parse(Section::Video, &video, VIDEO_CAP).unwrap();
    let mut draft = page.draft();
    assert_eq!(draft.values, ["H.265", "2000"]);
    draft.values[1] = "1000".into();
    assert_eq!(page.edit(&draft).unwrap(), video.replace("2000", "1000"));
    draft.values[0] = "H264".into();
    assert_eq!(page.edit(&draft), Err(INVALID));
    draft.values[0] = "H.264".into();
    assert_eq!(page.edit(&draft).unwrap(), VIDEO.replace("2000", "1000"));
    let caps = VIDEO_CAP.replace("H.265", "H.265,H265");
    assert_eq!(
        parse(Section::Video, &video, &caps).unwrap().draft().values[0],
        "H265"
    );
    let caps = VIDEO_CAP.replace(",H.265", "");
    assert_eq!(
        parse(Section::Video, &video, &caps).unwrap().draft().values,
        ["2000"]
    );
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
    let reported = page.edit(&draft).unwrap().replace("H.265", "H265");
    let fixed = |xml: String| Page::parse(Section::Video, 101, [0; 32], xml, None).unwrap();
    let actual = fixed(reported.replace(">1920<", ">&#49;920<"));
    assert_eq!(
        page.readback(&draft, &actual).unwrap().status,
        Readback::Verified
    );
    let wrong = fixed(reported.replace(">1080<", ">720<"));
    let mismatch = page.readback(&draft, &wrong).unwrap();
    assert_eq!(mismatch.status, Readback::Mismatch);
    assert!(!mismatch.verified());
    assert!(mismatch.timing_warning.unwrap().contains("omitted timing"));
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
    assert_eq!(page.readback(&draft, &wrong), Ok(MISMATCHED));
    let resized = parse(
        Section::Motion,
        &changed.replace(">10</columnGranularity>", ">11</columnGranularity>"),
        GRID_CAP,
    )
    .unwrap();
    assert_eq!(page.readback(&draft, &resized), Ok(MISMATCHED));
    assert_eq!(page.readback(&draft, &page), Ok(MISMATCHED));
    for bad in ["80", "807F40EF00", "GG7F4000", "807F40é"] {
        let partial = parse(Section::Motion, &GRID.replace("807F4000", bad), GRID_CAP).unwrap();
        assert!(partial.grid.is_none());
        assert!(partial.edit(&draft).is_err());
    }
}

#[test]
fn motion_enabled_interprets_numeric_readback_without_widening_edits() {
    for (old, new, number, opposite) in [("false", "true", "1", "0"), ("true", "false", "0", "1")] {
        let original = GRID.replace("false", old);
        let page = parse(Section::Motion, &original, GRID_CAP).unwrap();
        let mut draft = page.draft();
        draft.values[0] = number.into();
        assert!(page.edit(&draft).is_err());
        draft.values[0] = new.into();
        let edited = page.edit(&draft).unwrap();
        assert!(edited.contains(&format!("<enabled>{new}</enabled>")));
        let check = |text: &str| {
            let source = edited.replace(&format!("<enabled>{new}</enabled>"), text);
            let returned = Page::parse(Section::Motion, 101, [0; 32], source, None).unwrap();
            page.readback(&draft, &returned)
        };
        assert!(check(&format!("<enabled>{number}</enabled>"))
            .unwrap()
            .verified());
        assert_eq!(
            check(&format!("<enabled>{opposite}</enabled>")),
            Ok(MISMATCHED)
        );
        assert_eq!(check(""), Ok(MISMATCHED));
        assert_eq!(check("<enabled>bogus</enabled>"), Ok(MISMATCHED));
    }
}

#[test]
fn numeric_motion_options_round_trip_only_when_advertised() {
    let caps = GRID_CAP.replace("true,false", "0,1");
    for (off, on, alias) in [("0", "1", "true"), ("1", "0", "false")] {
        let original = GRID.replace("false", off);
        let page = parse(Section::Motion, &original, &caps).unwrap();
        let mut draft = page.draft();
        assert_eq!(draft.values, [off, "40"]);
        assert_eq!(page.fields()[0].display("0"), "Off");
        assert_eq!(page.fields()[0].display("1"), "On");
        draft.values[0] = alias.into();
        assert_eq!(page.edit(&draft), Err(INVALID));
        draft.values[0] = on.into();
        assert_eq!(page.edit(&draft).unwrap(), GRID.replace("false", on));
        let after = parse(Section::Motion, &GRID.replace("false", alias), &caps).unwrap();
        assert!(page.readback(&draft, &after).unwrap().verified());
        assert_eq!(after.draft().values[0], on);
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
    assert_eq!(page.readback(&draft, &reset), Ok(MISMATCHED));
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
enum Offer {
    Normal,
    RepairGop,
    Missing,
    Unavailable,
    Invalid,
    WrongChannel,
}

#[derive(Clone, Copy)]
enum Behavior {
    Accept,
    ReplaceLate,
    Canceled,
    Conditional,
    ConditionalReplaced,
    ReplayVideo(&'static str),
    SwappedDuringReadback,
    ProfileBusy,
    ProfileReplaced,
    Ignore,
    Replace,
    Edited,
    Reject,
    Video(&'static str, Offer),
    ReadOnly(Offer),
    BeforeWrite(Offer),
    WrongDevice,
    WrongPage,
    IgnoredReadOnly,
    IgnoredRate,
    IgnoredGrid,
    ReloadVideo(&'static str, Offer),
    LostVideoReply(Offer),
    InvalidVideoReply(&'static str),
    ReloadImage,
    ReloadMotion,
}

// The loopback client and its mock server must agree on the value
// while checking that it never appears in request headers.
fn simulator_password() -> &'static str {
    static PASSWORD: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PASSWORD.get_or_init(super::super::tests::fixture_password)
}

fn secure_profile() -> String {
    format!(
        r#"
username="demo"
password="{}"
[[camera]]
id="sample"
name="Test"
codec="h264"
url="rtsps://192.168.4.1/Streaming/Channels/101"
"#,
        simulator_password()
    )
}

fn rotated_profile(profile: &str) -> String {
    let password = simulator_password();
    let updated = profile.replace(password, &format!("{password}-rotated"));
    assert!(updated != profile);
    updated
}

fn plain_profile() -> String {
    format!(
        "allow_insecure_rtsp=true\n{}",
        secure_profile().replace("rtsps://", "rtsp://")
    )
}

#[test]
fn accepting_plain_rtsp_does_not_grant_plain_settings_access() {
    let cfg = Config::parse(&plain_profile()).unwrap();
    let mut settings = Target::for_settings(Path::new("demo"), &cfg, 0).unwrap();
    assert!(!settings.offer_legacy_http(transport::FAILED));
    assert!(settings.enable_legacy_http().is_err());
    assert!(settings.origin.starts_with("https://"));
    let new = || Target::new(Path::new("demo"), &cfg, 0).unwrap();
    let mut target = new();
    assert!(target.origin.starts_with("https://"));
    assert!(!target.legacy_http());
    assert!(!target.offer_legacy_http(CONFIG));
    assert!(!target.offer_legacy_http(UNSUPPORTED));
    assert!(target.offer_legacy_http(transport::FAILED));
    target.enable_legacy_http().unwrap();
    assert!(target.legacy_http());
    assert_eq!(
        Some(target.origin.clone()),
        super::super::portal(&cfg.camera[0])
    );
    assert!(survey_origin(&cfg.camera[0])
        .unwrap()
        .starts_with("https://"));
    assert!(!target.offer_legacy_http(transport::FAILED));
    assert!(!new().legacy_http());

    let secure = Config::parse(&secure_profile()).unwrap();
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
            transport::page(&url, "user", simulator_password(), VerifiedHttps).err(),
            Some(INVALID)
        );
        assert_eq!(
            transport::put(
                &url,
                "user",
                simulator_password(),
                IMAGE,
                None,
                VerifiedHttps
            ),
            Err(transport::Failure::NotSent(INVALID))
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
            simulator_password(),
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
    // No HTTP response or completed TLS connection. A user can still
    // explicitly choose the legacy option on an eligible plain profile.
    assert_eq!(
        client.join().unwrap(),
        Err(transport::Failure::Ambiguous(transport::FAILED))
    );
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

fn receive(stream: &mut BufReader<std::net::TcpStream>, request: &str) -> (String, String) {
    stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert!(stream.read_line(&mut headers).unwrap() > 0);
    }
    assert!(headers.starts_with(request));
    assert!(!headers.contains(simulator_password()));
    let count = headers
        .lines()
        .find_map(|s| s.strip_prefix("Content-Length: "))
        .map(|s| s.parse().unwrap())
        .unwrap_or(0);
    let mut body = vec![0; count];
    stream.read_exact(&mut body).unwrap();
    (headers, String::from_utf8(body).unwrap())
}

fn respond(listener: &TcpListener, request: &str, reply: &str) -> String {
    let (stream, _) = listener.accept().unwrap();
    let mut stream = BufReader::new(stream);
    let (headers, body) = receive(&mut stream, request);
    stream.get_mut().write_all(reply.as_bytes()).unwrap();
    if reply.starts_with("HTTP/1.1 412") {
        assert!(headers.contains("If-Match: \"rev1\"\r\n"));
    }
    if reply.starts_with("HTTP/1.1 200") {
        assert!(headers.contains("Authorization: Digest "));
    }
    body
}

#[test]
fn lost_reply_after_keep_alive_digest_counts_complete_puts() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let client = thread::spawn(move || {
        transport::put(
            &url,
            "fixture",
            simulator_password(),
            IMAGE,
            Some("\"rev1\""),
            transport::WriteMode::LegacyHttp,
        )
    });
    listener.set_nonblocking(true).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let next = || {
        while !client.is_finished() {
            assert!(std::time::Instant::now() < deadline);
            if let Ok((socket, _)) = listener.accept() {
                return Some(BufReader::new(socket));
            }
            thread::sleep(Duration::from_millis(5));
        }
        None
    };
    let mut stream = next().unwrap();
    assert!(receive(&mut stream, "PUT / ").1.is_empty());
    stream.get_mut().write_all(
        b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"fixture\", nonce=\"nonce\", algorithm=SHA-256, qop=\"auth\"\r\nConnection: keep-alive\r\nContent-Length: 0\r\n\r\n"
    ).unwrap();
    let body = |mut stream| {
        let (headers, text) = receive(&mut stream, "PUT / ");
        assert!(headers.contains("Authorization: Digest "));
        assert!(headers.contains("If-Match: \"rev1\"\r\n"));
        assert_eq!(text, IMAGE);
        // Close without a reply after receiving the complete settings.
    };
    body(stream);
    let mut count = 1;
    while let Some(stream) = next() {
        body(stream);
        count += 1;
    }
    assert!(client.join().unwrap().is_err());
    // Some curl versions replay a PUT on a fresh connection if the
    // authenticated request reused the challenge socket and got no reply.
    eprintln!("Complete camera settings bodies received: {count}");
    assert!((1..=2).contains(&count));
}

// Exercise the actual Digest exchange, including curl's initial empty PUT,
// in a synthetic private profile. Production origins cannot target loopback.
fn fixture<T>(
    behavior: Behavior,
    run: impl FnOnce(&Target, Section, &str) -> Result<T>,
) -> Result<T> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("demo.toml");
    let profile = plain_profile();
    std::fs::write(&path, &profile).unwrap();
    let mut target = Target::new(&path, &Config::parse(&profile).unwrap(), 0).unwrap();
    target.enable_legacy_http()?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    target.origin = format!("http://{}/", listener.local_addr().unwrap());
    let (section, endpoint, original, caps, from, to) = match behavior {
        Behavior::Video(..)
        | Behavior::ReloadVideo(..)
        | Behavior::LostVideoReply(_)
        | Behavior::InvalidVideoReply(_)
        | Behavior::ReplayVideo(_) => (
            Section::Video,
            "Streaming/channels/101",
            VIDEO,
            VIDEO_CAP,
            "H.264",
            "H.265",
        ),
        Behavior::IgnoredRate => (
            Section::Video,
            "Streaming/channels/101",
            VIDEO,
            VIDEO_CAP,
            "2000",
            "1000",
        ),
        Behavior::IgnoredGrid => (
            Section::Motion,
            "System/Video/inputs/channels/1/motionDetection",
            GRID,
            GRID_CAP,
            "807F4000",
            "807F4080",
        ),
        Behavior::ReloadMotion => (
            Section::Motion,
            "System/Video/inputs/channels/1/motionDetection",
            GRID,
            GRID_CAP,
            "false",
            "1",
        ),
        _ => (
            Section::Image,
            "Image/channels/1",
            IMAGE,
            CAP,
            " 30 ",
            " 45 ",
        ),
    };
    // Keep the listener open through apply. If a capability refusal is
    // ignored, even a failed follow-up request will queue a connection.
    let guard = matches!(
        behavior,
        Behavior::BeforeWrite(_)
            | Behavior::Canceled
            | Behavior::ProfileBusy
            | Behavior::ProfileReplaced
    )
    .then(|| listener.try_clone().unwrap());
    let (send, done) = mpsc::channel();
    let setup = std::fs::File::open(dir.path()).unwrap();
    thread::spawn(move || {
        let replay = std::cell::Cell::new(None);
        let replace = std::cell::Cell::new(false);
        let exchange = |request: &str, reply: &str| {
            let challenge="HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"fixture\", nonce=\"nonce\", algorithm=SHA-256, qop=\"auth\"\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
            if let (Behavior::ReplayVideo(rejection), true) =
                (behavior, request.starts_with("PUT "))
            {
                let mut socket = BufReader::new(listener.accept().unwrap().0);
                assert!(receive(&mut socket, request).1.is_empty());
                socket
                    .get_mut()
                    .write_all(
                        challenge
                            .replace("Connection: close", "Connection: keep-alive")
                            .as_bytes(),
                    )
                    .unwrap();
                let (headers, body) = receive(&mut socket, request);
                assert!(headers.contains("Authorization: Digest "));
                assert!(headers.contains("If-Match: \"rev1\"\r\n"));
                // Commit the settings, then drop the connection before replying.
                replay.set(Some((request.to_owned(), body.clone(), rejection)));
                return body;
            }
            if let Some((put, committed, rejection)) = replay.take() {
                let mut socket = BufReader::new(listener.accept().unwrap().0);
                let (headers, body) = receive(&mut socket, "");
                if headers.starts_with(&put) {
                    assert!(headers.contains("If-Match: \"rev1\"\r\n"));
                    assert!(headers.contains("Authorization: Digest "));
                    assert_eq!(body, committed);
                    socket.get_mut().write_all(rejection.as_bytes()).unwrap();
                    drop(socket);
                    eprintln!("Rejected a replayed PUT after committing the first body");
                    assert!(respond(&listener, request, challenge).is_empty());
                } else {
                    // Curl versions without replay proceed straight to readback.
                    assert!(headers.starts_with(request) && body.is_empty());
                    socket.get_mut().write_all(challenge.as_bytes()).unwrap();
                }
            } else {
                assert!(respond(&listener, request, challenge).is_empty());
            }
            if replace.take() {
                // A non-cooperating editor ignores the directory lock
                // during the last pre-dispatch identity request.
                assert_eq!(request, "GET /ISAPI/System/deviceInfo ");
                std::fs::write(&path, rotated_profile(&profile)).unwrap();
            }
            if matches!(behavior, Behavior::Accept) && request.starts_with("PUT ") {
                // The setup lock is still held while the authenticated PUT
                // is in flight, including curl's second Digest exchange.
                assert_eq!(
                    fs2::FileExt::try_lock_exclusive(&setup).unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
            }
            if matches!(behavior, Behavior::LostVideoReply(_)) && request.starts_with("PUT ") {
                // Read the whole PUT, then close without an HTTP reply.
                return respond(&listener, request, "");
            }
            if let Behavior::InvalidVideoReply(response) = behavior {
                if request.starts_with("PUT ") {
                    return respond(&listener, request, response);
                }
            }
            let conditional = matches!(
                behavior,
                Behavior::Conditional | Behavior::ConditionalReplaced | Behavior::ReplayVideo(_)
            );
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
        let read =
            |serial: &str, source: &str, controls: Offer| {
                exchange(
                    "GET /ISAPI/System/deviceInfo ",
                    &format!("<DeviceInfo><serialNumber>{serial}</serialNumber></DeviceInfo>"),
                );
                exchange(&format!("GET /ISAPI/{endpoint} "), source);
                let request = format!("GET /ISAPI/{endpoint}/capabilities ");
                match controls {
                Offer::Normal => exchange(&request, caps),
                Offer::RepairGop => exchange(&request, &caps.replace("</Video>",
                    r#"<GovLength min="1" max="4096"/></Video>"#)),
                Offer::Invalid => exchange(&request, "<invalid"),
                Offer::WrongChannel => exchange(&request, &caps.replacen("><", "><id>99</id><", 1)),
                Offer::Missing => respond(
                    &listener,
                    &request,
                    "HTTP/1.1 404 Unsupported\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                ),
                Offer::Unavailable => respond(
                    &listener,
                    &request,
                    "HTTP/1.1 503 Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                ),
            };
                let serial =
                    if matches!(behavior, Behavior::SwappedDuringReadback) && source != original {
                        "b"
                    } else {
                        serial
                    };
                exchange(
                    "GET /ISAPI/System/deviceInfo ",
                    &format!("<DeviceInfo><serialNumber>{serial}</serialNumber></DeviceInfo>"),
                );
            };
        if let Behavior::ReloadVideo(codec, offer) = behavior {
            read("a", &original.replace(from, codec), offer);
            send.send(()).unwrap();
            return;
        }
        if matches!(behavior, Behavior::ReloadImage | Behavior::ReloadMotion) {
            read("a", &original.replace(from, to), Offer::Unavailable);
            send.send(()).unwrap();
            return;
        }
        read("a", original, Offer::Normal);
        let updated = original.replace(from, to);
        match behavior {
            Behavior::BeforeWrite(offer) => read("a", original, offer),
            Behavior::ProfileBusy => read("a", original, Offer::Normal),
            Behavior::Replace => read("b", original, Offer::Normal),
            Behavior::Edited => read("a", &updated, Offer::Normal),
            Behavior::ReplaceLate => {
                read("a", original, Offer::Normal);
                exchange(
                    "GET /ISAPI/System/deviceInfo ",
                    "<DeviceInfo><serialNumber>b</serialNumber></DeviceInfo>",
                );
            }
            _ => {
                read("a", original, Offer::Normal);
                replace.set(matches!(behavior, Behavior::ProfileReplaced));
                exchange(
                    "GET /ISAPI/System/deviceInfo ",
                    "<DeviceInfo><serialNumber>a</serialNumber></DeviceInfo>",
                );
                if matches!(behavior, Behavior::Canceled | Behavior::ProfileReplaced) {
                    send.send(()).unwrap();
                    return;
                }
                let code = if matches!(behavior, Behavior::Reject) {
                    4
                } else {
                    1
                };
                let reply =
                    format!("<ResponseStatus><statusCode>{code}</statusCode></ResponseStatus>");
                let received = exchange(&format!("PUT /ISAPI/{endpoint} "), &reply);
                assert_eq!(received, updated);
                match behavior {
                    Behavior::ReplayVideo(_) | Behavior::InvalidVideoReply(_) => {
                        let reported = updated.replace(">30<", ">5000<");
                        read("a", &reported, Offer::Unavailable);
                    }
                    Behavior::ConditionalReplaced => read("b", &updated, Offer::Normal),
                    Behavior::ReadOnly(offer) => read("a", &updated, offer),
                    Behavior::WrongDevice => read("b", &updated, Offer::Unavailable),
                    Behavior::WrongPage => {
                        read("a", &updated.replace("<id>1", "<id>2"), Offer::Unavailable)
                    }
                    Behavior::IgnoredReadOnly => read("a", original, Offer::Unavailable),
                    Behavior::IgnoredRate => {
                        read("a", &original.replace("H.264", "H.265"), Offer::Normal)
                    }
                    Behavior::IgnoredGrid => {
                        read("a", &original.replace(from, "00000000"), Offer::Normal)
                    }
                    Behavior::Accept | Behavior::SwappedDuringReadback => {
                        read("a", &updated, Offer::Normal)
                    }
                    Behavior::LostVideoReply(offer) => {
                        let reported = updated.replace("H.265", "H265").replace(">30<", ">5000<");
                        read("a", &reported, offer); // Immediate readback.
                        read("a", &reported, offer); // Manual reload.
                    }
                    Behavior::Video(interval, offer) => {
                        let reported = updated
                            .replace("H.265", "H265")
                            .replace(">30<", &format!(">{interval}<"));
                        read("a", &reported, offer);
                    }
                    _ => read("a", original, Offer::Normal),
                }
            }
        }
        send.send(()).unwrap();
    });
    let result = run(&target, section, to);
    done.recv_timeout(Duration::from_secs(5)).unwrap();
    if let Some(guard) = guard {
        guard.set_nonblocking(true).unwrap();
        assert_eq!(
            guard.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "A request followed a failed precondition"
        );
    }
    result
}

fn simulate(behavior: Behavior) -> Result<(Page, Confirmation)> {
    fixture(behavior, |target, section, to| {
        let page = target.read(section)?;
        let mut draft = page.draft();
        draft.values[0] = to.trim().into();
        target.apply(&page, &draft)
    })
}

#[test]
fn cancel_after_final_identity_check_prevents_the_put() {
    let mut checked = false;
    let result = fixture(Behavior::Canceled, |target, section, to| {
        let page = target.read(section)?;
        let mut draft = page.draft();
        draft.values[0] = to.trim().into();
        target.apply_if(&page, &draft, || {
            checked = true;
            false
        })
    });
    assert!(checked);
    assert_eq!(result.err(), Some("Save canceled before sending changes."));
}

#[test]
fn digest_put_requires_unchanged_origin_and_verified_readback() {
    let (page, result) = simulate(Behavior::Accept).unwrap();
    assert_eq!(page.draft().values, ["45"]);
    assert!(result.verified());
    for failure in [Behavior::Replace, Behavior::Edited, Behavior::ReplaceLate] {
        assert_eq!(simulate(failure).err(), Some(CHANGED));
    }
    let (actual, result) = simulate(Behavior::Ignore).unwrap();
    assert_eq!(actual.draft().values, ["30"]);
    assert_eq!(result, MISMATCHED);
    assert_eq!(
        simulate(Behavior::ConditionalReplaced).err(),
        Some(UNCONFIRMED)
    );
    let (page, status) = simulate(Behavior::Reject).unwrap();
    assert_eq!(page.draft().values, ["30"]);
    assert_eq!(status.status, Readback::Unconfirmed);
}

#[test]
fn a_stale_put_reads_the_same_camera_without_claiming_success() {
    let (page, status) = simulate(Behavior::Conditional).unwrap();
    assert_eq!(page.draft().values, ["30"]);
    assert_eq!(status.status, Readback::Unconfirmed);
    assert!(!status.verified());

    let (page, status) = simulate(Behavior::ReplayVideo(
        "HTTP/1.1 412 Precondition Failed\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
    ))
    .unwrap();
    assert_eq!(page.codec(), Some("h265"));
    assert_eq!(status.status, Readback::Unconfirmed);
    assert!(!status.verified());
    assert!(status.timing_warning.unwrap().contains("unsafe timing"));
}

#[test]
fn digest_video_readback_survives_withdrawn_capabilities_and_still_checks_timing() {
    let (page, result) = simulate(Behavior::Video("0030", Offer::Missing)).unwrap();
    assert!(result.verified());
    assert_eq!(page.codec(), Some("h265"));
    assert_eq!(page.editable().err(), Some(UNSUPPORTED));
    let (after, result) = simulate(Behavior::Video("5000", Offer::Missing)).unwrap();
    assert_eq!(after.codec(), Some("h265"));
    assert_eq!(result.status, Readback::Verified);
    assert!(!result.verified());
    assert!(result.timing_warning.unwrap().contains("unsafe timing"));
}

#[test]
fn capabilities_outage_cannot_skip_verification_or_lower_pre_write_guards() {
    for offer in [Offer::Unavailable, Offer::Invalid, Offer::WrongChannel] {
        let (page, readback) = simulate(Behavior::ReadOnly(offer)).unwrap();
        assert!(readback.verified());
        assert!(page.fields().is_empty() && page.draft().grid.is_none());
        assert!(page.edit(&page.draft()).is_err());
        assert_eq!(
            simulate(Behavior::BeforeWrite(offer)).err(),
            Some(UNSUPPORTED)
        );
    }
    let (actual, status) = simulate(Behavior::IgnoredReadOnly).unwrap();
    assert_eq!(status, MISMATCHED);
    assert!(actual.fields().is_empty());
    assert!(actual.readings().contains(&("Brightness", "30".into())));
    for behavior in [Behavior::WrongDevice, Behavior::WrongPage] {
        assert_eq!(simulate(behavior).err(), Some(UNCONFIRMED));
    }
}

#[test]
fn unsafe_effective_timing_survives_a_failed_capability_refresh() {
    for offer in [Offer::Unavailable, Offer::Invalid, Offer::WrongChannel] {
        let (page, confirmation) = simulate(Behavior::Video("5000", offer)).unwrap();
        assert_eq!(page.codec(), Some("h265"));
        assert!(!confirmation.verified());
        assert!(confirmation
            .timing_warning
            .unwrap()
            .contains("unsafe timing"));
        assert!(page
            .readings()
            .contains(&("Keyframe interval", "5000".into())));
    }
}

#[test]
fn image_and_motion_reload_survive_a_capability_outage() {
    for behavior in [Behavior::ReloadImage, Behavior::ReloadMotion] {
        let page = fixture(behavior, |target, section, _| target.read(section)).unwrap();
        let readings = page
            .readings()
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect::<Vec<_>>();
        if page.section == Section::Image {
            assert_eq!(readings, [("Brightness", "45"), ("Contrast", "70")]);
        } else {
            assert_eq!(
                readings,
                [
                    ("Motion detection", "On"),
                    ("Sensitivity", "40"),
                    ("Motion grid", "10 × 2   ·   3 cells watched"),
                ]
            );
        }
        assert!(page.fields().is_empty() && page.draft().grid.is_none());
        assert!(page.edit(&page.draft()).is_err());
    }
}

#[test]
fn unavailable_grid_edits_still_show_the_exact_reported_cells() {
    let page = |source: String| Page::parse(Section::Motion, 101, [0; 32], source, None).unwrap();
    let old = page(GRID.into());
    let new = page(GRID.replace("807F4000", "407F4000"));
    assert_eq!(old.readings(), new.readings());
    assert!(old.reported_grid().unwrap().watched(0, 0));
    let reported = new.reported_grid().unwrap();
    assert!(!reported.watched(0, 0));
    assert!(reported.watched(1, 0));
    let mut draft = new.draft();
    assert!(draft.grid.is_none());
    draft.grid = old.reported_grid().cloned();
    assert_eq!(new.edit(&draft), Err(INVALID));
}

const TRUNCATED: &str =
    "HTTP/1.1 200 OK\r\nContent-Length: 99\r\nConnection: close\r\n\r\n<Response";

fn receive_anonymous_get(socket: &mut BufReader<std::net::TcpStream>) {
    let (headers, body) = receive(socket, "GET / ");
    super::super::tests::assert_anonymous(&headers, simulator_password());
    assert!(body.is_empty());
}

#[test]
fn a_truncated_read_cannot_offer_a_transport_downgrade() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut socket = BufReader::new(listener.accept().unwrap().0);
        receive_anonymous_get(&mut socket);
        socket.get_mut().write_all(TRUNCATED.as_bytes()).unwrap();
    });
    let failure = transport::loopback(&url, "", simulator_password()).unwrap_err();
    server.join().unwrap();
    let cfg = Config::parse(&plain_profile()).unwrap();
    let target = Target::new(Path::new("demo"), &cfg, 0).unwrap();
    assert_eq!(failure, INVALID);
    assert!(!target.offer_legacy_http(failure));
}

#[test]
fn acknowledged_mismatches_return_the_effective_codec_and_grid() {
    for behavior in [Behavior::IgnoredRate, Behavior::IgnoredGrid] {
        let (page, confirmation) = fixture(behavior, |target, section, to| {
            let page = target.read(section)?;
            let mut draft = page.draft();
            if section == Section::Video {
                draft.values[1] = to.into();
            } else {
                draft.grid.as_mut().unwrap().set(8, 1, true);
            }
            target.apply(&page, &draft)
        })
        .unwrap();
        assert_eq!(confirmation.status, Readback::Mismatch);
        assert!(!confirmation.verified());
        assert!(confirmation.timing_warning.is_none());
        if page.section == Section::Video {
            assert_eq!(page.codec(), Some("h265"));
            assert_eq!(page.draft().values, ["H.265", "2000"]);
        } else {
            assert_eq!(page.draft().grid.unwrap().count(), 0);
        }
    }
}

#[test]
fn invalid_put_replies_still_show_effective_video_timing_without_acknowledging_the_write() {
    for reply in [
        TRUNCATED,
        "HTTP/1.1 303 See Other\r\nLocation: /other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        "HTTP/1.1 501 Not Implemented\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\n<wrong>",
    ] {
        let (page, result) = simulate(Behavior::InvalidVideoReply(reply)).unwrap();
        assert_eq!(result.status, Readback::Unconfirmed);
        assert!(!result.verified());
        assert_eq!(page.codec(), Some("h265"));
        assert!(result.timing_warning.unwrap().contains("unsafe timing"));
        assert!(page
            .readings()
            .contains(&("Keyframe interval", "5000".into())));
    }
}

#[test]
fn video_readback_warns_about_unsafe_timing_after_the_put_reply_is_lost() {
    for offer in [Offer::Normal, Offer::Unavailable, Offer::RepairGop] {
        let page = fixture(Behavior::LostVideoReply(offer), |target, section, to| {
            let page = target.read(section)?;
            let mut draft = page.draft();
            draft.values[0] = to.into();
            let (reported, status) = target.apply(&page, &draft)?;
            assert_eq!(status.status, Readback::Unconfirmed);
            assert!(!status.verified());
            assert!(status.timing_warning.unwrap().contains("unsafe timing"));
            assert_eq!(reported.codec(), Some("h265"));
            target.read(section)
        })
        .unwrap();
        assert_eq!(page.codec(), Some("h265"));
        assert!(page.timing_warning().unwrap().contains("unsafe timing"));
        if matches!(offer, Offer::RepairGop) {
            let mut draft = page.draft();
            assert_eq!(draft.values, ["H.265", "2000", "5000"]);
            assert!(page.fields()[2].replacement_only());
            assert!(page.review(&draft).is_err());
            draft.values[2] = "30".into();
            assert_eq!(page.review(&draft), Ok(None));
            assert!(page
                .edit(&draft)
                .unwrap()
                .contains("<GovLength>30</GovLength>"));
            continue;
        }
        assert!(page
            .readings()
            .contains(&("Keyframe interval", "5000".into())));
        if matches!(offer, Offer::Normal) {
            assert_eq!(page.draft().values, ["H.265", "2000"]);
        } else {
            assert!(page.readings().contains(&("Frame rate", "20 fps".into())));
            assert!(page.fields().is_empty());
        }
    }
}

#[test]
fn video_reload_reports_the_codec_even_when_the_page_is_read_only() {
    for offer in [Offer::Missing, Offer::Unavailable, Offer::Invalid] {
        for (reported, expected) in [("H.264", "h264"), ("H265", "h265")] {
            let page = fixture(
                Behavior::ReloadVideo(reported, offer),
                |target, section, _| target.read(section),
            )
            .unwrap();
            assert_eq!(page.codec(), Some(expected));
            assert_eq!(page.timing_warning(), None);
            assert_eq!(page.editable().err(), Some(UNSUPPORTED));
        }
    }
}

#[test]
fn changed_profile_or_missing_credentials_stop_before_contact() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("demo.toml");
    let mut cfg = Config::parse(&secure_profile()).unwrap();
    let target = Target::new(&path, &cfg, 0).unwrap();
    std::fs::write(&path, rotated_profile(&secure_profile())).unwrap();
    assert_eq!(target.check().err(), Some(CONFIG));
    cfg.password.clear();
    assert!(Target::new(&path, &cfg, 0).is_err());
    assert!(transport::put(
        "https://127.0.0.1:1/",
        "demo",
        simulator_password(),
        "@file",
        None,
        transport::WriteMode::VerifiedHttps
    )
    .is_err());
}

#[test]
fn one_writer_per_device_across_channels_profiles_and_protocols() {
    let cfg = Config::parse(&secure_profile()).unwrap();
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
fn busy_retry_checks_freshness_before_writing() {
    let result = fixture(Behavior::Edited, |target, section, _| {
        let page = target.read(section)?;
        let mut draft = page.draft();
        draft.values[0] = "45".into();
        let held = target.reserve()?;
        assert_eq!(target.apply(&page, &draft).err(), Some(BUSY));
        drop(held);
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            match target.apply(&page, &draft) {
                Err(BUSY) if std::time::Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5))
                }
                result => return result,
            }
        }
    });
    assert_eq!(result.err(), Some(CHANGED));
}

#[test]
fn frame_rate_ranges_keep_hundredths_in_the_draft_and_xml() {
    for (min, max, step, current, next, shown) in [
        (500, 2000, 100, 1000, 1200, "12 fps"),
        (100, 600, 25, 275, 325, "3.25 fps"),
    ] {
        let source = VIDEO.replace(">2000<", &format!(">{current}<"));
        let caps = VIDEO_CAP.replace(
            "opt=\"500,1000,2000\"",
            &format!("min=\"{min}\" max=\"{max}\" step=\"{step}\""),
        );
        let page = parse(Section::Video, &source, &caps).unwrap();
        let mut draft = page.draft();
        let field = &page.fields()[1];
        assert!(field.frame_rate());
        assert_eq!(draft.values[1], current.to_string());
        draft.values[1] = (next + 1).to_string();
        assert_eq!(page.edit(&draft), Err(INVALID));
        draft.values[1] = next.to_string();
        assert_eq!(field.display(&draft.values[1]), shown);
        assert!(page
            .edit(&draft)
            .unwrap()
            .contains(&format!("<maxFrameRate>{next}</maxFrameRate>")));
    }
}

#[test]
fn replace_unadvertised_keyframe_interval_only_by_explicit_valid_choice() {
    let source = VIDEO.replace(">30<", ">5000<");
    for allowed in [r#"min="1" max="4096""#, r#"opt="30,600""#] {
        let caps = VIDEO_CAP.replace("</Video>", &format!("<GovLength {allowed}/></Video>"));
        let page = parse(Section::Video, &source, &caps).unwrap();
        let mut draft = page.draft();
        assert_eq!(draft.values, ["H.264", "2000", "5000"]);
        assert!(page.edit(&draft).is_err());
        for invalid in ["4097", "600", "0", "030"] {
            draft.values[2] = invalid.into();
            assert!(page.edit(&draft).is_err());
        }
        draft.values[2] = "30".into();
        assert_eq!(page.review(&draft), Ok(None));
        assert_eq!(page.edit(&draft).unwrap(), VIDEO);
    }
    let caps = r#"<StreamingChannel><Video><GovLength min="1" max="101" step="5"/></Video></StreamingChannel>"#;
    let page = parse(Section::Video, &source, caps).unwrap();
    let mut draft = page.draft();
    draft.values[0] = "30".into();
    assert_eq!(page.review(&draft), Err(INVALID));
    draft.values[0] = "31".into();
    assert_eq!(page.review(&draft), Ok(None));
    for invalid in [r#"opt="""#, r#"opt="other""#, r#"min="1" max="8192""#] {
        let caps =
            format!("<StreamingChannel><Video><GovLength {invalid}/></Video></StreamingChannel>");
        assert!(parse(Section::Video, &source, &caps).is_err());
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
    let effective = page.readback(&draft, &after).unwrap();
    assert!(!effective.verified());
    assert!(effective.timing_warning.unwrap().contains("unsafe timing"));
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
                simulator_password(),
                IMAGE,
                Some(revision),
                transport::WriteMode::VerifiedHttps
            ),
            Err(transport::Failure::NotSent(INVALID))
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
    let dangerous = page
        .readback(&codec, &after(&edited.replace(">31<", ">300<")))
        .unwrap();
    assert!(!dangerous.verified());
    assert!(dangerous.timing_warning.unwrap().contains("unsafe timing"));
    let rejected = after(&source.replace(">31<", ">300<"));
    let mismatch = page.readback(&codec, &rejected).unwrap();
    assert_eq!(mismatch.status, Readback::Mismatch);
    assert!(!mismatch.verified());
    assert!(mismatch.timing_warning.unwrap().contains("unsafe timing"));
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

const VIDEO: &str = r#"<StreamingChannel><id>101</id><Video><videoInputChannelID>1</videoInputChannelID><videoCodecType>H.264</videoCodecType><maxFrameRate>2000</maxFrameRate><GovLength>30</GovLength></Video></StreamingChannel>"#;
const VIDEO_CAP: &str = r#"<StreamingChannel><Video><videoCodecType opt="H.264,H.265"/><maxFrameRate opt="500,1000,2000"/></Video></StreamingChannel>"#;

#[test]
fn a_frame_rate_edit_cannot_silently_change_a_read_only_codec() {
    let caps = VIDEO_CAP.replace(r#"<videoCodecType opt="H.264,H.265"/>"#, "");
    let page = parse(Section::Video, VIDEO, &caps).unwrap();
    let mut draft = page.draft();
    assert_eq!(draft.values, ["2000"]);
    draft.values[0] = "1000".into();
    let edited = page.edit(&draft).unwrap();
    let reported = |encoding: &str| {
        let xml = edited.replace("<videoCodecType>H.264</videoCodecType>", encoding);
        let after = Page::parse(Section::Video, 101, [0; 32], xml, None).unwrap();
        page.readback(&draft, &after).unwrap()
    };
    assert!(reported("<videoCodecType>H264</videoCodecType>").verified());
    for encoding in [
        "<videoCodecType>H.265</videoCodecType>",
        "<videoCodecType>MJPEG</videoCodecType>",
        "",
    ] {
        let result = reported(encoding);
        assert!(result.timing_warning.is_none());
        assert_eq!(result.status, Readback::Adjusted);
        assert!(!result.verified());
    }
}

#[test]
fn discovery_only_offers_controls_with_patchable_source_text() {
    for value in ["&#51;0", "<![CDATA[30]]>"] {
        let encoded = IMAGE.replace(" 30 ", value);
        assert_eq!(
            parse(Section::Image, &encoded, CAP).err(),
            Some(UNSUPPORTED)
        );
        let caps = CAP.replace("</Color>", r#"<contrastLevel opt="70,80"/></Color>"#);
        let page = parse(Section::Image, &encoded, &caps).unwrap();
        let mut draft = page.draft();
        assert_eq!(draft.values, ["70"]);
        draft.values[0] = "80".into();
        assert_eq!(page.edit(&draft).unwrap(), encoded.replace(">70<", ">80<"));
    }
    let source = VIDEO.replace("</Video>", "<videoResolutionWidth>1280</videoResolutionWidth><videoResolutionHeight>720</videoResolutionHeight></Video>");
    let caps = VIDEO_CAP.replace(
        "</Video>",
        r#"<videoResolutionWidth opt="1280,1920"/><videoResolutionHeight opt="720,1080"/></Video>"#,
    );
    for encoded in [
        source.replace(">1280<", ">&#49;280<"),
        source.replace(">720<", "><![CDATA[720]]><"),
    ] {
        let page = parse(Section::Video, &encoded, &caps).unwrap();
        assert_eq!(page.draft().values, ["H.264", "2000"]);
    }
    let encoded = GRID.replace("807F4000", "&#56;07F4000");
    let page = parse(Section::Motion, &encoded, GRID_CAP).unwrap();
    assert!(page.draft().grid.is_none());
    let mut draft = page.draft();
    draft.values[1] = "60".into();
    let edited = page.edit(&draft).unwrap();
    let reset = parse(
        Section::Motion,
        &edited.replace("&#56;07F4000", "00000000"),
        GRID_CAP,
    )
    .unwrap();
    assert_eq!(
        page.readback(&draft, &reset).unwrap().status,
        Readback::GridChanged
    );
}

#[test]
fn explicit_option_lists_never_fall_back_to_a_range() {
    let rates = (5..=133)
        .map(|rate| (100 * rate).to_string())
        .collect::<Vec<_>>();
    let cap = |attributes: &str| {
        format!(
            r#"<StreamingChannel><Video><maxFrameRate min="500" max="13300" {attributes}/></Video></StreamingChannel>"#
        )
    };
    let opts = |n: usize| cap(&format!("opt=\"{}\"", rates[..n].join(",")));
    assert_eq!(
        parse(Section::Video, VIDEO, &opts(129)).err(),
        Some(UNSUPPORTED)
    );
    assert_eq!(
        parse(Section::Video, VIDEO, &cap("opt=\"\"")).err(),
        Some(UNSUPPORTED)
    );
    let page = parse(Section::Video, VIDEO, &opts(128)).unwrap();
    let mut draft = page.draft();
    draft.values[0] = "501".into();
    assert!(page.edit(&draft).is_err());
    let range = parse(Section::Video, VIDEO, &cap("")).unwrap();
    assert!(range.edit(&draft).is_ok());
}

#[test]
fn codec_only_readback_compares_decimal_intervals_in_both_directions() {
    let caps = VIDEO_CAP.replace("</Video>", r#"<GovLength opt="30,31"/></Video>"#);
    for (before, after, status) in [
        ("030", "30", Readback::Verified),
        ("30", "030", Readback::Verified),
        ("030", "31", Readback::Adjusted),
    ] {
        let source = VIDEO.replace(">30<", &format!(">{before}<"));
        let page = parse(Section::Video, &source, &caps).unwrap();
        let mut draft = page.draft();
        draft.values[0] = "H.265".into();
        assert_eq!(draft.values[2], before);
        let submitted = page.edit(&draft).unwrap();
        assert_eq!(submitted, source.replace("H.264", "H.265"));
        let effective = submitted.replace(&format!(">{before}<"), &format!(">{after}<"));
        let reported = parse(Section::Video, &effective, &caps).unwrap();
        assert_eq!(page.readback(&draft, &reported).unwrap().status, status);
        draft.values[2] = "0030".into();
        assert_eq!(page.edit(&draft), Err(INVALID));
    }
}

#[test]
fn reported_timing_uses_decimal_values_without_changing_draft_rules() {
    for frames in ["0310", "4097", "4294967295", "18446744073709551615"] {
        let source = VIDEO.replace(">30<", &format!(">{frames}<"));
        let page = parse(Section::Video, &source, VIDEO_CAP).unwrap();
        let mut draft = page.draft();
        draft.values[1] = "500".into();
        assert!(page.review(&draft).is_err(), "{frames}");
    }
    let caps = VIDEO_CAP.replace(
        r#"<maxFrameRate opt="500,1000,2000"/>"#,
        r#"<GovLength min="1" max="4096"/>"#,
    );
    let page = parse(Section::Video, &VIDEO.replace(">2000<", ">00500<"), &caps).unwrap();
    let mut draft = page.draft();
    draft.values[1] = "150".into();
    assert!(page.review(&draft).is_err());
    draft.values[1] = "030".into();
    assert_eq!(page.review(&draft), Err(INVALID));
    draft.values[1] = "50".into();
    assert_eq!(page.review(&draft), Ok(None));
}

#[test]
fn readback_compares_reported_fields_instead_of_the_editable_subset() {
    let page = parse(Section::Video, VIDEO, VIDEO_CAP).unwrap();
    let mut draft = page.draft();
    draft.values[0] = "H.265".into();
    draft.values[1] = "1000".into();
    let updated = page.edit(&draft).unwrap();
    let check = |source: &str, caps: &str| {
        let reported = Page::parse(
            Section::Video,
            101,
            [0; 32],
            source.to_owned(),
            Some(caps.to_owned()),
        )?;
        page.readback(&draft, &reported)
    };
    for alias in ["H265", "h.265", "H.265"] {
        let source = updated.replace("H.265", alias);
        assert!(check(&source, VIDEO_CAP).unwrap().verified());
        let fixed = source.replace(">1000<", ">01000<");
        let caps = "<StreamingChannel><Video/></StreamingChannel>";
        assert!(check(&fixed, caps).unwrap().verified());
    }
    for wrong in [
        updated.replace("H.265", "H.264"),
        updated.replace("<videoCodecType>H.265</videoCodecType>", ""),
        updated.replace(">1000<", ">1001<"),
    ] {
        assert_eq!(check(&wrong, VIDEO_CAP), Ok(MISMATCHED));
    }
}

#[test]
fn mismatched_frame_rate_keeps_the_effective_timing_warning_visible() {
    let original = VIDEO.replace(">30<", ">150<");
    let page = parse(Section::Video, &original, VIDEO_CAP).unwrap();
    let mut draft = page.draft();
    draft.values[1] = "1000".into();
    let after = parse(
        Section::Video,
        &original.replace(">2000<", ">1200<"),
        VIDEO_CAP,
    )
    .unwrap();
    let confirmation = page.readback(&draft, &after).unwrap();
    assert_eq!(confirmation.status, Readback::Mismatch);
    assert!(!confirmation.verified());
    assert!(confirmation.timing_warning.unwrap().contains("10 seconds"));
    assert!(after.readings().iter().any(|(_, v)| v == "12 fps"));
}

#[test]
fn readback_assesses_timing_even_beyond_the_editor_bounds() {
    let page = parse(Section::Video, VIDEO, VIDEO_CAP).unwrap();
    let mut draft = page.draft();
    draft.values[0] = "H.265".into();
    let updated = page.edit(&draft).unwrap();
    let check = |fps: &str, frames: &str| {
        let source = updated
            .replace(">2000<", &format!(">{fps}<"))
            .replace(">30<", &format!(">{frames}<"));
        let after = parse(Section::Video, &source, VIDEO_CAP).unwrap();
        page.readback(&draft, &after)
    };
    for (rate, frames) in [
        ("02000", "00600"),
        ("2000", "4097"),
        ("30000", "9000"),
        ("18446744073709551615", "18446744073709551615"),
    ] {
        let result = check(rate, frames).unwrap();
        assert!(!result.verified());
        assert!(result.timing_warning.unwrap().contains("unsafe timing"));
    }
    assert!(check("30000", "3001")
        .unwrap()
        .timing_warning
        .unwrap()
        .contains("10 seconds"));
    assert_eq!(check("30000", "3000").unwrap().timing_warning, None);
    assert_eq!(
        check("18446744073709551615", "1").unwrap().timing_warning,
        None
    );
}

#[test]
fn changed_serial_during_readback_never_confirms_another_cameras_settings() {
    assert_eq!(
        simulate(Behavior::SwappedDuringReadback).err(),
        Some(UNCONFIRMED)
    );
}

#[test]
fn after_a_commit_replay_rejection_still_reads_video_and_warns() {
    for reply in [
        "HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 401 Unauthorized\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 59\r\n\r\n<ResponseStatus><statusCode>4</statusCode></ResponseStatus>",
    ] {
        let (page, confirmation) = simulate(Behavior::ReplayVideo(reply)).unwrap();
        assert_eq!(page.codec(),Some("h265"));
        assert_eq!(confirmation.status,Readback::Unconfirmed);
        assert!(confirmation.timing_warning.unwrap().contains("unsafe timing"));
    }
}

#[test]
fn camera_setup_cannot_replace_the_profile_at_dispatch() {
    let mut busy = false;
    let result = fixture(Behavior::Canceled, |target, section, to| {
        let page = target.read(section)?;
        let mut draft = page.draft();
        draft.values[0] = to.trim().into();
        let setup = std::fs::File::open(target.profile.parent().unwrap()).unwrap();
        let result=target.apply_if(&page,&draft,|| {
            busy=matches!(fs2::FileExt::try_lock_exclusive(&setup),Err(e) if e.kind()==std::io::ErrorKind::WouldBlock);
            false
        });
        fs2::FileExt::try_lock_exclusive(&setup).unwrap();
        result
    });
    assert_eq!(result.err(), Some("Save canceled before sending changes."));
    assert!(busy);
}

#[test]
fn a_stalled_response_cannot_offer_a_transport_downgrade() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut socket = BufReader::new(listener.accept().unwrap().0);
        receive_anonymous_get(&mut socket);
        socket.get_mut().write_all(TRUNCATED.as_bytes()).unwrap();
        // Keep the response outstanding until curl's transfer timeout.
        assert_eq!(socket.read(&mut [0]).unwrap(), 0);
    });
    let failure = transport::loopback(&url, "", simulator_password()).unwrap_err();
    server.join().unwrap();
    let cfg = Config::parse(&plain_profile()).unwrap();
    let target = Target::new(Path::new("demo"), &cfg, 0).unwrap();
    assert!(!target.offer_legacy_http(failure));
    assert!(failure.contains("timed out"));
}

#[test]
fn concurrent_camera_setup_or_external_replacement_stops_before_put() {
    let result = fixture(Behavior::ProfileBusy, |target, section, to| {
        let page = target.read(section)?;
        let mut draft = page.draft();
        draft.values[0] = to.trim().into();
        let setup = std::fs::File::open(target.profile.parent().unwrap()).unwrap();
        fs2::FileExt::try_lock_exclusive(&setup).unwrap();
        target.apply(&page, &draft)
    });
    assert_eq!(result.err(), Some(BUSY));
    assert_eq!(simulate(Behavior::ProfileReplaced).err(), Some(CONFIG));
}
