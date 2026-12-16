//! Black-box tests. Each test owns its process, accounts, camera fixtures and
//! loopback port. Live preview tests use only disposable loopback listeners.
use anyhow::{ensure, Context, Result};
use gst::prelude::*;
use kestrel_wall::{activity, model::Config, zones};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpStream},
    os::unix::fs::MetadataExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[path = "web/accounts.rs"]
mod accounts;
#[path = "web/events.rs"]
mod events;

const BIN: &str = env!("CARGO_BIN_EXE_kestrel-web");
const TIMEOUT: Duration = Duration::from_secs(10);

struct Fixture {
    dir: tempfile::TempDir,
    config: PathBuf,
    store: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("test.toml");
        let store = dir.path().join("private-media");
        fs::create_dir(&store)?;
        let db = Connection::open(store.join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path PRIMARY KEY,start_time REAL,end_time REAL,bytes);
             CREATE TABLE motion_clips(path TEXT PRIMARY KEY,camera TEXT,start_time REAL,end_time REAL,
                bytes INTEGER,inode INTEGER,modified TEXT,state INTEGER);
             CREATE TABLE motion_origins(path TEXT PRIMARY KEY,source TEXT NOT NULL);
             CREATE VIEW motion_events AS SELECT camera,start_time,end_time FROM recordings;
             CREATE VIEW event AS SELECT *,camera AS id,'test' AS label FROM motion_events;",
        )?;
        let mut text = toml::to_string(&json!({
            "store": store,
            "recordings": store,
            "archive_db": store.join("index.db"),
            "username": "fixture-user",
            "password": "fixture-password",
        }))?;
        for (id, data) in [("a", "0123456789"), ("b", "abcdefghij"), ("c", "hidden")] {
            text.push_str(&format!(
                "[[camera]]\nid='{id}'\nname='Camera {id}'\ncodec='h264'\nurl='rtsps://127.0.0.1:1/internal-{id}'\n"
            ));
            let path = store.join(format!("private-{id}.mp4"));
            fs::write(&path, data)?;
            db.execute(
                "INSERT INTO recordings VALUES(?1,?2,100,110,?3)",
                (id, path.to_str().unwrap(), data.len()),
            )?;
        }
        fs::write(&config, text)?;
        let cfg = Config::load(&config)?;
        for cam in &cfg.camera {
            let path = store.join(format!("private-{}.mp4", cam.id));
            let info = path.metadata()?;
            let stamp = format!("{}-{}", info.mtime(), info.mtime_nsec());
            let file = path.to_str().unwrap();
            db.execute(
                "INSERT INTO motion_clips VALUES(?1,?2,100,110,?3,?4,?5,1)",
                (file, &cam.id, info.len(), info.ino(), stamp),
            )?;
            db.execute(
                "INSERT INTO motion_origins VALUES(?1,?2)",
                (file, kestrel_wall::model::stream_identity(cam)),
            )?;
        }
        Ok(Self { dir, config, store })
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.arg(&self.config)
            .env("XDG_CONFIG_HOME", self.dir.path())
            .stdin(Stdio::null());
        cmd
    }

    fn zone_path(&self, id: &str) -> Result<PathBuf> {
        let cfg = Config::load(&self.config)?;
        let cam = cfg
            .camera
            .iter()
            .find(|cam| cam.id == id)
            .context("Missing camera")?;
        Ok(zones::camera_path(&self.config, cam))
    }

    fn issue(&self, name: &str, grants: &[&str]) -> Result<String> {
        let keys = tempfile::tempdir()?;
        let path = keys.path().join("one-time-key");
        let output = self
            .cli()
            .args(["--issue", name, "--key-out"])
            .arg(&path)
            .args(grants)
            .output()?;
        ensure!(output.status.success(), "Key issuance failed");
        let key = fs::read_to_string(&path)?.trim().to_owned();
        let profile = self
            .config
            .with_file_name(format!("test.toml.web-access/{name}.toml"));
        assert_eq!(key.len(), 64);
        assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
        assert_eq!(profile.metadata()?.mode() & 0o777, 0o600);
        assert!(!fs::read_to_string(profile)?.contains(&key));
        assert!(!String::from_utf8_lossy(&output.stdout).contains(&key));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(&key));
        Ok(key)
    }

    fn server(&self, sample: bool) -> Result<Server> {
        self.launch(sample, None)
    }

    fn launch(&self, sample: bool, viewer: Option<[u8; 32]>) -> Result<Server> {
        let mut cmd = self.cli();
        if sample {
            cmd.arg("--sample");
        }
        if viewer.is_some() {
            cmd.arg("--viewer-session").stdin(Stdio::piped());
        }
        let child = cmd.args(["--port", "0"]).stdout(Stdio::piped()).spawn()?;
        // Install cleanup before any fallible startup checks.
        let mut server = Server {
            child,
            addr: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        };
        if let Some(stamp) = viewer {
            server.child.stdin.as_mut().unwrap().write_all(&stamp)?;
        }
        let out = server.child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(BufReader::new(out).lines().next());
        });
        let banner = rx
            .recv_timeout(TIMEOUT)?
            .context("Server exited before startup")??;
        server.addr = banner
            .trim_end_matches('/')
            .split_once("http://")
            .context("Missing listener address")?
            .1
            .parse()?;
        assert_eq!(server.addr.ip(), &Ipv4Addr::LOCALHOST);
        assert_ne!(server.addr.port(), 0);
        Ok(server)
    }
}

