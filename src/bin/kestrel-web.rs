//! Optional loopback web companion. No remote bind, implicit users or control
//! of the recorder. All camera resources go through the same permission check.
#[path = "kestrel-web/access.rs"]
mod access;
#[path = "kestrel-web/compat.rs"]
mod compat;
#[path = "kestrel-web/media.rs"]
mod media;
#[path = "kestrel-web/origin.rs"]
mod origin;
#[path = "kestrel-web/preview.rs"]
mod preview;

use anyhow::{bail, ensure, Context, Result};
use axum::{
    extract::{DefaultBodyLimit, MatchedPath, Path, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Extension, Json, Router,
};
use kestrel_wall::{
    accounts, activity,
    model::{Archive, Config, EventKey, EventPage, Moment},
    zones,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    io::{self, IsTerminal, Read},
    net::Ipv4Addr,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex, Semaphore};

const HELP: &str = "Usage: kestrel-web [CONFIG] [--port 8976] [--sample]
       kestrel-web [CONFIG] --away [--live IDS] [--events IDS] [--port 8976]
       kestrel-web [CONFIG] --issue NAME --key-out NEW_FILE [--live IDS] [--events IDS] [--zones IDS]
       kestrel-web [CONFIG] --revoke NAME

--away opens a temporary viewer in an interactive terminal. One key, one browser.
By default it grants all cameras live only. Supplying either permission replaces that default.
Forward the same loopback port over SSH. Press Enter to stop. See docs/away.md.

Use comma-separated camera IDs or '*' for all currently configured cameras.
Use --live=-entry or --events=-entry for camera IDs beginning with a hyphen.
Grant --live to an account before granting --zones on the same camera.
For --revoke, specify the original configuration file without symlinks or '..'.
New keys load automatically. Restart after camera changes. Revocation stops new requests.
--viewer-session is reserved for the desktop. It requires a profile stamp and exits on stdin EOF.
The server listens on 127.0.0.1 only. Sample mode reads the imported archive and never writes zones.";

#[derive(Default)]
struct Args {
    path: Option<PathBuf>,
    sample: bool,
    viewer: bool,
    away: bool,
    port: Option<u16>,
    issue: Option<String>,
    revoke: Option<String>,
    output: Option<PathBuf>,
    rights: [String; 3],
}

impl Args {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Option<Self>> {
        let mut opts = Args::default();
        while let Some(arg) = args.next() {
            let mut value = || {
                args.next()
                    .filter(|s| !s.is_empty() && !s.starts_with('-'))
                    .context("Missing option value")
            };
            let (option, inline) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
            if let Some(index) = ["--live", "--events", "--zones"]
                .iter()
                .position(|&name| name == option)
            {
                ensure!(opts.rights[index].is_empty(), "Duplicate permission option");
                opts.rights[index] = match inline {
                    Some("") => bail!("Missing option value"),
                    Some(ids) => ids.to_owned(),
                    None => value()?,
                };
                continue;
            }
            match arg.as_str() {
                "-h" | "--help" => return Ok(None),
                "--port" if opts.port.is_none() => opts.port = Some(value()?.parse()?),
                "--sample" if !opts.sample => opts.sample = true,
                "--away" if !opts.away => opts.away = true,
                "--viewer-session" if !opts.viewer => opts.viewer = true,
                "--issue" if opts.issue.is_none() => opts.issue = Some(value()?),
                "--revoke" if opts.revoke.is_none() => opts.revoke = Some(value()?),
                "--key-out" if opts.output.is_none() => opts.output = Some(value()?.into()),
                s if !s.starts_with('-') && opts.path.is_none() => opts.path = Some(s.into()),
                _ => bail!("Unknown or duplicate option. See --help"),
            }
        }
        ensure!(
            opts.issue.is_none() || opts.revoke.is_none(),
            "Choose one account action"
        );
        ensure!(
            opts.issue.is_some() == opts.output.is_some(),
            "Use --issue together with --key-out"
        );
        ensure!(
            opts.issue.is_some() || opts.away || opts.rights.iter().all(String::is_empty),
            "Use permission options with --issue or --away"
        );
        ensure!(
            (!opts.sample && !opts.viewer && opts.port.is_none())
                || (opts.issue.is_none() && opts.revoke.is_none()),
            "Account changes and serving are separate operations"
        );
        ensure!(
            !opts.viewer || (opts.path.is_some() && !opts.sample),
            "Desktop sessions require a live configuration"
        );
        if opts.away {
            ensure!(
                !opts.viewer
                    && opts.issue.is_none()
                    && opts.revoke.is_none()
                    && opts.rights[2].is_empty(),
                "Temporary viewing cannot edit zones, manage accounts or run as a desktop session"
            );
            if opts.rights.iter().all(String::is_empty) {
                opts.rights[0] = "*".into();
            }
        }
        Ok(Some(opts))
    }
}

/// A launcher may point at a different configuration after startup. Never
/// serve the old grants under the new name. Once detected, require a restart
/// even if the operator switches the link back.
struct Location {
    launch: PathBuf,
    resolved: PathBuf,
    terminal_file: Option<std::fs::Metadata>,
    changed: AtomicBool,
}

impl Location {
    fn check(&self, access: &access::Access) -> WebResult<()> {
        if !self.changed.load(Ordering::Acquire)
            && (!self
                .launch
                .canonicalize()
                .is_ok_and(|path| path == self.resolved)
                || self.terminal_file.as_ref().is_some_and(|stamp| {
                    !self.resolved.symlink_metadata().is_ok_and(|current| {
                        current.is_file() && kestrel_wall::seal::unchanged(stamp, &current)
                    })
                }))
        {
            // Retire pending frames and in-progress reads before publishing
            // the failure. The shutdown loop may still be a second away.
            access.stop_terminal();
            if !self.changed.swap(true, Ordering::AcqRel) {
                eprintln!("Camera configuration moved or unavailable. Restart the web companion.");
            }
        }
        if self.changed.load(Ordering::Acquire) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        Ok(())
    }
}

struct App {
    location: Location,
    config: Arc<Config>,
    zone_files: Vec<ZoneFile>,
    sample: bool,
    port: u16,
    access: access::Access,
    origin: origin::Binding,
    activity: Option<activity::Address>,
    status_cache: Arc<Mutex<Option<CachedStatus>>>,
    probe_slots: Arc<Semaphore>,
    camera_probes: Vec<Arc<Semaphore>>,
    previews: preview::Previews,
    conversions: media::Conversions,
}
type Shared = Arc<App>;
type WebResult<T> = Result<T, StatusCode>;

struct CachedStatus {
    started: Instant,
    read_at: Instant,
    snapshot: Option<activity::Snapshot>,
}

impl CachedStatus {
    fn read(address: Option<&activity::Address>) -> Self {
        let started = Instant::now();
        let snapshot = address.and_then(|a| a.snapshot().ok());
        Self {
            started,
            read_at: Instant::now(),
            snapshot,
        }
    }
}

#[derive(Clone, Copy)]
enum Permission {
    Live,
    Events,
    Zones,
}

impl App {
    // Cache both success and failure, never a previous good sample on failure.
    // An owned lock keeps even abandoned requests to one recorder read at a time.
    async fn snapshot(&self) -> WebResult<activity::Snapshot> {
        let address = self.activity.clone().ok_or(StatusCode::NOT_FOUND)?;
        let mut cache = self
            .status_cache
            .clone()
            .try_lock_owned()
            .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
        if let Some(entry) = cache
            .as_ref()
            .filter(|s| s.read_at.elapsed() < Duration::from_secs(1))
        {
            return entry
                .snapshot
                .clone()
                .ok_or(StatusCode::SERVICE_UNAVAILABLE);
        }
        tokio::task::spawn_blocking(move || {
            let report = CachedStatus::read(Some(&address));
            let snapshot = report.snapshot.clone();
            *cache = Some(report);
            snapshot
        })
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)
    }

    fn authorize(
        &self,
        profile: &access::Profile,
        id: &str,
        right: Permission,
    ) -> WebResult<usize> {
        let allowed = match right {
            Permission::Live => profile.live.iter().any(|i| i == id),
            Permission::Events => profile.events.iter().any(|i| i == id),
            Permission::Zones => !self.sample && profile.zones.iter().any(|i| i == id),
        };
        if !allowed {
            return Err(StatusCode::NOT_FOUND);
        }
        self.config
            .camera
            .iter()
            .position(|cam| cam.id == id)
            .ok_or(StatusCode::NOT_FOUND)
    }
}

