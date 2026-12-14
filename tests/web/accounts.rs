//! Issue through a separate process while serving requests on loopback.
use super::*;

fn revoke(f: &Fixture, name: &str) -> Result<()> {
    ensure!(
        f.cli().args(["--revoke", name]).output()?.status.success(),
        "Revoke failed"
    );
    Ok(())
}

fn rejected(server: &Server, name: &str, key: &str) -> Result<()> {
    let data = json!({"username":name, "key":key});
    let response = server
        .request("POST /api/login", "", Some(&data), &[])?
        .expect(401);
    assert!(!response.headers.contains_key("set-cookie"));
    Ok(())
}

#[test]
fn startup_requires_a_nonempty_valid_account_set() -> Result<()> {
    let f = Fixture::new()?;
    assert!(f.server(false).is_err());
    f.issue("first", &["--events", "a"])?;
    revoke(&f, "first")?;
    assert!(f.server(false).is_err());
    f.issue("next", &["--events", "b"])?;
    let dir = f.config.with_file_name("test.toml.web-access");
    fs::copy(dir.join("next.toml"), dir.join("different.toml"))?;
    assert!(f.server(false).is_err());
    Ok(())
}

fn desktop_stamp(f: &Fixture) -> Result<[u8; 32]> {
    use kestrel_wall::accounts;
    let cfg = Config::load(&f.config)?;
    let users = accounts::list(&cfg, &accounts::resolved_directory(&f.config))?;
    accounts::viewer_revision(&cfg, &users)
}

#[test]
fn desktop_session_rejects_changed_profiles_and_never_mutates_accounts() -> Result<()> {
    let f = Fixture::new()?;
    let key = f.issue("first", &["--events", "a"])?;
    let earlier = desktop_stamp(&f)?;
    f.issue("another", &["--events", "b"])?;
    assert!(f.launch(false, Some(earlier)).is_err());
    let reviewed = desktop_stamp(&f)?;
    let config = fs::read_to_string(&f.config)?;
    fs::write(&f.config, config.replace("Camera b", "Camera B"))?;
    assert!(f.launch(false, Some(reviewed)).is_err());
    for flags in [&["--revoke", "first"][..], &["--sample"], &[]] {
        let output = f.cli().arg("--viewer-session").args(flags).output()?;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
    f.server(false)?.login("first", &key)?;
    Ok(())
}

#[test]
fn closing_the_desktop_pipe_ends_only_its_own_session_even_with_a_stalled_request() -> Result<()> {
    let f = Fixture::new()?;
    let key = f.issue("first", &["--events", "a"])?;
    f.issue("another", &["--events", "b"])?;
    let standalone = f.server(false)?;
    let cookie = standalone.login("first", &key)?;
    let mut owned = f.launch(false, Some(desktop_stamp(&f)?))?;
    owned.login("first", &key)?;
    let mut stalled = TcpStream::connect_timeout(&owned.addr.into(), TIMEOUT)?;
    stalled.write_all(b"GET / HTTP/1.1\r\n")?;
    drop(owned.child.stdin.take());
    let until = Instant::now() + TIMEOUT;
    loop {
        if let Some(status) = owned.child.try_wait()? {
            assert!(status.success());
            break;
        }
        ensure!(Instant::now() < until, "Companion outlived the desktop");
        thread::sleep(Duration::from_millis(20));
    }
    standalone.get("/api/cameras", &cookie)?.expect(200);
    Ok(())
}

#[test]
fn issuing_and_rotating_credentials_never_transfers_old_cookies_or_handles() -> Result<()> {
    let f = Fixture::new()?;
    let original = f.issue("first", &["--events", "a"])?;
    let server = f.server(false)?;
    let first = server.login("first", &original)?;
    let second = f.issue("second", &["--events", "b"])?;
    let guest = server.login_after_issue("second", &second)?;
    server.get("/api/cameras/a/events", &guest)?.expect(404);
    server.get("/api/cameras/b/events", &first)?.expect(404);
    let events = server.get("/api/cameras/b/events", &guest)?.json()?;
    let id = events["events"][0]["clips"][0]["id"]
        .as_str()
        .context("Missing clip")?;
    let clip = format!("/api/cameras/b/clips/{id}");
    assert_eq!(server.get(&clip, &guest)?.expect(200).body, b"abcdefghij");
    revoke(&f, "second")?;
    let rotated = f.issue("second", &["--live", "c", "--events", "b"])?;
    // No intervening request with the old cookie before reissuing its name.
    let fresh = server.login_after_issue("second", &rotated)?;
    rejected(&server, "second", &second)?;
    server.get("/api/cameras", &guest)?.expect(401);
    server.get(&clip, &guest)?.expect(401);
    server.get(&clip, &fresh)?.expect(404);
    server.get("/api/cameras/b/events", &fresh)?.expect(200);
    server.get("/api/cameras/c/events", &fresh)?.expect(404);
    let list = server.get("/api/cameras", &fresh)?.json()?;
    assert_eq!(list["cameras"].as_array().unwrap().len(), 2);
    server.get("/api/cameras/a/events", &first)?.expect(200);
    Ok(())
}

#[test]
fn damaged_or_changed_camera_files_cannot_authorize_new_streams() -> Result<()> {
    let f = Fixture::new()?;
    let key = f.issue("first", &["--events", "a"])?;
    let server = f.server(false)?;
    let first = server.login("first", &key)?;
    let original = fs::read_to_string(&f.config)?;
    fs::write(
        &f.config,
        original.replace("internal-b", "different-source"),
    )?;
    let second = f.issue("second", &["--events", "b"])?;
    rejected(&server, "second", &second)?;
    // A previously valid source for A does not authorize an account issued
    // against a different overall configuration either.
    let same = f.issue("also", &["--events", "a"])?;
    rejected(&server, "also", &same)?;
    fs::write(&f.config, &original)?;
    let next = f.issue("third", &["--events", "c"])?;
    rejected(&server, "third", &next)?;
    rejected(&server, "second", &second)?;
    server.get("/api/cameras/a/events", &first)?.expect(200);
    // Deleting the stale profile makes the remaining grants unambiguous.
    revoke(&f, "second")?;
    let third = server.login_after_issue("third", &next)?;
    server.get("/api/cameras/c/events", &third)?.expect(200);
    Ok(())
}

#[test]
fn replacing_the_access_directory_cannot_import_another_set_of_keys() -> Result<()> {
    let f = Fixture::new()?;
    let first = f.issue("first", &["--events", "a"])?;
    let server = f.server(false)?;
    let old = server.login("first", &first)?;
    let dir = f.config.with_file_name("test.toml.web-access");
    fs::rename(&dir, f.dir.path().join("original"))?;
    let new = f.issue("first", &["--events", "b"])?;
    server.get("/api/cameras", &old)?.expect(401);
    rejected(&server, "first", &first)?;
    rejected(&server, "first", &new)?;
    Ok(())
}