struct Server {
    child: Child,
    addr: SocketAddrV4,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Response {
    code: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Response {
    #[track_caller]
    fn expect(self, code: u16) -> Self {
        assert_eq!(self.code, code);
        self
    }

    fn json(self) -> Result<Value> {
        let reply = self.expect(200);
        assert!(reply.headers["content-type"].starts_with("application/json"));
        let text = std::str::from_utf8(&reply.body)?;
        for forbidden in [
            "rtsp:",
            "rtsps:",
            "internal-",
            "fixture-",
            "private-media",
            ".mp4",
            "key_sha256",
        ] {
            assert!(!text.contains(forbidden), "Private data in JSON");
        }
        Ok(serde_json::from_str(text)?)
    }
}

impl Server {
    // A fresh connection per request, with no automatic cookies or redirects.
    fn request(
        &self,
        route: &str,
        cookie: &str,
        data: Option<&Value>,
        extra: &[(&str, &str)],
    ) -> Result<Response> {
        let host = self.addr.to_string();
        let origin = format!("http://{host}");
        let mut headers = HashMap::from([("Host", host.as_str())]);
        if !cookie.is_empty() {
            if let Some((value, proof)) = cookie.split_once('|') {
                headers.insert("Cookie", value);
                headers.insert("X-Kestrel-Session", proof);
            } else {
                headers.insert("Cookie", cookie);
            }
        }
        if data.is_some() {
            headers.insert("Content-Type", "application/json");
            headers.insert("Origin", &origin);
        }
        for &(name, value) in extra {
            if value.is_empty() {
                headers.remove(name);
            } else {
                headers.insert(name, value);
            }
        }
        let body = data.map(Value::to_string).unwrap_or_default();
        let mut stream = TcpStream::connect_timeout(&self.addr.into(), TIMEOUT)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        write!(
            stream,
            "{route} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        )?;
        for (name, value) in headers {
            write!(stream, "{name}: {value}\r\n")?;
        }
        write!(stream, "\r\n{body}")?;
        let mut bytes = Vec::new();
        stream.take(3 * 1024 * 1024).read_to_end(&mut bytes)?;
        let split = bytes
            .windows(4)
            .position(|b| b == b"\r\n\r\n")
            .context("Missing HTTP headers")?;
        let mut fields = std::str::from_utf8(&bytes[..split])?.lines();
        let code = fields
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .context("Missing status")?
            .parse()?;
        let headers: HashMap<_, _> = fields
            .filter_map(|h| h.split_once(':'))
            .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_owned()))
            .collect();
        assert!((code == 304 || !(300..400).contains(&code)) && !headers.contains_key("location"));
        assert_eq!(headers["cache-control"], "private, no-store");
        assert_eq!(headers["cross-origin-resource-policy"], "same-origin");
        Ok(Response {
            code,
            headers,
            body: bytes.split_off(split + 4),
        })
    }

    fn get(&self, path: &str, cookie: &str) -> Result<Response> {
        self.request(&format!("GET {path}"), cookie, None, &[])
    }

    fn login(&self, user: &str, key: &str) -> Result<String> {
        self.sign_in(user, key, false)
    }

    // Only grants issued while this process is running can still be
    // awaiting asynchronous publication. Never retry a revocation check.
    fn login_after_issue(&self, user: &str, key: &str) -> Result<String> {
        self.sign_in(user, key, true)
    }

    fn sign_in(&self, user: &str, key: &str, wait_for_grant: bool) -> Result<String> {
        let body = json!({"username":user, "key":key});
        let deadline = Instant::now() + Duration::from_secs(5);
        let res = loop {
            let res = self.request("POST /api/login", "", Some(&body), &[])?;
            if !wait_for_grant || res.code != 401 || Instant::now() >= deadline {
                break res.expect(204);
            }
            assert!(!res.headers.contains_key("set-cookie"));
            thread::sleep(Duration::from_millis(300));
        };
        let value = &res.headers["set-cookie"];
        assert!(
            value.starts_with(&format!("kestrel_session_{}=", self.addr.port()))
                && !value.contains(key)
        );
        let proof = &res.headers["x-kestrel-session"];
        assert_eq!(proof.len(), 64);
        assert!(!value.contains(proof) && proof != key);
        for attribute in ["HttpOnly", "SameSite=Strict", "Path=/api"] {
            assert!(value.split("; ").any(|a| a == attribute));
        }
        Ok(format!("{}|{proof}", value.split(';').next().unwrap()))
    }
}

#[test]
fn switching_a_launch_link_cannot_revoke_another_site_or_restore_sessions() -> Result<()> {
    use std::os::unix::fs::symlink;
    let mut first = Fixture::new()?;
    let second = Fixture::new()?;
    let concrete = first.config.clone();
    let key = first.issue("reader", &["--events", "a"])?;
    let other_key = second.issue("reader", &["--events", "b"])?;
    first.config = first.dir.path().join("current.toml");
    let link = |dest: &std::path::Path| -> Result<()> {
        let next = first.dir.path().join("new.toml");
        symlink(dest, &next)?;
        fs::rename(next, &first.config)?;
        Ok(())
    };
    link(&concrete)?;
    let server = first.server(false)?;
    let cookie = server.login("reader", &key)?;
    server.get("/api/cameras", &cookie)?.expect(200);
    link(&second.config)?;
    let revoke = first.cli().args(["--revoke", "reader"]).output()?;
    assert!(!revoke.status.success());
    assert!(String::from_utf8_lossy(&revoke.stderr).contains("concrete configuration"));
    let other = second.server(false)?;
    let other_cookie = other.login("reader", &other_key)?;
    server.get("/api/cameras", &cookie)?.expect(401);
    link(&concrete)?;
    server.get("/api/cameras", &cookie)?.expect(401);
    let login = json!({"username":"reader","key":key});
    server
        .request("POST /api/login", "", Some(&login), &[])?
        .expect(401);
    drop(server);
    let server = first.server(false)?;
    let cookie = server.login("reader", &key)?;
    assert!(Command::new(BIN)
        .arg(concrete)
        .args(["--revoke", "reader"])
        .output()?
        .status
        .success());
    server.get("/api/cameras", &cookie)?.expect(401);
    other.get("/api/cameras", &other_cookie)?.expect(200);
    Ok(())
}

#[test]
fn other_loopback_ports_cannot_reuse_a_cookie_or_a_different_sessions_clip() -> Result<()> {
    let f = Fixture::new()?;
    let key = f.issue("reader", &["--events", "a"])?;
    let server = f.server(false)?;
    let first = server.login("reader", &key)?;
    let second = server.login("reader", &key)?;
    let (cookie, proof) = first.split_once('|').unwrap();
    let (other, _) = second.split_once('|').unwrap();
    server.get("/api/cameras", cookie)?.expect(401);
    server
        .get("/api/cameras/a/events", &format!("{other}|{proof}"))?
        .expect(401);
    server
        .request("POST /api/logout", cookie, Some(&json!({})), &[])?
        .expect(401);
    server
        .request(
            "POST /api/logout",
            &format!("{other}|{proof}"),
            Some(&json!({})),
            &[],
        )?
        .expect(401);
    let path = "/api/cameras/a/events";
    let clips = server.get(path, &first)?.expect(200).json()?;
    let id = clips["events"][0]["clips"][0]["id"]
        .as_str()
        .context("Missing clip")?;
    let clip = format!("/api/cameras/a/clips/{id}");
    let alias = server.get(path, &second)?.expect(200).json()?;
    assert_ne!(alias["events"][0]["clips"][0]["id"], id);
    // A media element does not attach the custom header to range requests.
    let bytes = server
        .request(
            &format!("GET {clip}"),
            cookie,
            None,
            &[("Range", "bytes=0-2")],
        )?
        .expect(206);
    assert_eq!(bytes.body, b"012");
    server.get(&clip, other)?.expect(404);
    server
        .get(&format!("{clip}/compatible"), other)?
        .expect(404);
    server.get(&clip, "")?.expect(401);
    let another = f.server(false)?;
    let different = another.login("reader", &key)?;
    let (parallel, _) = different.split_once('|').unwrap();
    server
        .get("/api/cameras", &format!("{parallel}; {cookie}|{proof}"))?
        .expect(200);
    server
        .get("/api/cameras", &format!("{cookie}; {cookie}|{proof}"))?
        .expect(401);
    another.get("/api/cameras", &first)?.expect(401);
    for _ in 0..2 {
        let retired = server
            .request("POST /api/logout", &first, Some(&json!({})), &[])?
            .expect(204);
        assert!(!retired.headers.contains_key("set-cookie"));
        server.get(&clip, cookie)?.expect(401);
        server.get("/api/cameras", &second)?.expect(200);
    }
    Ok(())
}

#[test]
fn account_lifecycle_and_request_boundaries() -> Result<()> {
    let f = Fixture::new()?;
    let dest = f.store.join("key");
    let create = || {
        let mut cmd = f.cli();
        cmd.args(["--issue", "reader", "--key-out"]).arg(&dest);
        cmd
    };
    for grants in [["--live", "unknown"], ["--zones", "a"], ["--events", "a,a"]] {
        assert!(!create().args(grants).output()?.status.success());
        assert!(!dest.exists());
    }
    fs::write(&dest, "preserve")?;
    assert!(!create().args(["--live", "a"]).output()?.status.success());
    assert_eq!(fs::read(&dest)?, b"preserve");
    let key = f.issue("reader", &["--events", "a"])?;
    assert!(f.issue("reader", &["--live", "b"]).is_err());
    assert!(f.issue("editor", &["--live", "b", "--zones", "a"]).is_err());
    let server = f.server(false)?;
    let landing = server.get("/", "")?.expect(200);
    assert!(landing.headers["content-security-policy"].contains("frame-ancestors 'none'"));
    let data = json!({"username":"reader","key":key});
    let login =
        |headers: &[(&str, &str)]| server.request("POST /api/login", "", Some(&data), headers);
    for header in [
        ("Host", "other.invalid"),
        ("Origin", ""),
        ("Origin", "http://other.invalid"),
        ("Sec-Fetch-Site", "cross-site"),
    ] {
        let res = login(&[header])?.expect(403);
        assert!(!res.headers.contains_key("set-cookie"));
    }
    let wrong = json!({"username":"reader","key":"0".repeat(64)});
    server
        .request("POST /api/login", "", Some(&wrong), &[])?
        .expect(401);
    let cookie = server.login("reader", &key)?;
    for invalid in [
        "",
        "kestrel_session=invalid",
        &format!("kestrel_session={key}"),
    ] {
        server.get("/api/cameras", invalid)?.expect(401);
    }
    server
        .request(
            "GET /api/cameras",
            &cookie,
            None,
            &[("Host", "other.invalid")],
        )?
        .expect(403);
    server
        .request("POST /api/logout", &cookie, None, &[])?
        .expect(403);
    server.get("/api/cameras", &cookie)?.expect(200);
    let logout = server
        .request("POST /api/logout", &cookie, Some(&json!({})), &[])?
        .expect(204);
    assert!(!logout.headers.contains_key("set-cookie"));
    server.get("/api/cameras", &cookie)?.expect(401);

    let old = server.login("reader", &key)?;
    assert!(f
        .cli()
        .args(["--revoke", "reader"])
        .output()?
        .status
        .success());
    server.get("/api/cameras", &old)?.expect(401);
    login(&[])?.expect(401);
    let fresh = f.issue("reader", &["--live", "b"])?;
    let replacement = server.login_after_issue("reader", &fresh)?;
    server.get("/api/cameras", &replacement)?.expect(200);
    server.get("/api/cameras", &old)?.expect(401);
    login(&[])?.expect(401);
    drop(server);
    let server = f.server(false)?;
    server.get("/api/cameras", &old)?.expect(401);
    server
        .request("POST /api/login", "", Some(&data), &[])?
        .expect(401);
    let cookie = server.login("reader", &fresh)?;
    let list = server.get("/api/cameras", &cookie)?.json()?;
    assert_eq!(
        list["cameras"],
        json!([{"id":"b","name":"Camera b","live":true,"events":false,"zones":false}])
    );
    Ok(())
}

#[test]
fn grants_are_checked_per_camera_and_action() -> Result<()> {
    let f = Fixture::new()?;
    let operator = f.issue(
        "operator",
        &["--live", "a", "--zones", "a", "--events", "b"],
    )?;
    let guest = f.issue("guest", &["--live", "a", "--events", "a"])?;
    let server = f.server(false)?;
    let op = server.login("operator", &operator)?;
    let guest = server.login("guest", &guest)?;
    let list = server.get("/api/cameras", &op)?.json()?;
    assert_eq!(
        list["cameras"],
        json!([
            {"id":"a","name":"Camera a","live":true,"events":false,"zones":true},
            {"id":"b","name":"Camera b","live":false,"events":true,"zones":false},
        ])
    );
    for path in [
        "a/events",
        "b/preview.jpg",
        "b/zones",
        "c/events",
        "c/preview.jpg",
        "c/zones",
    ] {
        server
            .get(&format!("/api/cameras/{path}"), &op)?
            .expect(404);
    }
    for path in ["a/events", "a/preview.jpg", "a/zones", "a/clips/unknown"] {
        server.get(&format!("/api/cameras/{path}"), "")?.expect(401);
    }
    let zones = "/api/cameras/a/zones";
    let saved =
        json!({"sensitivity":73, "zones":[{"x":0.25,"y":0.5,"w":0.5,"h":0.5,"exclude":false}]});
    server.get(zones, &guest)?.expect(404);
    // A continuous recorder has no motion comparisons to test.
    server
        .request("POST /api/cameras/a/zone-test", &op, Some(&saved), &[])?
        .expect(404);
    let initial = server.get(zones, &op)?;
    let tag = initial.headers["etag"].clone();
    assert_eq!(initial.json()?["sensitivity"], 50);
    let put = |cookie: &str, value: &Value, tag: &str| {
        server.request(
            &format!("PUT {zones}"),
            cookie,
            Some(value),
            &[("If-Match", tag)],
        )
    };
    put(&guest, &saved, "")?.expect(404);
    put(&guest, &saved, &tag)?.expect(404);
    put(&op, &saved, &tag)?.expect(204);
    let updated = server.get(zones, &op)?;
    let new_tag = updated.headers["etag"].clone();
    assert_ne!(tag, new_tag);
    assert_eq!(updated.json()?, saved);
    put(&op, &json!({"sensitivity":0,"zones":[]}), &new_tag)?.expect(422);
    assert_eq!(zones::load(&f.zone_path("a")?)?.sensitivity, 73);
    assert!(!f.zone_path("b")?.exists());
    server.get("/api/cameras/b/events", &op)?.expect(200);
    let profile = f
        .config
        .with_file_name("test.toml.web-access/operator.toml");
    let mut grant: toml::Value = toml::from_str(&fs::read_to_string(&profile)?)?;
    grant["zones"] = toml::Value::Array(vec![]);
    fs::write(&profile, toml::to_string(&grant)?)?;
    server.get(zones, &op)?.expect(401);
    server.get("/api/cameras", &guest)?.expect(200);
    Ok(())
}

// Only the first positive check waits for the fixture's IPC publisher.
// A failed activity sample can stay cached for one second.
fn first_published(mut read: impl FnMut() -> Result<Response>) -> Result<Response> {
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let response = read()?;
        if response.code != 503 || Instant::now() >= deadline {
            return Ok(response);
        }
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn zone_test_scores_only_an_authorized_draft_and_never_publishes_it() -> Result<()> {
    let f = Fixture::new()?;
    let text = fs::read_to_string(&f.config)?;
    fs::write(&f.config, format!("motion_only=true\n{text}"))?;
    let editor = f.issue("editor", &["--live", "a,b", "--zones", "a"])?;
    let guest = f.issue("guest", &["--live", "a", "--events", "a"])?;
    let server = f.server(false)?;
    let editor = server.login("editor", &editor)?;
    let guest = server.login("guest", &guest)?;
    let route = "POST /api/cameras/a/zone-test";
    let test = |cookie, body: &Value| server.request(route, cookie, Some(body), &[]);
    let full = json!({"sensitivity":50, "zones":[]});
    test("", &full)?.expect(401);
    test(&guest, &full)?.expect(404);
    server
        .request("POST /api/cameras/b/zone-test", &editor, Some(&full), &[])?
        .expect(404);
    server
        .request(route, &editor, Some(&full), &[("Origin", "")])?
        .expect(403);
    test(&editor, &json!({"sensitivity":0, "zones":[]}))?.expect(422);
    test(&editor, &full)?.expect(503);

    let cfg = Config::load(&f.config)?;
    let source = activity::Address::new(&f.config, &cfg)?
        .probe(0)?
        .listen()?;
    let (stop, done) = mpsc::channel::<()>();
    let publisher = thread::spawn(move || -> Result<()> {
        let mut sample = kestrel_wall::changes::Sample::default();
        sample.current[..5].fill(255);
        sample.previous = sample.current;
        while let Err(mpsc::RecvTimeoutError::Timeout) =
            done.recv_timeout(Duration::from_millis(10))
        {
            source.publish(|| Some(sample))?;
        }
        Ok(())
    });
    let zones = "/api/cameras/a/zones";
    let tag = server.get(zones, &editor)?.expect(200).headers["etag"].clone();
    assert_eq!(
        first_published(|| test(&editor, &full))?.json()?,
        json!({"changed":40,"ignored":0,"threshold":35,"triggered":true})
    );
    let ignore_left = json!({"sensitivity":50,"zones":[
        {"x":0,"y":0,"w":0.5,"h":1,"exclude":true}
    ]});
    assert_eq!(
        test(&editor, &ignore_left)?.json()?,
        json!({"changed":0,"ignored":40,"threshold":35,"triggered":false})
    );
    assert_eq!(
        test(&editor, &json!({"sensitivity":1,"zones":[]}))?.json()?,
        json!({"changed":40,"ignored":0,"threshold":68,"triggered":false})
    );
    drop(stop);
    publisher.join().unwrap()?;
    test(&editor, &full)?.expect(503);
    assert_eq!(server.get(zones, &editor)?.expect(200).headers["etag"], tag);
    assert!(!f.zone_path("a")?.exists());
    Ok(())
}

#[test]
fn recorder_retry_reaps_a_frozen_preview_without_stopping_the_companion() -> Result<()> {
    use std::{io::ErrorKind, net::TcpListener};

    let f = Fixture::new()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let profile = format!(
        "store='{}'\n[[camera]]\nid='a'\nname='Test'\ncodec='h264'\nurl='rtsp://{}/test'\n",
        f.store.display(),
        listener.local_addr()?
    );
    fs::write(&f.config, profile)?;
    let source = activity::Address::new(&f.config, &Config::load(&f.config)?)?.listen()?;
    let publish = |state| {
        source.publish(&activity::Snapshot {
            paused: None,
            cameras: vec![activity::CameraStatus {
                state,
                last_motion: None,
                invalid_zones: false,
            }],
            pending: 0,
            storage: None,
        })
    };
    let key = f.issue("preview", &["--live", "a"])?;
    let server = f.server(false)?;
    let session = server.login("preview", &key)?;
    let route = "/api/cameras/a/preview.jpg";
    server.get(route, &session)?.expect(204);
    let until = Instant::now() + TIMEOUT;
    let mut peer = loop {
        publish(activity::State::Watching)?;
        match listener.accept() {
            Ok((peer, _)) => break peer,
            Err(e) if e.kind() == ErrorKind::WouldBlock => (),
            Err(e) => return Err(e.into()),
        }
        ensure!(Instant::now() < until, "Preview did not connect");
        thread::sleep(Duration::from_millis(10));
    };
    peer.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut request = [0; 8];
    peer.read_exact(&mut request)?;
    assert_eq!(&request, b"OPTIONS ");

    // Pin the only child of this disposable server before validating its
    // identity. Both stop and failure cleanup use that same pidfd.
    let freeze = r#"
import os, pathlib, signal, sys, time
parent = pathlib.Path('/proc') / sys.argv[1]
children = set()
for path in (parent / 'task').glob('*/children'):
    try:
        children.update(path.read_text().split())
    except FileNotFoundError:
        pass
pid, = children
fd = os.pidfd_open(int(pid))
child = pathlib.Path('/proc') / pid
status = child / 'status'
if not ((child / 'exe').samefile(parent / 'exe')
        and (child / 'cmdline').read_bytes().split(b'\0')[1:] == [b'--kestrel-live-preview', b'']
        and 'PPid:\t' + parent.name in status.read_text().splitlines()):
    raise RuntimeError('Unexpected preview worker')
deadline = time.monotonic() + 12
def tick():
    if time.monotonic() >= deadline or not parent.exists():
        raise RuntimeError('Preview was not reaped by its supervisor')
    time.sleep(.01)
try:
    signal.pidfd_send_signal(fd, signal.SIGSTOP)
    while 'State:\tT' not in status.read_text():
        tick()
    print('stopped', flush=True)
    while status.exists():
        tick()
finally:
    try:
        signal.pidfd_send_signal(fd, signal.SIGKILL)
    except ProcessLookupError:
        pass
"#;
    let mut watcher = Command::new("/usr/bin/python3")
        .args(["-I", "-c", freeze])
        .arg(server.child.id().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let output = BufReader::new(watcher.stdout.take().unwrap());
    let stopped = output.lines().next().transpose()?;
    assert_eq!(stopped.as_deref(), Some("stopped"));
    let until = Instant::now() + Duration::from_secs(12);
    peer.set_nonblocking(true)?;
    let mut closed = false;
    let mut poll = Instant::now();
    while !closed || watcher.try_wait()?.is_none() {
        ensure!(
            Instant::now() < until,
            "Preview held RTSP or was not reaped"
        );
        publish(activity::State::Retry)?;
        if Instant::now() >= poll {
            server.get(route, &session)?.expect(204);
            poll = Instant::now() + Duration::from_secs(2);
        }
        if !closed {
            match peer.read(&mut [0; 4096]) {
                Ok(n) => closed = n == 0,
                Err(e) if e.kind() == ErrorKind::ConnectionReset => closed = true,
                Err(e) if e.kind() == ErrorKind::WouldBlock => (),
                Err(e) => return Err(e.into()),
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(watcher.wait()?.success());
    server.get(route, &session)?.expect(204);
    server.get("/api/cameras", &session)?.expect(200);
    Ok(())
}

#[test]
fn activity_is_live_only_scoped_per_request_and_expires() -> Result<()> {
    let f = Fixture::new()?;
    let a = f.issue("first", &["--live", "a", "--events", "b"])?;
    let bc = f.issue("second", &["--live", "b,c"])?;
    let history = f.issue("history", &["--events", "*"])?;
    let server = f.server(false)?;
    let route = "/api/activity";
    server.get(route, "")?.expect(401);
    let history = server.login("history", &history)?;
    server.get(route, &history)?.expect(404);
    let a = server.login("first", &a)?;
    let bc = server.login("second", &bc)?;

    // Exercise the one-second failure cache while the publisher starts.
    server.get(route, &a)?.expect(503);
    let address = activity::Address::new(&f.config, &Config::load(&f.config)?)?;
    let source = address.listen()?;
    let (stop, done) = mpsc::channel::<()>();
    let publisher = thread::spawn(move || -> Result<()> {
        while let Err(mpsc::RecvTimeoutError::Timeout) =
            done.recv_timeout(Duration::from_millis(10))
        {
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
            let status = |state, last_motion, invalid_zones| activity::CameraStatus {
                state,
                last_motion: Some(last_motion),
                invalid_zones,
            };
            source.publish(&activity::Snapshot {
                storage: None,
                paused: None,
                cameras: vec![
                    status(activity::State::Watching, now, false),
                    status(activity::State::Denied, now, false),
                    status(activity::State::Recording, now - 60, true),
                ],
                pending: 1234,
            })?;
        }
        Ok(())
    });
    let first = first_published(|| server.get(route, &a))?.json()?;
    let remaining = first["cameras"][0]["motion_ms"]
        .as_u64()
        .context("Missing motion duration")?;
    assert!((1..=8000).contains(&remaining));
    assert_eq!(
        first,
        json!({"cameras":[
            {"id":"a","state":"watching","invalid_zones":false,"motion_ms":remaining}
        ]})
    );
    // Other sessions see only their own live cameras even on a shared cache hit.
    assert_eq!(
        server.get(route, &bc)?.json()?,
        json!({"cameras":[
            {"id":"b","state":"denied","invalid_zones":false,"motion_ms":0},
            {"id":"c","state":"recording","invalid_zones":true,"motion_ms":0}
        ]})
    );
    server.get(route, &history)?.expect(404);
    fs::remove_file(f.config.with_file_name("test.toml.web-access/first.toml"))?;
    server.get(route, &a)?.expect(401);
    drop(stop);
    publisher.join().unwrap()?;
    thread::sleep(Duration::from_millis(1100));
    let unavailable = server.get(route, &bc)?.expect(503);
    assert!(unavailable.body.is_empty());
    Ok(())
}

#[test]
fn revocation_while_sending_a_zone_draft_prevents_publication() -> Result<()> {
    let f = Fixture::new()?;
    let key = f.issue("operator", &["--live", "a", "--zones", "a"])?;
    let server = f.server(false)?;
    let session = server.login("operator", &key)?;
    let path = "/api/cameras/a/zones";
    let tag = server.get(path, &session)?.expect(200).headers["etag"].clone();
    let (cookie, proof) = session.split_once('|').context("Missing session proof")?;
    let body = json!({"sensitivity":73,"zones":[]}).to_string();
    let host = server.addr;
    let mut stream = TcpStream::connect_timeout(&host.into(), TIMEOUT)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    write!(
        stream,
        "PUT {path} HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\n\
         Cookie: {cookie}\r\nX-Kestrel-Session: {proof}\r\nIf-Match: {tag}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\
         Expect: 100-continue\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    // Hyper sends Continue when the server polls the body. No sleeps or
    // guesses about when the request headers reached the middleware.
    let mut ready = [0; 25];
    stream.read_exact(&mut ready)?;
    assert_eq!(&ready, b"HTTP/1.1 100 Continue\r\n\r\n");
    assert!(f
        .cli()
        .args(["--revoke", "operator"])
        .output()?
        .status
        .success());
    server.get(path, &session)?.expect(401);
    stream.write_all(body.as_bytes())?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    assert!(!f.zone_path("a")?.exists());
    assert!(reply.starts_with("HTTP/1.1 401 "));
    Ok(())
}

#[test]
fn zone_writes_require_a_current_camera_specific_version() -> Result<()> {
    let f = Fixture::new()?;
    let key = f.issue("operator", &["--live", "*", "--zones", "*"])?;
    let server = f.server(false)?;
    let cookie = server.login("operator", &key)?;
    let path = "/api/cameras/a/zones";
    let file = f.zone_path("a")?;
    let get_tag = |path| -> Result<String> {
        Ok(server.get(path, &cookie)?.expect(200).headers["etag"].clone())
    };
    let put = |level: u8, tag: &str| {
        server.request(
            &format!("PUT {path}"),
            &cookie,
            Some(&json!({"sensitivity":level,"zones":[]})),
            &[("If-Match", tag)],
        )
    };
    let first = get_tag(path)?;
    assert_eq!(first.len(), 66);
    assert!(first.starts_with('"') && first.ends_with('"'));
    assert!(first[1..65].bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(first, get_tag(path)?);
    let other = get_tag("/api/cameras/b/zones")?;
    assert_ne!(first, other);
    put(10, "")?.expect(428);
    for tag in [
        "*",
        &other,
        &format!("W/{first}"),
        &format!("{first}, {other}"),
    ] {
        put(10, tag)?.expect(412);
    }
    assert!(!file.exists());

    // A valid JSON draft can expand past the profile limit in TOML.
    // Nothing should be written and the editor can retry with the same tag.
    let zone = json!({"x":0.375,"y":0.375,"w":0.25,"h":0.25,"exclude":false});
    let large = json!({"sensitivity":50,"zones":vec![zone; 1000]});
    assert!(large.to_string().len() < 64 * 1024);
    server
        .request(
            &format!("PUT {path}"),
            &cookie,
            Some(&large),
            &[("If-Match", &first)],
        )?
        .expect(413);
    assert!(!file.exists());
    assert_eq!(first, get_tag(path)?);

    // A different tab saves first, then a native editor changes the same file.
    put(60, &first)?.expect(204);
    put(20, &first)?.expect(412);
    let second = get_tag(path)?;
    let original = zones::load(&file)?;
    assert_eq!(original.sensitivity, 60);
    let mut native = original.clone();
    native.sensitivity = 70;
    assert_eq!(
        zones::save_checked(&file, &original, &native)?,
        zones::SaveOutcome::Saved
    );
    put(30, &second)?.expect(412);
    assert_eq!(zones::load(&file)?, native);
    let current = get_tag(path)?;
    let lock = fs::File::open(file.parent().unwrap())?;
    lock.try_lock()?;
    put(40, &current)?.expect(409);
    assert!(zones::load(&file).is_err());
    server.get(path, &cookie)?.expect(409);
    drop(lock);
    assert_eq!(zones::load(&file)?, native);
    put(40, &current)?.expect(204);
    assert_eq!(zones::load(&file)?.sensitivity, 40);

    // Enabling night settings on desktop must lock out a stale browser
    // draft even when the daytime rule still matches its ETag.
    let single = zones::load_profile(&file)?;
    let mut pair = single.clone();
    pair.night = Some(zones::Night {
        start: 1080,
        end: 360,
        settings: original,
    });
    let cached = get_tag(path)?;
    assert_eq!(
        zones::save_profile_checked(&file, &single, &pair)?,
        zones::SaveOutcome::Saved
    );
    server.get(path, &cookie)?.expect(423);
    put(80, &cached)?.expect(423);
    assert_eq!(zones::load_profile(&file)?, pair);
    assert_eq!(
        zones::save_profile_checked(&file, &pair, &single)?,
        zones::SaveOutcome::Saved
    );

    // A browser with an older all-day draft cannot flatten desktop filters
    // or replace an entire weekly profile even if its default rule matches.
    let mut filtered = single.clone();
    filtered.day.filters.minimum_ms = 500;
    let mut weekly = single.clone();
    weekly.windows.push(zones::Window {
        days: 31,
        start: 540,
        end: 1020,
        settings: zones::Settings {
            sensitivity: if single.day.sensitivity == 50 { 51 } else { 50 },
            ..single.day.clone()
        },
    });
    for advanced in [filtered, weekly] {
        assert_eq!(
            zones::save_profile_checked(&file, &single, &advanced)?,
            zones::SaveOutcome::Saved
        );
        server.get(path, &cookie)?.expect(423);
        put(80, &cached)?.expect(423);
        assert_eq!(zones::load_profile(&file)?, advanced);
        assert_eq!(
            zones::save_profile_checked(&file, &advanced, &single)?,
            zones::SaveOutcome::Saved
        );
    }

    // A malformed replacement is never treated as unconfigured.
    let tag = get_tag(path)?;
    fs::write(&file, "private fixture")?;
    server.get(path, &cookie)?.expect(409);
    put(90, &tag)?.expect(409);
    assert_eq!(fs::read(&file)?, b"private fixture");
    Ok(())
}

#[test]
fn opaque_clips_support_ranges_and_reject_replacement() -> Result<()> {
    let f = Fixture::new()?;
    let all = f.issue("all", &["--events", "*"])?;
    let limited = f.issue("limited", &["--events", "b"])?;
    let server = f.server(false)?;
    let all = server.login("all", &all)?;
    let limited = server.login("limited", &limited)?;
    let list = server.get("/api/cameras/a/events", &all)?.json()?;
    assert_eq!(list["events"][0].get("id"), Some(&Value::Null));
    assert_eq!(list["events"][0]["duration"], 10.0);
    let handle = list["events"][0]["clips"][0]["id"]
        .as_str()
        .context("Missing handle")?;
    assert!(!handle.is_empty() && handle.bytes().all(|c| c.is_ascii_hexdigit()));
    let clip = format!("/api/cameras/a/clips/{handle}");
    server.get("/api/cameras/b/events", &all)?.expect(200);
    for suffix in ["", "/compatible"] {
        let requested = format!("{clip}{suffix}");
        server.get(&requested, "")?.expect(401);
        server.get(&requested, &limited)?.expect(404);
        server
            .get(&format!("/api/cameras/b/clips/{handle}{suffix}"), &all)?
            .expect(404);
    }
    let res = server.get(&clip, &all)?.expect(200);
    assert_eq!(res.body, b"0123456789");
    assert_eq!(res.headers["accept-ranges"], "bytes");
    assert_eq!(res.headers["content-type"], "video/mp4");
    assert_eq!(
        res.headers["content-disposition"],
        r#"inline; filename="kestrel-a-19700101T000140.000Z.mp4""#
    );
    let head = server
        .request(&format!("HEAD {clip}"), &all, None, &[])?
        .expect(200);
    assert!(head.body.is_empty());
    assert_eq!(head.headers["content-length"], "10");
    let range = |span: &str| server.request(&format!("GET {clip}"), &all, None, &[("Range", span)]);
    for (span, bounds, expected) in [
        ("bytes=2-4", "2-4", "234"),
        ("bytes=7-", "7-9", "789"),
        ("bytes=-2", "8-9", "89"),
        ("bytes=8-100", "8-9", "89"),
    ] {
        let res = range(span)?.expect(206);
        assert_eq!(res.body, expected.as_bytes());
        assert_eq!(res.headers["content-range"], format!("bytes {bounds}/10"));
        assert_eq!(res.headers["content-length"], expected.len().to_string());
    }
    for span in ["bytes=10-", "bytes=6-3", "bytes=0-1,4-5"] {
        assert_eq!(
            range(span)?.expect(416).headers["content-range"],
            "bytes */10"
        );
    }
    let path = f.store.join("private-a.mp4");
    fs::rename(&path, f.store.join("original.mp4"))?;
    fs::write(&path, "0123456789")?;
    server.get(&clip, &all)?.expect(404);
    server.get(&format!("{clip}/compatible"), &all)?.expect(404);
    Ok(())
}

#[test]
fn another_viewers_refresh_preserves_displaced_handles_but_rejects_replacements() -> Result<()> {
    let f = Fixture::new()?;
    let key = f.issue("reader", &["--events", "a"])?;
    let server = f.server(true)?;
    let first = server.login("reader", &key)?;
    let second = server.login("reader", &key)?;
    let list = server.get("/api/cameras/a/events", &first)?.json()?;
    let id = list["events"][0]["clips"][0]["id"]
        .as_str()
        .context("Missing clip")?;
    let path = format!("/api/cameras/a/clips/{id}");
    // A separate sign-in for the same account has its own lookup history.
    server.get(&path, &second)?.expect(404);
    let db = Connection::open(f.store.join("index.db"))?;
    for n in 0..50 {
        let start = 200 + 20 * n;
        let file = format!("later-{n}.mp4");
        fs::write(f.store.join(&file), b"new")?;
        db.execute(
            "INSERT INTO recordings VALUES('a',?1,?2,?2+10,3)",
            (file, start),
        )?;
    }
    for _ in 0..2 {
        let fresh = server.get("/api/cameras/a/events", &second)?.json()?;
        assert_eq!(fresh["events"].as_array().unwrap().len(), 50);
        assert!(!fresh.to_string().contains(id));
    }
    assert_eq!(server.get(&path, &first)?.expect(200).body, b"0123456789");
    let old = f.store.join("private-a.mp4");
    // Retiring the original row removes access even if the file still
    // exists. Reassigning that same file to another camera cannot restore it.
    let name = old.to_str().unwrap();
    db.execute("DELETE FROM recordings WHERE path=?1", [name])?;
    server.get(&path, &first)?.expect(404);
    db.execute("INSERT INTO recordings VALUES('b',?1,100,110,10)", [name])?;
    server.get(&path, &first)?.expect(404);
    db.execute("UPDATE recordings SET camera='a' WHERE path=?1", [name])?;
    server.get(&path, &first)?.expect(200);

    fs::rename(&old, f.store.join("original.mp4"))?;
    fs::write(&old, "replacement")?;
    server.get(&path, &first)?.expect(404);
    db.execute("DELETE FROM recordings WHERE start_time>100", [])?;
    let fresh = server.get("/api/cameras/a/events", &second)?.json()?;
    let replacement = fresh["events"][0]["clips"][0]["id"]
        .as_str()
        .context("Missing replacement")?;
    assert_ne!(replacement, id);
    assert_eq!(
        server
            .get(&format!("/api/cameras/a/clips/{replacement}"), &second)?
            .expect(200)
            .body,
        b"replacement"
    );
    server.get(&path, &first)?.expect(404);
    Ok(())
}

#[test]
fn a_stream_change_hides_old_clips_even_with_a_cached_handle() -> Result<()> {
    let f = Fixture::new()?;
    let key = f.issue("user", &["--events", "a"])?;
    let server = f.server(false)?;
    let cookie = server.login("user", &key)?;
    let list = server.get("/api/cameras/a/events", &cookie)?.json()?;
    let handle = list["events"][0]["clips"][0]["id"]
        .as_str()
        .context("Missing clip")?;
    let path = format!("/api/cameras/a/clips/{handle}");
    server.get(&path, &cookie)?.expect(200);
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute("UPDATE motion_origins SET source=?1", ["0".repeat(64)])?;
    server.get(&path, &cookie)?.expect(404);
    let list = server.get("/api/cameras/a/events", &cookie)?.json()?;
    assert_eq!(list["events"], json!([]));
    Ok(())
}

#[test]
fn sample_previews_deliver_jpegs_but_never_allow_zone_edits() -> Result<()> {
    let f = Fixture::new()?;
    gst::init()?;
    let encode = |file: &std::path::Path, width: u32| -> Result<()> {
        let pipe = gst::parse::launch(&format!(
            "videotestsrc pattern=black num-buffers=12 ! video/x-raw,format=I420,width={width},height=720,framerate=6/1 ! \
             x264enc tune=zerolatency speed-preset=ultrafast threads=2 ! h264parse ! mp4mux ! filesink name=out",
        ))?.downcast::<gst::Pipeline>().unwrap();
        pipe.by_name("out")
            .unwrap()
            .set_property("location", file.to_str().unwrap());
        pipe.set_state(gst::State::Playing)?;
        let msg = pipe.bus().unwrap().timed_pop_filtered(
            gst::ClockTime::from_seconds(5),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        );
        pipe.set_state(gst::State::Null)?;
        assert_eq!(
            msg.context("Timed out encoding sample")?.type_(),
            gst::MessageType::Eos
        );
        Ok(())
    };
    let sample = f.store.join("private-a.mp4");
    encode(&sample, 1280)?;
    // An archive-validated link can supply camera A. B is absent and C's
    // clip is too short for sample mode. Neither may force a live connection.
    std::os::unix::fs::symlink("private-a.mp4", f.store.join("alias.mp4"))?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch(
        "UPDATE recordings SET path='alias.mp4' WHERE camera='a';
         DELETE FROM recordings WHERE camera='b';
         UPDATE recordings SET end_time=105 WHERE camera='c';",
    )?;
    let missing = f.issue("missing", &["--live", "b,c"])?;
    let key = f.issue(
        "operator",
        &["--live", "a", "--zones", "a", "--events", "b"],
    )?;
    let server = f.server(true)?;
    let session = server.login("operator", &key)?;
    let missing = server.login("missing", &missing)?;
    for id in ["b", "c"] {
        server
            .get(&format!("/api/cameras/{id}/preview.jpg"), &missing)?
            .expect(503);
    }
    let moved = f.store.join("moved.mp4");
    fs::rename(&sample, &moved)?;
    fs::write(&sample, "unrelated replacement")?;
    // An unrelated valid square video written into the originally
    // selected inode must never replace the 16:9 startup preview either.
    let original = moved.metadata()?.ino();
    encode(&moved, 720)?;
    assert_eq!(moved.metadata()?.ino(), original);
    let list = server.get("/api/cameras", &session)?.json()?;
    assert_eq!(list["sample"], true);
    assert_eq!(list["cameras"][0]["zones"], false);
    server.get("/api/activity", &session)?.expect(404);
    let data = json!({"sensitivity":70, "zones":[]});
    server
        .request("POST /api/cameras/a/zone-test", &session, Some(&data), &[])?
        .expect(404);
    server
        .request("PUT /api/cameras/a/zones", &session, Some(&data), &[])?
        .expect(404);
    assert!(!f.zone_path("a")?.exists());
    server
        .get("/api/cameras/b/preview.jpg", &session)?
        .expect(404);
    let route = "GET /api/cameras/a/preview.jpg";
    let preview = |headers: &[(&str, &str)]| -> Result<Response> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let response = server.request(route, &session, None, headers)?;
            if response.code != 204 {
                return Ok(response);
            }
            ensure!(Instant::now() < deadline, "No web preview received");
            thread::sleep(Duration::from_millis(50));
        }
    };
    let full = preview(&[])?.expect(200);
    assert_eq!(full.headers["content-type"], "image/jpeg");
    assert!(full.body.starts_with(&[0xff, 0xd8]) && full.body.ends_with(&[0xff, 0xd9]));
    let dimensions = |image: &Response| -> Result<(u16, u16)> {
        let sof = image
            .body
            .windows(9)
            .find(|w| w.starts_with(&[0xff, 0xc0]))
            .context("Missing SOF0")?;
        Ok((
            u16::from_be_bytes([sof[7], sof[8]]),
            u16::from_be_bytes([sof[5], sof[6]]),
        ))
    };
    assert_eq!(dimensions(&full)?, (960, 540));
    assert_eq!(full.headers["vary"], "X-Kestrel-Preview");
    let small = ("X-Kestrel-Preview", "tile");
    let tile = preview(&[small, ("If-None-Match", &full.headers["etag"])])?.expect(200);
    assert_eq!(dimensions(&tile)?, (512, 288));
    assert_ne!(tile.headers["etag"], full.headers["etag"]);
    let mut tag = tile.headers["etag"].clone();
    let until = Instant::now() + TIMEOUT;
    loop {
        ensure!(Instant::now() < until, "Tile validator never stabilized");
        let response = server.request(route, &session, None, &[small, ("If-None-Match", &tag)])?;
        match response.code {
            204 => thread::sleep(Duration::from_millis(50)),
            200 => {
                // An idle preview worker can restart between requests.
                assert_eq!(response.headers["content-type"], "image/jpeg");
                assert_eq!(dimensions(&response)?, (512, 288));
                assert_ne!(response.headers["etag"], tag);
                tag = response.headers["etag"].clone();
            }
            _ => {
                let unchanged = response.expect(304);
                assert!(unchanged.body.is_empty());
                assert_eq!(unchanged.headers["etag"], tag);
                break;
            }
        }
    }
    let headers = [small, ("If-None-Match", tag.as_str())];
    // A validator is never an authorization token.
    server.request(route, "", None, &headers)?.expect(401);
    server.request(route, &missing, None, &headers)?.expect(404);
    Ok(())
}
#[test]
fn comparison_requires_both_event_grants_and_exact_coverage() -> Result<()> {
    let f = Fixture::new()?;
    let key = f.issue("viewer", &["--events", "a,b", "--live", "c"])?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch(
        "UPDATE recordings SET start_time=100.375,end_time=109.625 WHERE camera='b';
         UPDATE motion_clips SET start_time=100.375,end_time=109.625 WHERE camera='b';",
    )?;
    for sample in [true, false] {
        let server = f.server(sample)?;
        let cookie = server.login("viewer", &key)?;
        let route = "POST /api/cameras/b/compare";
        let query = |body: Value| server.request(route, &cookie, Some(&body), &[]);
        let at = |t| query(json!({"at":t,"from":"a"}))?.json();
        let request = json!({"at":103.75,"from":"a"});
        server.request(route, "", Some(&request), &[])?.expect(401);
        server
            .request(route, &cookie, Some(&request), &[("Origin", "")])?
            .expect(403);
        server
            .request("POST /api/cameras/c/compare", &cookie, Some(&request), &[])?
            .expect(404);
        query(json!({"at":103.75,"from":"c"}))?.expect(404);
        for bad in [
            json!({"at":-8_640_000_000_001_i64,"from":"a"}),
            json!({"at":8_640_000_000_000_i64,"from":"a"}),
            json!({"at":103.75,"from":"a","other":true}),
            json!({"at":103.75}),
        ] {
            query(bad)?.expect(422);
        }
        for when in [-62_135_596_801_i64, 253_402_300_800_i64] {
            query(json!({"at":when,"from":"a"}))?.expect(if sample { 200 } else { 422 });
        }
        assert!(at(100.374)?["clip"].is_null());
        assert!(at(109.625)?["clip"].is_null());
        let found = at(100.375)?;
        let clip = &found["clip"];
        assert_eq!(found["username"], "viewer");
        assert_eq!(clip["start"], 100.375);
        assert_eq!(clip["end"], 109.625);
        assert_eq!(at(109.624)?["clip"], *clip);
        let id = clip["id"].as_str().context("Missing handle")?;
        let follow = |target: &str| {
            server.request(
                "POST /api/cameras/b/events",
                &cookie,
                Some(&json!({"at":103, "target":target})),
                &[],
            )
        };
        follow("invalid")?.expect(422);
        follow(&"0".repeat(64))?.expect(409);
        follow(id)?.expect(200);
        let path = format!("/api/cameras/b/clips/{id}");
        assert_eq!(server.get(&path, &cookie)?.expect(200).body, b"abcdefghij");
        server
            .get(&format!("/api/cameras/a/clips/{id}"), &cookie)?
            .expect(404);
        let second = server.login("viewer", &key)?;
        server.get(&path, &second)?.expect(404);
        if sample {
            // An imported MP4 without a listed event must stay unavailable.
            db.execute_batch(
                "DROP VIEW event;
                 CREATE VIEW event AS SELECT *,camera AS id,'test' AS label
                 FROM motion_events WHERE camera!='b';",
            )?;
            assert!(at(100.375)?["clip"].is_null());
        } else {
            db.execute("UPDATE motion_origins SET source=?1", ["0".repeat(64)])?;
            assert!(at(100.375)?["clip"].is_null());
            server.get(&path, &cookie)?.expect(404);
        }
    }
    Ok(())
}

#[test]
fn imported_comparison_reaches_an_early_clip_and_skips_empty_files() -> Result<()> {
    let f = Fixture::new()?;
    let key = f.issue("reader", &["--events", "a,b"])?;
    fs::write(f.store.join("empty.mp4"), [])?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch(
        "UPDATE recordings SET start_time=-10,end_time=-2 WHERE camera='b';
        INSERT INTO recordings VALUES ('b','empty.mp4',-6,-2,0);
        DROP VIEW event;
        CREATE TABLE event(camera,label,id TEXT,start_time REAL,end_time REAL);
        INSERT INTO event VALUES('b','early','early',-11,-2);",
    )?;
    let server = f.server(true)?;
    let cookie = server.login("reader", &key)?;
    let query = |at| {
        server.request(
            "POST /api/cameras/b/compare",
            &cookie,
            Some(&json!({"from":"a","at":at})),
            &[],
        )
    };
    let comparison = query(-5.)?.json()?;
    assert_eq!(comparison["clip"]["start"], -10.);
    let id = &comparison["clip"]["id"];
    let follow = |at| {
        server.request(
            "POST /api/cameras/b/events",
            &cookie,
            Some(&json!({"at":at,"target":id})),
            &[],
        )
    };
    follow(-5.)?.expect(200);
    // At the exact cut newer, zero-duration detections ending just
    // before the selected recording must not hide its original event.
    db.execute_batch(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1100)
        INSERT INTO event SELECT 'b','earlier',printf('%05d',i),-10.5,-10 FROM n;",
    )?;
    let list = follow(-10.)?.json()?;
    assert_eq!(list["events"][0]["clips"][0]["id"], *id);
    // A playhead can be outside the calendar picker. It must remain
    // usable for both comparison and opening the chosen recording.
    db.execute_batch(
        "UPDATE recordings SET start_time=253402300800,end_time=253402300802 WHERE camera='b';
         UPDATE event SET start_time=253402300800,end_time=253402300802 WHERE id='early';",
    )?;
    let at = 253_402_300_800.25;
    let comparison = query(at)?.json()?;
    let target = &comparison["clip"]["id"];
    assert!(target.is_string());
    let opened = server
        .request(
            "POST /api/cameras/b/events",
            &cookie,
            Some(&json!({"at":at,"target":target})),
            &[],
        )?
        .json()?;
    assert_eq!(opened["events"][0]["clips"][0]["id"], *target);
    server
        .request(
            "POST /api/cameras/b/events",
            &cookie,
            Some(&json!({"at":at})),
            &[],
        )?
        .expect(422);
    let carried = server
        .request(
            "POST /api/cameras/b/events",
            &cookie,
            Some(&json!({"playhead":at})),
            &[],
        )?
        .expect(200)
        .json()?;
    assert_eq!(carried["events"][0]["clips"][0]["id"], *target);
    server
        .request(
            "POST /api/cameras/b/events",
            &cookie,
            Some(&json!({"playhead":8_640_000_000_000_i64})),
            &[],
        )?
        .expect(422);
    query(8_640_000_000_001.)?.expect(422);
    Ok(())
}

#[test]
fn following_a_comparison_keeps_the_fractional_playhead_on_a_crowded_page() -> Result<()> {
    let f = Fixture::new()?;
    let key = f.issue("reader", &["--events", "a,b"])?;
    let db = Connection::open(f.store.join("index.db"))?;
    // Fifty separate early triggers crowd the desired late clip off a
    // page ranked at 110.0. Both clips start in the same displayed second.
    fs::write(f.store.join("late.mp4"), b"later")?;
    db.execute_batch(
        "UPDATE recordings SET start_time=110.0,end_time=110.1 WHERE camera='b';
         INSERT INTO recordings VALUES ('b','late.mp4',110.4,110.6,5);
         DROP VIEW event;
         CREATE TABLE event(camera, label, id TEXT, start_time REAL, end_time REAL);
         WITH RECURSIVE n(i) AS (VALUES (1) UNION ALL SELECT i+1 FROM n WHERE i<50)
         INSERT INTO event SELECT 'b','motion',printf('%03d',i),110.0,110.1 FROM n;
         INSERT INTO event VALUES ('b','motion','late',110.4,110.6);",
    )?;
    let server = f.server(true)?;
    let cookie = server.login("reader", &key)?;
    let comparison = server
        .request(
            "POST /api/cameras/b/compare",
            &cookie,
            Some(&json!({"from":"a","at":110.5})),
            &[],
        )?
        .json()?;
    let id = comparison["clip"]["id"]
        .as_str()
        .context("Missing comparison clip")?;
    let query = |session: &str, data: Value| {
        server.request("POST /api/cameras/b/events", session, Some(&data), &[])
    };
    for bad in [
        json!({"at":-62_135_596_801_i64}),
        json!({"at":110.5,"target":null}),
        json!({"at":110.5,"target":"malformed"}),
        json!({"at":110.5,"target":id,"keep":"malformed"}),
        json!({"at":-8_640_000_000_001_i64,"target":id}),
        json!({"at":8_640_000_000_000_i64,"target":id}),
    ] {
        query(&cookie, bad)?.expect(422);
    }
    let precise = query(&cookie, json!({"at":110.5}))?.json()?;
    assert_eq!(precise["events"][0]["clips"][0]["start"], 110.4);
    let follow = |at: f64| query(&cookie, json!({"at":at,"target":id}));
    follow(110.)?.expect(409);
    follow(110.6)?.expect(409);
    query(
        &server.login("reader", &key)?,
        json!({"at":110.5,"target":id}),
    )?
    .expect(409);
    for at in [110.4, 110.5] {
        let page = follow(at)?.json()?;
        assert_eq!(page["events"][0]["id"].as_str().unwrap().len(), 64);
        assert_eq!(page["events"][0]["clips"][0]["start"], 110.4);
        assert_eq!(page["events"][0]["clips"][0]["id"], id);
    }
    Ok(())
}

#[test]
fn follow_keeps_the_verified_clip_when_new_overlaps_fill_a_page() -> Result<()> {
    let f = Fixture::new()?;
    let key = f.issue("reader", &["--events", "a,b"])?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch(
        "DROP VIEW event;
         CREATE TABLE event AS SELECT *,camera AS id,'test' AS label FROM motion_events;",
    )?;
    let server = f.server(true)?;
    let cookie = server.login("reader", &key)?;
    let compare = server
        .request(
            "POST /api/cameras/b/compare",
            &cookie,
            Some(&json!({"from":"a","at":105.5})),
            &[],
        )?
        .json()?;
    let id = compare["clip"]["id"]
        .as_str()
        .context("Missing comparison")?;
    let follow = || {
        server.request(
            "POST /api/cameras/b/events",
            &cookie,
            Some(&json!({"target":id,"at":105.5})),
            &[],
        )
    };
    // Another import adds enough higher-ranked overlaps to displace the
    // original recording without withdrawing it or changing its timestamps.
    db.execute_batch("BEGIN")?;
    for i in 0..512 {
        let name = format!("new-{i}.mp4");
        fs::write(f.store.join(&name), b"more")?;
        db.execute("INSERT INTO recordings VALUES ('b',?1,105,108,4)", [name])?;
    }
    db.execute_batch("COMMIT")?;
    let page = follow()?.json()?;
    let clips = page["events"][0]["clips"].as_array().unwrap();
    assert_eq!(clips.len(), 512);
    assert_eq!(clips[0]["id"], id);
    // Reaching the work budget while filling the rest of the page cannot
    // make the verified target disappear or introduce a false gap.
    db.execute_batch(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1024)
         INSERT INTO recordings SELECT 'b',printf('none%d.mp4',i),105.25,106,4 FROM n;",
    )?;
    assert_eq!(follow()?.json()?["events"][0]["clips"][0]["id"], id);
    db.execute("DELETE FROM event WHERE camera='b'", [])?;
    follow()?.expect(409);
    Ok(())
}

#[test]
fn native_comparison_skips_bad_seals_without_widening_the_grant() -> Result<()> {
    let f = Fixture::new()?;
    let key = f.issue("reader", &["--events", "a,b"])?;
    let db = Connection::open(f.store.join("index.db"))?;
    let path = f.store.join("new.mp4");
    fs::write(&path, b"good")?;
    let info = path.metadata()?;
    let file = fs::File::open(&path)?;
    let stamp = kestrel_wall::seal::create(&file, &info)?;
    db.execute_batch(
        "INSERT INTO recordings VALUES ('b','new.mp4',101,109,4);
         INSERT INTO motion_origins SELECT 'new.mp4',source FROM motion_origins
           JOIN motion_clips USING (path) WHERE camera='b';",
    )?;
    db.execute(
        "INSERT INTO motion_clips VALUES ('new.mp4','b',101,109,4,?1,?2,1)",
        (info.ino(), stamp),
    )?;
    let server = f.server(false)?;
    let cookie = server.login("reader", &key)?;
    let compare = || {
        server
            .request(
                "POST /api/cameras/b/compare",
                &cookie,
                Some(&json!({"from":"a","at":105.5})),
                &[],
            )?
            .json()
    };
    let good = compare()?;
    assert_eq!(good["clip"]["start"], 101.);
    let id = good["clip"]["id"].as_str().context("Missing comparison")?;
    fs::write(&path, b"evil")?;
    file.set_modified(info.modified()?)?;
    assert_eq!(compare()?["clip"]["start"], 100.);
    server
        .request(
            "POST /api/cameras/b/events",
            &cookie,
            Some(&json!({"target":id,"at":105.5})),
            &[],
        )?
        .expect(409);
    db.execute(
        "UPDATE motion_origins SET source='other' WHERE path!='new.mp4'",
        [],
    )?;
    assert!(compare()?["clip"].is_null());
    Ok(())
}

#[test]
fn comparison_handles_are_bounded_without_evicting_primary_playback() -> Result<()> {
    let f = Fixture::new()?;
    let key = f.issue("reader", &["--events", "a,b"])?;
    let server = f.server(true)?;
    let cookie = server.login("reader", &key)?;
    let main = server.get("/api/cameras/a/events", &cookie)?.json()?;
    let id = main["events"][0]["clips"][0]["id"]
        .as_str()
        .context("Missing handle")?;
    let db = Connection::open(f.store.join("index.db"))?;
    let mut paths = vec![];
    for n in 0..6 {
        let file = format!("more-{n}.mp4");
        // At a cut, rounding this epoch time down by even one representable
        // value during JSON parsing would exclude the requested clip.
        let at = 1_765_000_000.000_002_1 + f64::from(n) * 20.;
        fs::write(f.store.join(&file), b"sample")?;
        db.execute(
            "INSERT INTO recordings VALUES('b',?1,?2,?2+10,6)",
            (file, at),
        )?;
        let data = json!({"from":"a","at":at});
        let found = server
            .request("POST /api/cameras/b/compare", &cookie, Some(&data), &[])?
            .json()?;
        let token = found["clip"]["id"].as_str().context("Missing comparison")?;
        paths.push(format!("/api/cameras/b/clips/{token}"));
    }
    server.get(&paths[0], &cookie)?.expect(404);
    server.get(&paths[5], &cookie)?.expect(200);
    server
        .get(&format!("/api/cameras/a/clips/{id}"), &cookie)?
        .expect(200);
    Ok(())
}

#[test]
fn consecutive_empty_turns_keep_the_playing_pages_refresh_and_reverse_keys() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch(
        "DROP VIEW event;
         CREATE TABLE event(camera, label, id TEXT, start_time REAL, end_time REAL);
         WITH RECURSIVE n(i) AS (VALUES (1) UNION ALL SELECT i+1 FROM n WHERE i<251)
         INSERT INTO event SELECT 'a','motion',printf('%03d',i),
           CASE WHEN i <= 100 THEN 101 ELSE 10 END,
           CASE WHEN i <= 100 THEN 106 ELSE 20 END FROM n;",
    )?;
    let key = f.issue("reader", &["--events", "a,b"])?;
    let server = f.server(true)?;
    let session = server.login("reader", &key)?;
    let path = "/api/cameras/a/events";
    let turn = |query: &Value| {
        server
            .request("POST /api/cameras/a/events", &session, Some(query), &[])?
            .json()
    };
    let first = server.get(path, &session)?.json()?;
    let refresh = json!({"older":first["older"]});
    let second = turn(&refresh)?;
    assert_eq!(second["events"].as_array().unwrap().len(), 50);
    let reverse = json!({"newer":second["newer"]});
    let mut older = second["older"].clone();
    let mut advances = Vec::new();
    for _ in 0..3 {
        assert!(older["cursor"].is_string());
        let empty = turn(&json!({"older":older}))?;
        assert_eq!(empty["events"], json!([]));
        older = empty["older"].clone();
        advances.push(json!({"older":older}));
    }
    // Discard superseded advances, and reject even the current edge in
    // another session or camera without displacing the playing page.
    server
        .request(
            "POST /api/cameras/a/events",
            &session,
            Some(&advances[0]),
            &[],
        )?
        .expect(410);
    server
        .request(
            "POST /api/cameras/b/events",
            &session,
            Some(&advances[2]),
            &[],
        )?
        .expect(410);
    let other = server.login("reader", &key)?;
    server
        .request(
            "POST /api/cameras/a/events",
            &other,
            Some(&advances[2]),
            &[],
        )?
        .expect(410);
    assert_eq!(turn(&advances[2])?["events"], json!([]));
    let id = second["events"][0]["clips"][0]["id"].as_str().unwrap();
    server
        .get(&format!("/api/cameras/a/clips/{id}"), &session)?
        .expect(200);
    assert_eq!(turn(&refresh)?["events"], second["events"]);
    assert_eq!(turn(&reverse)?["events"], first["events"]);
    Ok(())
}

#[test]
fn imported_timeline_continues_inside_a_crowded_event_in_both_directions() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch(
        "DROP VIEW event;
         CREATE TABLE event(camera, label, id TEXT, start_time REAL, end_time REAL);
         INSERT INTO event VALUES('a','motion','dense',1,1026);
         ALTER TABLE recordings RENAME TO old;
         CREATE TABLE recordings AS SELECT * FROM old WHERE 0;
         WITH RECURSIVE n(i) AS (VALUES (1) UNION ALL SELECT i+1 FROM n WHERE i<1025)
         INSERT INTO recordings SELECT camera,path,i,i+1,bytes FROM old,n WHERE camera='a';",
    )?;
    let key = f.issue("reader", &["--events", "a"])?;
    let server = f.server(true)?;
    let session = server.login("reader", &key)?;
    let turn = |query: Value| {
        server
            .request("POST /api/cameras/a/events", &session, Some(&query), &[])?
            .json()
    };
    let first = server.get("/api/cameras/a/events", &session)?.json()?;
    let check = |page: &Value, start: f64, count: usize| {
        let clips = page["events"][0]["clips"].as_array().unwrap();
        assert_eq!(clips.len(), count);
        assert_eq!(clips[0]["start"], start);
        assert_eq!(page["events"][0]["id"], first["events"][0]["id"]);
    };
    check(&first, 514., 512);
    assert!(first["older"]["cursor"].is_string());
    // New arrivals above the boundary cannot shift the next page by one.
    db.execute_batch(
        "INSERT INTO recordings SELECT camera,path,1025.5,1026,bytes FROM old WHERE camera='a';",
    )?;
    let second = turn(json!({"older": first["older"]}))?;
    check(&second, 2., 512);
    let third = turn(json!({"older": second["older"]}))?;
    check(&third, 1., 1);
    assert!(third["older"].is_null());
    let back = turn(json!({"newer": third["newer"]}))?;
    assert_eq!(back["events"], second["events"]);
    let back = turn(json!({"newer": back["newer"]}))?;
    assert_eq!(back["events"], first["events"]);
    let newest = turn(json!({"newer": back["newer"]}))?;
    check(&newest, 1025.5, 1);
    assert!(newest["newer"].is_null());
    // Leaving the boundary event must resume ordinary event navigation.
    db.execute_batch(
        "INSERT INTO event VALUES('a','motion','earlier',-3,0);
         INSERT INTO recordings SELECT camera,path,-3,-1,bytes FROM old WHERE camera='a';",
    )?;
    let first = server.get("/api/cameras/a/events", &session)?.json()?;
    let next = turn(json!({"older": first["older"]}))?;
    let last = turn(json!({"older": next["older"]}))?;
    check(&last, 1., 2);
    assert_eq!(last["events"][1]["start"], -3);
    assert!(last["older"].is_null());
    Ok(())
}

#[test]
fn duplicated_tabs_keep_independent_bounded_paging_history() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch(
        "DROP VIEW event;
         CREATE TABLE event(camera, label, id TEXT, start_time REAL, end_time REAL);
         WITH RECURSIVE n(i) AS (VALUES (1) UNION ALL SELECT i+1 FROM n WHERE i<101)
         INSERT INTO event SELECT 'a','motion',printf('%03d',i),101,106 FROM n;",
    )?;
    let key = f.issue("reader", &["--events", "a,b"])?;
    let server = f.server(true)?;
    let session = server.login("reader", &key)?;
    let request = |tab: &str, data: Option<&Value>| {
        let method = if data.is_some() { "POST" } else { "GET" };
        server.request(
            &format!("{method} /api/cameras/a/events"),
            &session,
            data,
            &[("X-Kestrel-Tab", tab)],
        )
    };
    let tab = &"a".repeat(32);
    let other = &"b".repeat(32);
    let first = request(tab, None)?.json()?;
    let turn = json!({"older":first["older"]});
    for _ in 0..3 {
        assert_eq!(request(other, None)?.json()?["events"], first["events"]);
    }
    let second = request(tab, Some(&turn))?.json()?;
    assert_eq!(second["events"].as_array().unwrap().len(), 50);
    request(other, Some(&turn))?.expect(410);
    request("malformed", None)?.expect(422);
    for n in 0..8 {
        request(&format!("{n:032x}"), None)?.expect(200);
    }
    request(tab, Some(&turn))?.expect(410);
    Ok(())
}

#[test]
fn oversized_imported_boundaries_round_trip_only_on_their_own_camera_and_session() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch(
        "DROP VIEW event;
         CREATE TABLE event(camera, label, id TEXT, start_time REAL, end_time REAL);
         WITH RECURSIVE n(i) AS (VALUES (1) UNION ALL SELECT i+1 FROM n WHERE i<100)
         INSERT INTO event SELECT 'a','motion',printf('%03d',i),101.125,106 FROM n;",
    )?;
    // The same prefix crosses the page boundary. Even a 64 KiB request
    // cannot carry the larger ID and shortening either would skip rows.
    let prefix = "050".to_owned() + &"x".repeat(4093);
    let older = format!("{prefix}a");
    let newer = format!("{prefix}b{}", "z".repeat(70_000));
    db.execute("UPDATE event SET id=?1 WHERE id='051'", [&newer])?;
    db.execute("UPDATE event SET id=?1 WHERE id='050'", [&older])?;
    let key = f.issue("reader", &["--events", "a,b"])?;
    let server = f.server(true)?;
    let session = server.login("reader", &key)?;
    let path = "/api/cameras/a/events";
    let request = |session: &str, camera: &str, data: &Value| {
        server.request(
            &format!("POST /api/cameras/{camera}/events"),
            session,
            Some(data),
            &[],
        )
    };
    let first = server.get(path, &session)?.json()?;
    assert!(!first.to_string().contains(&prefix));
    assert_eq!(first["events"][49]["id"].as_str().unwrap().len(), 64);
    let page = json!({"older":first["older"]});
    assert!(page.to_string().len() < 120);
    request(&server.login("reader", &key)?, "a", &page)?.expect(410);
    request(&session, "b", &page)?.expect(410);
    request(
        &session,
        "a",
        &json!({"older":{"start":101.125, "id":older}}),
    )?
    .expect(422);
    let second = request(&session, "a", &page)?.json()?;
    assert!(!second.to_string().contains(&prefix));
    assert_eq!(second["events"][0]["id"].as_str().unwrap().len(), 64);
    assert_ne!(first["events"][49]["id"], second["events"][0]["id"]);
    let previous = json!({"newer":second["newer"]});
    assert!(previous.to_string().len() < 120);
    let back = request(&session, "a", &previous)?.json()?;
    assert_eq!(back["events"], first["events"]);
    let refresh = json!({"older":back["older"]});
    db.execute("DELETE FROM event WHERE id=?1", [&newer])?;
    for _ in 0..3 {
        assert_eq!(
            request(&session, "a", &refresh)?.json()?["events"],
            second["events"]
        );
    }
    request(&session, "a", &page)?.expect(410);
    Ok(())
}