fn trusted_request(port: u16, req: &Request) -> bool {
    let h = req.headers();
    let Some(host) = h.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    // HTTP clients can omit :80 in either authority. Keep the hostname
    // identical even when the Origin and Host use different spellings.
    let host = host
        .strip_suffix(&format!(":{port}"))
        .or_else(|| (port == 80).then_some(host));
    let Some(host @ ("127.0.0.1" | "localhost")) = host else {
        return false;
    };
    if let Some(value) = h.get("sec-fetch-site") {
        if value != "same-origin" && value != "none" {
            return false;
        }
    }
    match h.get(header::ORIGIN) {
        Some(origin) => {
            origin == format!("http://{host}:{port}").as_str()
                || (port == 80 && origin == format!("http://{host}").as_str())
        }
        None => req.method() == Method::GET || req.method() == Method::HEAD,
    }
}

async fn guard(State(app): State<Shared>, req: Request, next: Next) -> Response {
    let mut res = if trusted_request(app.port, &req) {
        next.run(req).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    };
    let headers = res.headers_mut();
    for (name,value) in [
        ("cache-control","private, no-store"),
        ("x-content-type-options","nosniff"),
        ("referrer-policy","no-referrer"),
        ("content-security-policy","default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; media-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"),
        ("cross-origin-resource-policy","same-origin"),
        ("permissions-policy","camera=(), microphone=(), geolocation=()"),
    ]{headers.insert(name,HeaderValue::from_static(value));}
    res
}

const MAX_REQUEST_BYTES: usize = 64 * 1024;
const ACCOUNT_TIMEOUT: Duration = Duration::from_secs(2);
// Login checks include an optional wait for the account watcher. Keep
// them separate from the requests made by already signed-in browsers.
static SIGN_INS: Semaphore = Semaphore::const_new(4);
static SESSION_CHECKS: Semaphore = Semaphore::const_new(16);

struct WorkerDeadline {
    at: Instant,
    #[cfg(test)]
    expire_on: Option<tokio::sync::oneshot::Receiver<()>>,
}

impl From<Instant> for WorkerDeadline {
    fn from(at: Instant) -> Self {
        Self {
            at,
            #[cfg(test)]
            expire_on: None,
        }
    }
}

impl WorkerDeadline {
    // Start the worker first. Tests can then trigger the real Tokio timeout
    // while it holds its permit at a specific, observable step.
    async fn wait<F: std::future::Future>(
        self,
        worker: F,
    ) -> Result<F::Output, tokio::time::error::Elapsed> {
        let at = self.at;
        #[cfg(test)]
        let at = if let Some(entered) = self.expire_on {
            tokio::time::timeout_at(at.into(), entered)
                .await
                .expect("Worker never reached the blocked step")
                .expect("Worker exited before the blocked step");
            Instant::now()
        } else {
            at
        };
        tokio::time::timeout_at(at.into(), worker).await
    }

    #[cfg(test)]
    fn after_step() -> (tokio::sync::oneshot::Sender<()>, Self) {
        let (signal, entered) = tokio::sync::oneshot::channel();
        let deadline = Self {
            at: Instant::now() + Duration::from_secs(30),
            expire_on: Some(entered),
        };
        (signal, deadline)
    }
}

async fn account_before<T: Send + 'static>(
    slots: &'static Semaphore,
    until: impl Into<WorkerDeadline>,
    check: impl FnOnce() -> WebResult<T> + Send + 'static,
) -> WebResult<T> {
    let timer = until.into();
    let deadline = timer.at;
    let permit = slots
        .try_acquire()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let result = open_before(timer, move || {
        let _permit = permit;
        if Instant::now() >= deadline {
            return Err(StatusCode::GATEWAY_TIMEOUT);
        }
        check()
    })
    .await?;
    // The timer and a completed task may both be ready on the same poll.
    if Instant::now() >= deadline {
        return Err(StatusCode::GATEWAY_TIMEOUT);
    }
    Ok(result)
}

async fn authenticate(
    State(app): State<Shared>,
    mut req: Request,
    next: Next,
) -> WebResult<Response> {
    let clip = req.extensions().get::<MatchedPath>().is_some_and(|route| {
        matches!(
            route.as_str(),
            "/api/cameras/{id}/clips/{clip}" | "/api/cameras/{id}/clips/{clip}/compatible"
        )
    });
    let headers = app.origin.session(req.headers(), clip)?;
    // A client can pause after the headers while its grant is revoked.
    // Finish receiving the bounded draft or search before consulting the
    // session and launch location. Keep GET and range requests streaming.
    if matches!(*req.method(), Method::PUT | Method::POST) {
        let body = std::mem::take(req.body_mut());
        let bytes = tokio::time::timeout(
            Duration::from_secs(10),
            axum::body::to_bytes(body, MAX_REQUEST_BYTES),
        )
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
        *req.body_mut() = bytes.into();
    }
    let terminal = app.access.terminal_grant();
    let deadline = Instant::now() + ACCOUNT_TIMEOUT;
    let (profile, catalog) = account_before(&SESSION_CHECKS, deadline, move || {
        let (profile, catalog) = app.access.user(&headers)?;
        app.location.check(&app.access)?;
        Ok::<_, StatusCode>((profile, catalog))
    })
    .await?;
    req.extensions_mut().insert(profile);
    req.extensions_mut().insert(catalog);
    let response = next.run(req).await;
    match terminal {
        Some(grant) => terminal_response(grant, response),
        None => Ok(response),
    }
}

fn terminal_response(grant: access::TerminalGrant, response: Response) -> WebResult<Response> {
    use futures_util::StreamExt;
    // A preview can wait on the next frame, and a response body may not
    // be polled until long after the handler returns. Check at both points.
    if !grant.current() {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(response.map(|body| {
        axum::body::Body::from_stream(body.into_data_stream().map(move |chunk| {
            if !grant.current() {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            chunk.map_err(io::Error::other)
        }))
    }))
}

async fn login(
    State(app): State<Shared>,
    Json(data): Json<access::Credentials>,
) -> WebResult<Response> {
    let deadline = Instant::now() + ACCOUNT_TIMEOUT;
    let server = app.clone();
    let checked = account_before(&SIGN_INS, deadline, move || {
        let checked = server.access.check_login(data)?;
        server.location.check(&server.access)?;
        Ok(checked)
    })
    .await?;
    let cookie = app
        .origin
        .issued(&app.access.admit_login(checked, deadline)?)?;
    Ok((StatusCode::NO_CONTENT, cookie).into_response())
}

async fn logout(State(app): State<Shared>, headers: HeaderMap) -> WebResult<Response> {
    let headers = app.origin.session(&headers, false)?;
    app.access.logout(&headers)?;
    // A delayed Set-Cookie deletion could erase a newer login in another
    // tab. The retired cookie cannot open clips or APIs, and expires on
    // its own or is overwritten by the next login on this port.
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn cameras(
    State(app): State<Shared>,
    Extension(user): Extension<access::Profile>,
) -> Json<Value> {
    let motion = !app.sample && user.live.iter().any(|id| app.config.is_motion(id));
    let items: Vec<_> = app
        .config
        .camera
        .iter()
        .filter_map(|cam| {
            let live = user.live.contains(&cam.id);
            let events = user.events.contains(&cam.id);
            (live || events).then(|| {
                let mut item = json!({"id":cam.id, "name":cam.name,"live":live,"events":events,
                    "zones":!app.sample && user.zones.contains(&cam.id)});
                if live && motion && !app.config.is_motion(&cam.id) {
                    item["motion"] = Value::Bool(false);
                }
                item
            })
        })
        .collect();
    Json(json!({
        "username": user.username,
        "cameras": items,
        "sample": app.sample,
        "motion_only": motion,
    }))
}

// Keep live-only grants limited to a brief indication. Recording is the
// continuous mode, where motion detection is inactive.
fn motion_ms(status: &activity::CameraStatus, now: u64) -> u64 {
    if status.state != activity::State::Watching {
        return 0;
    }
    status
        .last_motion
        .and_then(|seconds| seconds.checked_mul(1000))
        .and_then(|start| now.checked_sub(start))
        .map_or(0, |age| 8000u64.saturating_sub(age))
}

async fn activity(
    State(app): State<Shared>,
    Extension(user): Extension<access::Profile>,
) -> WebResult<Json<Value>> {
    if user.live.is_empty() || app.sample {
        return Err(StatusCode::NOT_FOUND);
    }
    let snapshot = app.snapshot().await?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .as_millis() as u64;
    // Filter after the shared read, on every request. Explicitly select fields
    // so future recorder diagnostics cannot accidentally cross this boundary.
    let items: Vec<_> = app
        .config
        .camera
        .iter()
        .zip(&snapshot.cameras)
        .filter(|(cam, _)| user.live.contains(&cam.id))
        .map(|(cam, status)| {
            json!({
                "id": cam.id,
                "state": status.state,
                "invalid_zones": status.invalid_zones,
                "motion_ms": motion_ms(status, now)
            })
        })
        .collect();
    Ok(Json(json!({"cameras": items})))
}

async fn jpeg(
    State(app): State<Shared>,
    Extension(user): Extension<access::Profile>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> WebResult<Response> {
    let index = app.authorize(&user, &id, Permission::Live)?;
    let size = if headers
        .get("x-kestrel-preview")
        .is_some_and(|v| v == "tile")
    {
        preview::Size::Tile
    } else {
        preview::Size::Full
    };
    let seen = headers.get(header::IF_NONE_MATCH);
    let frame = app
        .previews
        .jpeg(index, size, seen)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let Some(frame) = frame else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    let mut response = if seen == Some(&frame.tag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        ([(header::CONTENT_TYPE, "image/jpeg")], frame.jpeg).into_response()
    };
    response.headers_mut().insert(header::ETAG, frame.tag);
    response
        .headers_mut()
        .insert(header::VARY, HeaderValue::from_static("X-Kestrel-Preview"));
    Ok(response)
}

const ZONE_TIMEOUT: Duration = Duration::from_secs(5);
static ZONE_WORKERS: Semaphore = Semaphore::const_new(4);

// Keep sidecar reads and syncs off the shared blocking pool. A timed-out
// request loses its wait, never the capacity held by a stalled worker.
async fn zone_before<T: Send + 'static>(
    slots: &'static Semaphore,
    until: impl Into<WorkerDeadline>,
    work: impl FnOnce(&dyn Fn() -> bool) -> WebResult<T> + Send + 'static,
) -> WebResult<T> {
    let timer = until.into();
    let deadline = timer.at;
    let permit = slots
        .try_acquire()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let (reply, wait) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("web-zones".into())
        .spawn(move || {
            let _permit = permit;
            let active = || !reply.is_closed() && Instant::now() < deadline;
            if active() {
                let result = work(&active);
                let _ = reply.send(result);
            }
        })
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let result = timer
        .wait(wait)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if Instant::now() >= deadline {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    result
}

struct ZoneFile {
    path: PathBuf,
    key: [u8; 32],
    revision: std::sync::RwLock<u64>,
}

impl ZoneFile {
    fn new(path: PathBuf, epoch: [u8; 16], camera: &str) -> Self {
        // Validators must be server- and camera-specific, with no stream
        // addresses or file names included in anything sent to browsers.
        let key = Sha256::new()
            .chain_update(epoch)
            .chain_update(camera)
            .finalize()
            .into();
        Self {
            path,
            key,
            revision: Default::default(),
        }
    }

    fn snapshot(&self, revision: u64) -> WebResult<(zones::Settings, String)> {
        let profile = zones::load_profile(&self.path).map_err(|_| StatusCode::CONFLICT)?;
        // The browser edits one all-day mask. Never flatten a scheduled
        // camera or return a validator for a partial view of its rules.
        if profile.desktop_only() {
            return Err(StatusCode::LOCKED);
        }
        let current = profile.day;
        let bytes = serde_json::to_vec(&(self.key, revision, &current))
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok((current, format!("\"{:x}\"", Sha256::digest(bytes))))
    }

    fn read(&self) -> WebResult<(zones::Settings, String)> {
        let revision = self.revision.try_read().map_err(|_| StatusCode::CONFLICT)?;
        self.snapshot(*revision)
    }

    fn save(
        &self,
        headers: &HeaderMap,
        input: &zones::Settings,
        active: &dyn Fn() -> bool,
        publish: impl FnOnce(
            &std::path::Path,
            &zones::Settings,
            &zones::Settings,
        ) -> Result<zones::SaveOutcome>,
    ) -> WebResult<Response> {
        input
            .validate()
            .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
        // A reload cannot return the old validator while a delayed
        // publication is still in flight, even before its directory lock.
        let mut revision = self
            .revision
            .try_write()
            .map_err(|_| StatusCode::CONFLICT)?;
        let (original, etag) = self.snapshot(*revision)?;
        if !headers.get_all(header::IF_MATCH).iter().eq([etag.as_str()]) {
            return Err(StatusCode::PRECONDITION_FAILED);
        }
        if !active() {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        // Desktop changes can race this check. Preserve the checked writer
        // and let a rejected draft retry with its original validator.
        let result = match publish(&self.path, &original, input) {
            Err(e) if e.is::<zones::ProfileTooLarge>() => {
                return Err(StatusCode::PAYLOAD_TOO_LARGE)
            }
            Ok(zones::SaveOutcome::Conflict) => return Err(StatusCode::CONFLICT),
            Ok(zones::SaveOutcome::Saved) => Ok(StatusCode::NO_CONTENT.into_response()),
            Ok(zones::SaveOutcome::VisibleNotSynced) => {
                Ok(Json(json!({"durable": false})).into_response())
            }
            Err(_) => Err(StatusCode::SERVICE_UNAVAILABLE),
        };
        // Even writing the same rule may have published a new file. Never
        // accept the old validator after a lost reply or failed confirmation.
        *revision = revision.wrapping_add(1);
        result
    }
}

async fn settings(
    State(app): State<Shared>,
    Extension(user): Extension<access::Profile>,
    Path(id): Path<String>,
) -> WebResult<Response> {
    let index = app.authorize(&user, &id, Permission::Zones)?;
    let (current, etag) = zone_before(&ZONE_WORKERS, Instant::now() + ZONE_TIMEOUT, move |_| {
        app.zone_files[index].read()
    })
    .await?;
    Ok(([(header::ETAG, etag)], Json(current)).into_response())
}

// Score only the supplied draft against this camera's latest comparison.
// The raw change masks stay inside the server, independent of saved settings.
async fn zone_test(
    State(app): State<Shared>,
    Extension(user): Extension<access::Profile>,
    Path(id): Path<String>,
    Json(draft): Json<zones::Settings>,
) -> WebResult<Json<Value>> {
    let index = app.authorize(&user, &id, Permission::Zones)?;
    if draft.advanced() {
        return Err(StatusCode::LOCKED);
    }
    if !app.config.is_motion(&id) {
        return Err(StatusCode::NOT_FOUND);
    }
    let address = app.activity.clone().ok_or(StatusCode::NOT_FOUND)?;
    let camera = app.camera_probes[index]
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let slot = app
        .probe_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    tokio::task::spawn_blocking(move || {
        // Even a cancelled HTTP request holds its slots until the read ends.
        let _permits = (slot, camera);
        draft
            .validate()
            .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
        let sample = address
            .probe(index)
            .and_then(|probe| probe.read())
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let score = sample.score(&draft);
        Ok(Json(json!({
            "changed": score.changed,
            "ignored": score.ignored,
            "threshold": score.threshold,
            "triggered": score.triggered,
        })))
    })
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
}

async fn set_zones(
    State(app): State<Shared>,
    Extension(user): Extension<access::Profile>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(input): Json<zones::Settings>,
) -> WebResult<Response> {
    let index = app.authorize(&user, &id, Permission::Zones)?;
    if input.advanced() {
        return Err(StatusCode::LOCKED);
    }
    if !headers.contains_key(header::IF_MATCH) {
        return Err(StatusCode::PRECONDITION_REQUIRED);
    }
    let result = zone_before(
        &ZONE_WORKERS,
        Instant::now() + ZONE_TIMEOUT,
        move |active| app.zone_files[index].save(&headers, &input, active, zones::save_checked),
    )
    .await;
    zone_save_reply(result)
}

fn zone_save_reply(result: WebResult<Response>) -> WebResult<Response> {
    match result {
        Err(StatusCode::SERVICE_UNAVAILABLE) => Ok((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"outcome":"unknown","reload":true,
                "message":"Reload zones, check the current rule and save again when storage is available."})),
        ).into_response()),
        other => other,
    }
}

fn archive_tab(headers: &HeaderMap) -> WebResult<u128> {
    let Some(tab) = headers.get("X-Kestrel-Tab") else {
        return Ok(0); // Older clients share a default history.
    };
    let tab = tab.to_str().map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    if tab.len() != 32 || !tab.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    u128::from_str_radix(tab, 16).map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)
}

async fn events(
    State(app): State<Shared>,
    Extension(catalog): Extension<Arc<media::Catalog>>,
    Extension(user): Extension<access::Profile>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> WebResult<Json<Value>> {
    list_events(app, catalog, user, id, archive_tab(&headers)?, None).await
}

#[derive(serde::Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Search {
    At {
        at: f64,
    },
    Playhead {
        playhead: f64,
    },
    Follow {
        at: f64,
        target: String,
        keep: Option<String>,
    },
    Older {
        older: EventKey,
    },
    Newer {
        newer: EventKey,
    },
    OlderSaved {
        older: Reference,
    },
    NewerSaved {
        newer: Reference,
    },
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    cursor: String,
}

async fn find_events(
    State(app): State<Shared>,
    Extension(catalog): Extension<Arc<media::Catalog>>,
    Extension(user): Extension<access::Profile>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(search): Json<Search>,
) -> WebResult<Json<Value>> {
    list_events(app, catalog, user, id, archive_tab(&headers)?, Some(search)).await
}

async fn list_events(
    app: Shared,
    catalog: Arc<media::Catalog>,
    user: access::Profile,
    id: String,
    tab: u128,
    search: Option<Search>,
) -> WebResult<Json<Value>> {
    let index = app.authorize(&user, &id, Permission::Events)?;
    enum Query {
        Direct(EventPage),
        Saved(Arc<media::SavedKey>, fn(EventKey) -> EventPage),
    }
    let mut target = None;
    let query = match search {
        None => Query::Direct(EventPage::Latest),
        Some(Search::At { at }) => Query::Direct(EventPage::Near(
            Moment::search(at, app.sample).ok_or(StatusCode::UNPROCESSABLE_ENTITY)?,
        )),
        Some(Search::Playhead { playhead }) => Query::Direct(EventPage::Near(
            Moment::playhead(playhead, app.sample).ok_or(StatusCode::UNPROCESSABLE_ENTITY)?,
        )),
        Some(Search::Follow {
            at,
            target: expected,
            keep,
        }) => {
            let invalid =
                |id: &String| id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit());
            if invalid(&expected) || keep.as_ref().is_some_and(invalid) {
                return Err(StatusCode::UNPROCESSABLE_ENTITY);
            }
            // Rank against the same instant used to select the comparison
            // frame. Rounding down can fill the page with earlier events.
            target = Some(media::Follow {
                id: expected,
                at,
                keep,
            });
            Query::Direct(EventPage::Near(
                Moment::playhead(at, app.sample).ok_or(StatusCode::UNPROCESSABLE_ENTITY)?,
            ))
        }
        Some(Search::Older { older }) => Query::Direct(EventPage::Older(older)),
        Some(Search::Newer { newer }) => Query::Direct(EventPage::Newer(newer)),
        Some(Search::OlderSaved { older }) => {
            Query::Saved(catalog.cursor(tab, index, &older.cursor)?, EventPage::Older)
        }
        Some(Search::NewerSaved { newer }) => {
            Query::Saved(catalog.cursor(tab, index, &newer.cursor)?, EventPage::Newer)
        }
    };
    if let Query::Direct(page) = &query {
        if let Some(key) = page.boundary() {
            // Older clients can echo a short imported key inline. Archive
            // ordering accepts finite dates outside the Jump picker range.
            if !key.start.is_finite()
                || (!app.sample && Moment::precise(key.start).is_none())
                || key.row.is_some_and(|row| !app.sample || row < 2)
                || key
                    .id
                    .as_ref()
                    .is_some_and(|id| !app.sample || id.len() > media::INLINE_ID)
            {
                return Err(StatusCode::UNPROCESSABLE_ENTITY);
            }
        }
    }
    let priority = target
        .as_ref()
        .map(|follow| catalog.follow_target(index, &follow.id, follow.at))
        .transpose()?;
    let permit = app.access.reader(&user)?;
    catalog
        .list_before(
            tab,
            Instant::now() + Duration::from_secs(10),
            move |active| {
                let _permit = permit;
                let (page, refresh) = match query {
                    Query::Direct(page) => (page, None),
                    Query::Saved(key, direction) => (direction(key.read()?), Some(key)),
                };
                let mut result = media::Page::ranked(
                    &app.config,
                    index,
                    app.sample,
                    &page,
                    priority.as_ref(),
                    active,
                )?;
                // Refresh resubmits the query for the displayed page.
                result.cursors.extend(refresh);
                Ok(result)
            },
            target,
        )
        .await
        .map(Json)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Comparison {
    from: String,
    at: f64,
}

async fn compare(
    State(app): State<Shared>,
    Extension(catalog): Extension<Arc<media::Catalog>>,
    Extension(user): Extension<access::Profile>,
    Path(id): Path<String>,
    Json(Comparison { from, at }): Json<Comparison>,
) -> WebResult<Json<Value>> {
    app.authorize(&user, &from, Permission::Events)?;
    let index = app.authorize(&user, &id, Permission::Events)?;
    let permit = app.access.reader(&user)?;
    let clip = catalog
        .comparison(app.config.clone(), index, app.sample, at, permit)
        .await?;
    Ok(Json(json!({"username":user.username,"clip":clip})))
}

async fn clip(
    State(app): State<Shared>,
    Extension(catalog): Extension<Arc<media::Catalog>>,
    Extension(user): Extension<access::Profile>,
    Path((id, handle)): Path<(String, String)>,
    route: MatchedPath,
    headers: HeaderMap,
) -> WebResult<Response> {
    let index = app.authorize(&user, &id, Permission::Events)?;
    let permit = app.access.reader(&user)?;
    let download = app.access.download(&user)?;
    let deadline = Instant::now() + compat::TIMEOUT;
    let (watch, waiting) = tokio::sync::oneshot::channel::<()>();
    let result = open_before(deadline, move || {
        let _permit = permit;
        let active = || !watch.is_closed() && Instant::now() < deadline;
        let (source, filename) = catalog
            .file_active(&app.config, index, app.sample, &handle, active)
            .map_err(|_| StatusCode::NOT_FOUND)?;
        let file = if route.as_str().ends_with("/compatible") {
            let file = app
                .conversions
                .compatible(&app.config.camera[index], source, deadline, active)
                .map_err(|_| StatusCode::UNSUPPORTED_MEDIA_TYPE)?
                .ok_or(StatusCode::TOO_MANY_REQUESTS)?;
            media::StreamFile::Compatible(file)
        } else {
            media::StreamFile::Original(source)
        };
        // Include file length and range preparation in the same deadline.
        // Response-body reads are driven separately by the browser.
        media::stream(file, &filename, &headers, download)
    })
    .await;
    drop(waiting);
    result
}

// Synchronous disk reads or GStreamer teardown may wait indefinitely even
// after the bus timed out. End the HTTP wait independently. A detached worker
// retains its reader permits, but source I/O never owns the converter.
async fn open_before<T: Send + 'static>(
    deadline: impl Into<WorkerDeadline>,
    open: impl FnOnce() -> WebResult<T> + Send + 'static,
) -> WebResult<T> {
    deadline
        .into()
        .wait(tokio::task::spawn_blocking(open))
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
}