#[test]
fn empty_native_row_at_calendar_limit_cannot_escape_as_a_cursor() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    let updated = db.execute(
        "UPDATE motion_clips SET start_time=253402300800,end_time=253402300800 WHERE camera='a'",
        [],
    )?;
    assert!(updated > 0);
    db.execute(
        "UPDATE recordings SET start_time=253402300800,end_time=253402300800 WHERE camera='a'",
        [],
    )?;
    let key = f.issue("reader", &["--events", "a"])?;
    let server = f.server(false)?;
    let cookie = server.login("reader", &key)?;
    let page = server
        .request(
            "POST /api/cameras/a/events",
            &cookie,
            Some(&json!({"newer":{"start":253402300799_i64}})),
            &[],
        )?
        .json()?;
    assert_eq!(page["events"], json!([]));
    assert!(page["older"].is_null());
    Ok(())
}

#[test]
fn timed_lookup_filters_authorized_streams_before_the_event_limit() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    // The nearest event falls off the latest page, despite being in the
    // same half-hour as all sixty newer entries.
    db.execute_batch("BEGIN")?;
    for i in 0..60 {
        let path = f.store.join(format!("later-{i}.mp4"));
        fs::write(&path, b"more")?;
        let info = path.metadata()?;
        let stamp = format!("{}-{}", info.mtime(), info.mtime_nsec());
        let file = path.to_str().unwrap();
        let start = 200 + i * 20;
        db.execute(
            "INSERT INTO recordings VALUES('a',?1,?2,?2+10,4)",
            (file, start),
        )?;
        db.execute(
            "INSERT INTO motion_clips VALUES(?1,'a',?2,?2+10,4,?3,?4,1)",
            (file, start, info.ino(), stamp),
        )?;
        db.execute(
            "INSERT INTO motion_origins SELECT ?1,source FROM motion_origins WHERE path=?2",
            (file, f.store.join("private-a.mp4").to_str().unwrap()),
        )?;
    }
    db.execute_batch("COMMIT")?;
    let key = f.issue("reader", &["--events", "a", "--live", "b"])?;
    for sample in [true, false] {
        let server = f.server(sample)?;
        let cookie = server.login("reader", &key)?;
        let path = "/api/cameras/a/events";
        let latest = server.get(path, &cookie)?.json()?;
        assert_eq!(latest["events"][0]["start"], 1380);
        assert_eq!(latest["events"][49]["start"], 400);
        let route = "POST /api/cameras/a/events";
        let query = |data: Value| server.request(route, &cookie, Some(&data), &[]);
        let at = json!({"at":105});
        server.request(route, "", Some(&at), &[])?.expect(401);
        server
            .request("POST /api/cameras/b/events", &cookie, Some(&at), &[])?
            .expect(404);
        server
            .request(route, &cookie, Some(&at), &[("Origin", "")])?
            .expect(403);
        for data in [
            json!({"at":-62_135_596_801_i64}),
            json!({"at":253402300800_i64}),
            json!({"at":"1.2"}),
            json!({"at":5, "camera":"b"}),
        ] {
            query(data)?.expect(422);
        }
        let around = query(at.clone())?.json()?;
        let rows = around["events"].as_array().unwrap();
        assert_eq!(rows.len(), 50);
        assert_eq!(rows[0]["start"], 1160);
        assert_eq!(rows[49]["start"], 100);
        let clip = rows[49]["clips"][0]["id"]
            .as_str()
            .context("Missing clip")?;
        let media = format!("/api/cameras/a/clips/{clip}");
        assert_eq!(server.get(&media, &cookie)?.expect(200).body, b"0123456789");
        // A clip ending precisely at the left edge has no coverage inside it.
        assert_eq!(query(json!({"at":3190}))?.json()?["events"], json!([]));
        assert_eq!(
            query(json!({"at":3189}))?.json()?["events"][0]["start"],
            1380
        );
        if !sample {
            db.execute(
                "DELETE FROM motion_origins WHERE path=?1",
                [f.store.join("private-a.mp4").to_str().unwrap()],
            )?;
            server.get(&media, &cookie)?.expect(404);
            assert_eq!(query(at)?.json()?["events"][49]["start"], 200);
        }
    }
    Ok(())
}