fn routes(app: Shared) -> Router {
    let private = Router::new()
        .route("/api/cameras", get(cameras))
        .route("/api/activity", get(activity))
        .route("/api/cameras/{id}/preview.jpg", get(jpeg))
        .route("/api/cameras/{id}/events", get(events).post(find_events))
        .route("/api/cameras/{id}/compare", post(compare))
        .route("/api/cameras/{id}/clips/{clip}", get(clip))
        .route("/api/cameras/{id}/clips/{clip}/compatible", get(clip))
        .route("/api/cameras/{id}/zones", get(settings).put(set_zones))
        .route("/api/cameras/{id}/zone-test", post(zone_test))
        .route_layer(middleware::from_fn_with_state(app.clone(), authenticate));
    Router::new()
        .route(
            "/",
            get(|| async { Html(include_str!("../../web/index.html")) }),
        )
        .route(
            "/compare.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../web/compare.js"),
                )
            }),
        )
        .route(
            "/kestrel.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../../web/kestrel.css"),
                )
            }),
        )
        .route(
            "/kestrel.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../web/kestrel.js"),
                )
            }),
        )
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .merge(private)
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app)
}

// A private pipe sets the desktop session's lifetime, including an
// unexpected viewer exit. A standalone CLI server never reads this pipe.
fn viewer_session() -> Result<([u8; 32], tokio::sync::oneshot::Receiver<()>)> {
    let mut stamp = [0; 32];
    io::stdin().read_exact(&mut stamp)?;
    Ok((stamp, stop_on_input(None)?))
}

const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

// Dropping Tokio cancels its timers but waits for detached blocking reads.
// The deadline must outlive the runtime even if stdin is still open.
fn shutdown_watchdog(expired: impl FnOnce() + Send + 'static) -> io::Result<()> {
    std::thread::Builder::new()
        .name("away-shutdown".into())
        .spawn(move || {
            std::thread::sleep(SHUTDOWN_GRACE);
            expired();
        })?;
    Ok(())
}

fn signal_input_stop(
    mut input: impl Read,
    terminal: Option<access::TerminalGrant>,
    stop: tokio::sync::oneshot::Sender<()>,
) {
    let _ = input.read_exact(&mut [0]);
    if let Some(grant) = terminal {
        grant.revoke();
    }
    let _ = stop.send(());
}

fn stop_on_input(
    terminal: Option<access::TerminalGrant>,
) -> Result<tokio::sync::oneshot::Receiver<()>> {
    let (stop, stopped) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("desktop".into())
        .spawn(move || {
            signal_input_stop(io::stdin(), terminal, stop);
            // The reader only latches revocation. This hard deadline stays
            // independent of the async shutdown task and session cleanup.
            std::thread::sleep(SHUTDOWN_GRACE);
            std::process::exit(0);
        })?;
    Ok(stopped)
}