#[test]
fn timed_lookup_reaches_the_interior_of_a_long_motion_event() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    // Six hundred short segments and two long overlapping fragments beyond
    // either edge of the search window. Force both the tail and count limits.
    db.execute_batch("BEGIN")?;
    let original = f.store.join("private-a.mp4");
    for i in -1..=600 {
        let path = f.store.join(format!("slice-{i}.mp4"));
        fs::write(&path, b"clip")?;
        let info = path.metadata()?;
        let stamp = format!("{}-{}", info.mtime(), info.mtime_nsec());
        let file = path.to_str().unwrap();
        let start = if i == -1 { 2800 } else { 6000 + i * 5 };
        let end = match i {
            -1 => 6000,
            600 => 12400,
            _ => start + 5,
        };
        db.execute(
            "INSERT INTO recordings VALUES('a',?1,?2,?3,4)",
            (file, start, end),
        )?;
        db.execute(
            "INSERT INTO motion_clips VALUES(?1,'a',?2,?3,4,?4,?5,1)",
            (file, start, end, info.ino(), stamp),
        )?;
        db.execute(
            "INSERT INTO motion_origins SELECT ?1,source FROM motion_origins WHERE path=?2",
            (file, original.to_str().unwrap()),
        )?;
    }
    db.execute_batch("COMMIT")?;
    let key = f.issue("reader", &["--events", "a"])?;
    let server = f.server(false)?;
    let cookie = server.login("reader", &key)?;
    let latest = server.get("/api/cameras/a/events", &cookie)?.json()?;
    assert_eq!(latest["events"][0]["clips"][0]["start"], 8800.);
    // Moving between disjoint pages must not evict a different browser's
    // playing clip even when this account fills two complete pages.
    let observer = server.login("reader", &key)?;
    let initial = server.get("/api/cameras/a/events", &observer)?.json()?;
    let initial_id = initial["events"][1]["clips"][0]["id"].as_str().unwrap();
    let path = format!("/api/cameras/a/clips/{initial_id}");
    let result = server
        .request(
            "POST /api/cameras/a/events",
            &cookie,
            Some(&json!({"at":7501})),
            &[],
        )?
        .json()?;
    let rows = result["events"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["start"], 2800);
    assert_eq!(rows[0]["end"], 12400);
    let clips = rows[0]["clips"].as_array().unwrap();
    assert_eq!(clips.len(), 512);
    assert!(clips.iter().any(|c| c["start"] == 7500.));
    // A split native Jump can re-enter its own event from the newest
    // end, even when the ranked window is far from its browsable tail.
    let browse = server
        .request(
            "POST /api/cameras/a/events",
            &cookie,
            Some(&json!({"older":result["older"]})),
            &[],
        )?
        .json()?;
    assert_eq!(browse["events"][0], latest["events"][0]);
    server
        .request(
            "POST /api/cameras/a/events",
            &cookie,
            Some(&json!({"at":20000})),
            &[],
        )?
        .expect(200);
    server.get(&path, &observer)?.expect(200);
    assert!(clips
        .windows(2)
        .all(|pair| pair[0]["end"] == pair[1]["start"]));
    Ok(())
}