fn display_key(access: &access::Access, key: &str, mut out: impl io::Write) -> Result<()> {
    writeln!(out, "Key       {key}")?;
    out.flush()?;
    // A paused terminal can block the write. Start the clock only once
    // the key is visible, and never reopen a grant revoked during output.
    access.begin_pairing()
}

// Inherited by accepted Linux sockets. This also expires a zero-window
// connection when HTTP stops polling the body and its disk-read timer.
fn bound_writes(listener: &tokio::net::TcpListener) -> Result<()> {
    nix::sys::socket::setsockopt(listener, nix::sys::socket::sockopt::TcpUserTimeout, &20_000)?;
    Ok(())
}

#[tokio::test]
async fn accepted_connections_expire_stalled_writes() -> Result<()> {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    bound_writes(&listener)?;
    let _client = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
    let (conn, _) = listener.accept().await?;
    assert_eq!(
        nix::sys::socket::getsockopt(&conn, nix::sys::socket::sockopt::TcpUserTimeout)?,
        20_000
    );
    Ok(())
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    if std::env::args_os()
        .skip(1)
        .eq([std::ffi::OsStr::new("--kestrel-live-preview")])
    {
        return preview::live::child();
    }
    let Some(args) = Args::parse(std::env::args().skip(1))? else {
        println!("{HELP}");
        return Ok(());
    };
    ensure!(
        !args.away || (io::stdin().is_terminal() && io::stdout().is_terminal()),
        "Use --away from an interactive terminal with no output redirection"
    );
    let launch = args
        .path
        .unwrap_or_else(|| glib::user_config_dir().join("kestrel/cameras.toml"));
    let viewer = args.viewer.then(viewer_session).transpose()?;
    if let Some(name) = args.revoke {
        let change = accounts::revoke_config(&launch, &name)?;
        println!("Web access revoked. Delete any saved copy of the old key.");
        if change.cleanup_pending() {
            eprintln!("The change is visible. An old account file still needs cleanup.");
        }
        if change.sync_failed() {
            eprintln!("The profile folder failed to sync. Verify revocation after a restart.");
        }
        return Ok(());
    }
    let path = Config::resolve(&launch)?;
    ensure!(
        !args.viewer || path == launch,
        "The desktop configuration moved"
    );
    let dir = accounts::resolved_directory(&path);
    let (cfg, version) = accounts::load_resolved_versioned(&path)?;
    let cfg = Arc::new(cfg);
    let terminal_file = args.away.then_some(version);
    if let (Some(name), Some(output)) = (args.issue, args.output) {
        let change = accounts::issue(&cfg, &dir, &name, &output, &args.rights)?;
        println!("Web account created. The new private key file is needed to sign in.");
        if change.cleanup_pending() {
            eprintln!("The change is visible. An old account file still needs cleanup.");
        }
        if change.sync_failed() {
            eprintln!("The profile folder failed to sync. Keep the key and verify the account after a restart.");
        }
        return Ok(());
    }
    let (access, pairing) = if args.away {
        let (access, key) =
            access::Access::prepare_terminal(&cfg, &args.rights[0], &args.rights[1])?;
        // The input watchdog also bounds shutdown if a sample archive
        // or another synchronous startup step stalls.
        let stopped = stop_on_input(access.terminal_grant())?;
        (access, Some((key, stopped)))
    } else {
        (access::Access::load(&path, &cfg)?, None)
    };
    if let Some((stamp, _)) = &viewer {
        if !access.matches_viewer(&cfg, *stamp) {
            println!("PROFILE_CHANGED");
            bail!("Refresh permissions and reopen the viewer after camera changes");
        }
    }
    let samples = if args.sample {
        let archive = Archive::imported_reader(&cfg)?;
        Some(preview::samples(&archive, &cfg))
    } else {
        cfg.check_transport()?;
        None
    };
    gst::init()?;
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, args.port.unwrap_or(8976)))
        .await
        .inspect_err(|error| {
            if args.viewer && error.kind() == io::ErrorKind::AddrInUse {
                println!("PORT_BUSY");
            }
        })?;
    bound_writes(&listener)?;
    let port = listener.local_addr()?.port();
    let mut zone_epoch = [0; 16];
    getrandom::fill(&mut zone_epoch).map_err(|_| anyhow::anyhow!("Cannot initialize zone tags"))?;
    let activity = (!args.sample)
        .then(|| activity::Address::from_resolved(&path, &cfg))
        .transpose()?;
    let app = Arc::new(App {
        previews: preview::Previews::new(cfg.clone(), samples, activity.clone()),
        activity,
        status_cache: Arc::default(),
        probe_slots: Arc::new(Semaphore::new(4)),
        camera_probes: cfg
            .camera
            .iter()
            .map(|_| Arc::new(Semaphore::new(1)))
            .collect(),
        zone_files: cfg
            .camera
            .iter()
            .map(|cam| ZoneFile::new(zones::camera_path_resolved(&path, cam), zone_epoch, &cam.id))
            .collect(),
        location: Location {
            launch,
            resolved: path,
            terminal_file,
            changed: AtomicBool::new(false),
        },
        config: cfg,
        port,
        origin: origin::Binding::new(port)?,
        access,
        sample: args.sample,
        conversions: media::Conversions::default(),
    });
    let cache = Arc::downgrade(&app);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
            let Some(app) = cache.upgrade() else {
                break;
            };
            app.conversions.reap();
        }
    });
    println!("Kestrel web companion on http://127.0.0.1:{port}/");
    let input = if let Some((key, mut stopped)) = pairing {
        println!("Forward local port {port} to 127.0.0.1:{port} in your SSH client.");
        println!("One sign-in within 5 minutes. Sign out or press Enter to stop. Maximum 8 hours.");
        println!("Account   away");
        // Archive and preview setup can take time. Check the launch alias
        // and descriptor version before starting the five-minute clock.
        ensure!(
            app.location.check(&app.access).is_ok(),
            "Configuration changed during startup"
        );
        if !matches!(
            stopped.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ) {
            return Ok(());
        }
        display_key(&app.access, &key, io::stdout())?;
        Some(stopped)
    } else {
        None
    };
    let terminal = Arc::downgrade(&app);
    let server = axum::serve(listener, routes(app));
    if let Some(mut stopped) = input {
        let finish = async move {
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {
                        if terminal.upgrade().is_none_or(|app| app.location.changed.load(Ordering::Acquire) || app.access.terminal_done()) {
                            break;
                        }
                    }
                }
            }
            // The process owns no recorder and has no durable account to remove.
            // Stop serving even if a browser keeps an old download open.
            if shutdown_watchdog(|| std::process::exit(0)).is_err() {
                std::process::exit(1);
            }
            if let Some(app) = terminal.upgrade() {
                app.access.stop_terminal();
            }
        };
        server.with_graceful_shutdown(finish).await?;
    } else if let Some((_, stopped)) = viewer {
        server
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await?;
    } else {
        server.await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matching(tag: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_MATCH, tag.parse().unwrap());
        headers
    }

    async fn assert_reload(result: WebResult<Response>) -> Result<()> {
        let response = zone_save_reply(result).unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = axum::body::to_bytes(response.into_body(), 1024).await?;
        let receipt: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(receipt["outcome"], "unknown");
        assert_eq!(receipt["reload"], true);
        assert!(receipt.get("durable").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn zone_timeout_keeps_capacity_and_requires_a_fresh_validator() -> Result<()> {
        static POOL: Semaphore = Semaphore::const_new(1);
        let root = tempfile::tempdir()?;
        let zone = Arc::new(ZoneFile::new(
            root.path().join("zones/gate.toml"),
            [0; 16],
            "gate",
        ));
        let (input, tag) = zone.read().unwrap();
        let headers = matching(&tag);
        let (release, wait) = std::sync::mpsc::channel();
        let worker = zone.clone();
        // Save the same values, then block confirmation past the HTTP deadline.
        let (published, deadline) = WorkerDeadline::after_step();
        let result = zone_before(&POOL, deadline, move |active| {
            worker.save(&headers, &input, active, |path, original, draft| {
                let saved = zones::save_checked(path, original, draft)?;
                published.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5))?;
                Ok(saved)
            })
        })
        .await;
        assert_reload(result).await?;
        assert_eq!(zone.read().unwrap_err(), StatusCode::CONFLICT);
        let busy = zone_before(&POOL, Instant::now() + ZONE_TIMEOUT, |_| Ok(())).await;
        assert_eq!(busy, Err(StatusCode::TOO_MANY_REQUESTS));
        release.send(())?;
        let _permit = tokio::time::timeout(Duration::from_secs(2), POOL.acquire()).await??;
        let (input, new) = zone.read().unwrap();
        assert_ne!(new, tag);
        assert_eq!(
            zone.save(&matching(&tag), &input, &|| true, zones::save_checked)
                .unwrap_err(),
            StatusCode::PRECONDITION_FAILED
        );
        assert_eq!(
            zone.save(&matching(&new), &input, &|| true, zones::save_checked)
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
        Ok(())
    }

    #[tokio::test]
    async fn failed_zone_confirmation_is_unknown_even_after_publication() -> Result<()> {
        let root = tempfile::tempdir()?;
        let zone = ZoneFile::new(root.path().join("zones/gate.toml"), [0; 16], "gate");
        let (mut draft, tag) = zone.read().unwrap();
        draft.sensitivity = 74;
        let canceled = zone.save(&matching(&tag), &draft, &|| false, zones::save_checked);
        assert_reload(canceled).await?;
        assert!(!zone.path.exists());
        let failed = zone.save(
            &matching(&tag),
            &draft,
            &|| true,
            |path, original, input| {
                ensure!(zones::save_checked(path, original, input)? == zones::SaveOutcome::Saved);
                Err(io::Error::other("simulated final read failure").into())
            },
        );
        assert_reload(failed).await?;
        let (visible, fresh) = zone.read().unwrap();
        assert_eq!(visible, draft);
        assert_eq!(
            zone.save(&matching(&fresh), &visible, &|| true, zones::save_checked)
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
        Ok(())
    }

    #[tokio::test]
    async fn abandoned_zone_read_cannot_free_a_blocked_worker() -> Result<()> {
        static POOL: Semaphore = Semaphore::const_new(1);
        let (ready, entered) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let (state, finished) = tokio::sync::oneshot::channel();
        let reading = tokio::spawn(zone_before(
            &POOL,
            Instant::now() + ZONE_TIMEOUT,
            move |active| {
                let _ = ready.send(());
                let _ = wait.recv_timeout(Duration::from_secs(5));
                let _ = state.send(active());
                Ok(())
            },
        ));
        entered.await?;
        reading.abort();
        assert!(reading.await.unwrap_err().is_cancelled());
        assert_eq!(POOL.available_permits(), 0);
        release.send(())?;
        assert!(!finished.await?);
        let _permit = tokio::time::timeout(Duration::from_secs(2), POOL.acquire()).await??;
        Ok(())
    }

    #[test]
    fn away_is_explicit_read_only_and_does_not_extend_a_selection() {
        let parse = |line: &str| Args::parse(line.split_whitespace().map(String::from));
        for bad in [
            "--away --zones *",
            "--away --issue away --key-out key",
            "--away --revoke reader",
            "profile --away --viewer-session",
            "--away --away",
            "--live a",
        ] {
            assert!(parse(bad).is_err());
        }
        let default = parse("--away").unwrap().unwrap();
        assert!(default.away);
        assert_eq!(default.rights, ["*", "", ""]);
        let one = parse("profile --events a --away").unwrap().unwrap();
        assert_eq!(one.rights, ["", "a", ""]);
    }

    #[test]
    fn hyphenated_camera_ids_have_unambiguous_permission_values() -> Result<()> {
        let parse = |line: &str| Args::parse(line.split_whitespace().map(String::from));
        for omitted in [
            "--away --events",
            "--away --live",
            "--away --events=",
            "--away --live=",
            "--away --live --events a",
            "--away --events=a --events b",
            "--away --live a --live=b",
            "--away --zones=-entry",
        ] {
            assert!(parse(omitted).is_err(), "{omitted}");
        }
        let cfg = Config::parse(
            "camera=[{id='-entry',name='Entry',codec='h264',url='rtsps://127.0.0.1/a'}, {id='yard',name='Yard',codec='h264',url='rtsps://127.0.0.1/b'}]"
        )?;
        let opts = parse("--away --live=-entry --events=-entry")?.unwrap();
        assert_eq!(opts.rights, ["-entry", "-entry", ""]);
        let (access, _) = access::Access::terminal(&cfg, &opts.rights[0], &opts.rights[1])?;
        assert!(!access.terminal_done());
        Ok(())
    }

    #[test]
    fn a_restored_parent_cannot_validate_a_different_loaded_camera_profile() -> Result<()> {
        use std::fs;
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let current = root.join("current");
        let other = root.join("other");
        let moved = root.join("moved");
        let path = current.join("cameras.toml");
        for (directory, id) in [(&current, "gate"), (&other, "yard")] {
            fs::create_dir(directory)?;
            fs::write(
                directory.join("cameras.toml"),
                format!("[[camera]]\nid='{id}'\nname='test'\ncodec='h264'\nurl='rtsps://127.0.0.1/{id}'"),
            )?;
        }
        let launch = root.join("alias");
        std::os::unix::fs::symlink(&path, &launch)?;
        let resolved = Config::resolve(&launch)?;
        let before = resolved.symlink_metadata()?;
        fs::rename(&current, &moved)?;
        fs::rename(&other, &current)?;
        let (cfg, version) = accounts::load_resolved_versioned(&resolved)?;
        assert_eq!(cfg.camera[0].id, "yard");
        fs::rename(&current, &other)?;
        fs::rename(&moved, &current)?;
        assert!(kestrel_wall::seal::unchanged(
            &before,
            &resolved.symlink_metadata()?
        ));
        let (access, _) = access::Access::terminal(&cfg, "*", "")?;
        let location = Location {
            launch,
            resolved,
            terminal_file: Some(version),
            changed: AtomicBool::new(false),
        };
        assert_eq!(location.check(&access), Err(StatusCode::UNAUTHORIZED));
        assert!(access.terminal_done());
        Ok(())
    }

    #[test]
    fn terminal_permissions_expire_if_the_profile_is_replaced() -> Result<()> {
        let cfg = Config::load(std::path::Path::new("cameras.example.toml"))?;
        let (access, _) = access::Access::terminal(&cfg, "*", "")?;
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().canonicalize()?.join("profile");
        std::fs::write(&path, "one")?;
        let location = Location {
            launch: path.clone(),
            resolved: path.clone(),
            terminal_file: Some(path.symlink_metadata()?),
            changed: AtomicBool::new(false),
        };
        assert!(location.check(&access).is_ok());
        assert!(!access.terminal_done());
        let backup = tmp.path().join("old");
        std::fs::rename(&path, &backup)?;
        std::fs::write(&path, "two")?;
        assert_eq!(location.check(&access), Err(StatusCode::UNAUTHORIZED));
        assert!(access.terminal_done());
        std::fs::rename(backup, &path)?;
        assert_eq!(location.check(&access), Err(StatusCode::UNAUTHORIZED));
        Ok(())
    }

    #[test]
    fn terminal_watchdog_survives_runtime_shutdown_with_a_detached_reader() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        let (wake, wait) = std::sync::mpsc::channel();
        let (report, outcome) = std::sync::mpsc::channel();
        runtime.block_on(async move {
            let (started, ready) = tokio::sync::oneshot::channel();
            let reader = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                let woke = wait.recv_timeout(Duration::from_secs(6)).is_ok();
                report.send(woke).unwrap();
            });
            ready.await?;
            drop(reader);
            shutdown_watchdog(move || {
                let _ = wake.send(());
            })?;
            Ok::<_, anyhow::Error>(())
        })?;
        drop(runtime);
        assert!(outcome.recv_timeout(Duration::from_secs(1))?);
        Ok(())
    }

    #[test]
    fn browser_loopback_authorities_only_omit_the_default_http_port() {
        let accepts = |port, host: &str, origin: &str| {
            let req = Request::post("/api/login")
                .header(header::HOST, host)
                .header(header::ORIGIN, origin)
                .body(axum::body::Body::empty())
                .unwrap();
            trusted_request(port, &req)
        };
        for host in ["localhost", "127.0.0.1"] {
            for header in [host.to_owned(), format!("{host}:80")] {
                assert!(accepts(80, &header, &format!("http://{host}")));
                assert!(accepts(80, &header, &format!("http://{host}:80")));
                assert!(!accepts(8976, &header, &format!("http://{host}")));
            }
        }
        assert!(!accepts(80, "localhost", "http://127.0.0.1"));
        assert!(!accepts(80, "localhost:81", "http://localhost:81"));
        assert!(!accepts(80, "example.invalid", "http://example.invalid"));
        assert!(!accepts(8976, "localhost:8976", "http://localhost"));
        assert!(accepts(8976, "localhost:8976", "http://localhost:8976"));
    }

    #[test]
    fn motion_highlights_expire_and_reject_future_timestamps() {
        let remaining = |last_motion| {
            motion_ms(
                &activity::CameraStatus {
                    state: activity::State::Watching,
                    last_motion,
                    invalid_zones: false,
                },
                20_500,
            )
        };
        assert_eq!(remaining(None), 0);
        assert_eq!(remaining(Some(12)), 0);
        assert_eq!(remaining(Some(13)), 500);
        assert_eq!(remaining(Some(20)), 7500);
        assert_eq!(remaining(Some(21)), 0);
        assert_eq!(remaining(Some(u64::MAX)), 0);
    }
}
