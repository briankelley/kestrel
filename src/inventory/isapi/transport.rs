//! Curl handles Digest and TLS, with no ambient config, proxies or redirects.
//! Pass both URL and login over stdin so process listings do not expose them.
use super::Result;
use nix::sys::memfd::{memfd_create, MFdFlags};
use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::FileExt,
    process::{Command, Stdio},
};

pub(super) const FAILED: &str = "Camera did not respond. Check its connection and web service.";
pub(super) const MAX_XML: usize = 64 * 1024;
const MAX_TAG: usize = 256;
const TIMEOUT: &str = "Camera response timed out. Check the camera and try again.";
const STALE: &str = "The camera rejected a stale revision. Reload before editing.";

// The stream's security preference must never authorize an HTTP write.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum WriteMode {
    VerifiedHttps,
    LegacyHttp,
}

impl WriteMode {
    pub(super) fn validate(self, url: &str) -> Result<()> {
        let expected = match self {
            Self::VerifiedHttps => "https://",
            Self::LegacyHttp => "http://",
        };
        url.starts_with(expected)
            .then_some(())
            .ok_or(super::INVALID)
    }
}

// Keep dispatch state separate from the user-facing message. For instance,
// invalid XML can mean a rejected local draft or an unreadable PUT reply.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum Failure {
    NotSent(&'static str),
    Rejected(&'static str),
    Ambiguous(&'static str),
}

impl Failure {
    fn message(self) -> &'static str {
        match self {
            Self::NotSent(message) | Self::Rejected(message) | Self::Ambiguous(message) => message,
        }
    }
}

use Failure::{Ambiguous, NotSent, Rejected};

type Transfer<T> = std::result::Result<T, Failure>;

pub(super) struct Response {
    pub text: String,
    pub revision: Option<String>,
}

// A single strong HTTP validator. Keep header and curl config syntax out of
// the opaque value. Weak tags do not work with If-Match.
fn strong_tag(header: &str) -> Option<&str> {
    let tag = header.strip_prefix('"')?.strip_suffix('"')?;
    (header.len() <= MAX_TAG
        && tag
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\\')))
    .then_some(tag)
}

fn settings(url: &str, user: &str, password: &str) -> Result<String> {
    if url.contains(['"', '\\']) || url.contains(char::is_control) {
        return Err(super::INVALID);
    }
    let mut config = format!("url = \"{url}\"\n");
    if !user.is_empty() {
        if user.contains(':')
            || user.contains(char::is_control)
            || password.contains(char::is_control)
            || user.len() + password.len() > 1024
        {
            return Err("This login format is unsupported for camera surveys.");
        }
        let login = format!("{user}:{password}")
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        config.push_str(&format!("user = \"{login}\"\n"));
    }
    Ok(config)
}

pub(super) fn get(url: &str, user: &str, password: &str) -> Result<Option<String>> {
    // A legacy exception belongs only to the editor that requested it.
    if !url.starts_with("https://") {
        return Err("Camera surveys require verified HTTPS.");
    }
    request(url, user, password, None, None)
        .map_err(Failure::message)
        .map(|response| response.map(|r| r.text))
        .map_err(|error| match error {
            FAILED => {
                "Survey failed. Check camera HTTPS and certificate trust, or import a survey."
            }
            _ => error,
        })
}

#[cfg(test)]
pub(super) fn loopback(url: &str, user: &str, password: &str) -> Result<Option<String>> {
    assert!(url.starts_with("http://127.0.0.1:"));
    Ok(request(url, user, password, None, None)
        .map_err(Failure::message)?
        .map(|r| r.text))
}

pub(super) fn page(url: &str, user: &str, password: &str, mode: WriteMode) -> Result<Response> {
    mode.validate(url)?;
    request(url, user, password, None, None)
        .map_err(Failure::message)?
        .ok_or(super::controls::UNSUPPORTED)
}

pub(super) fn put(
    url: &str,
    user: &str,
    password: &str,
    body: &str,
    revision: Option<&str>,
    mode: WriteMode,
) -> Transfer<()> {
    mode.validate(url).map_err(NotSent)?;
    if user.is_empty()
        || password.is_empty()
        || body.len() > MAX_XML
        || !body
            .trim_start_matches('\u{feff}')
            .trim_start()
            .starts_with('<')
        || body.contains('\0')
    {
        return Err(NotSent(super::INVALID));
    }
    let reply = request(url, user, password, Some(body), revision)?
        .ok_or(Ambiguous(super::controls::UNSUPPORTED))?
        .text;
    if !reply.trim().is_empty() {
        let status = super::xml(&reply, "ResponseStatus").map_err(Ambiguous)?;
        if super::number(status.root_element(), "statusCode").map_err(Ambiguous)? != 1 {
            return Err(Rejected("The camera rejected these changes."));
        }
    }
    Ok(())
}

fn request(
    url: &str,
    user: &str,
    password: &str,
    body: Option<&str>,
    revision: Option<&str>,
) -> Transfer<Option<Response>> {
    let mut config = settings(url, user, password).map_err(NotSent)?;
    if let Some(xml) = body {
        if let Some(header) = revision {
            let tag = strong_tag(header).ok_or(NotSent(super::INVALID))?;
            config.push_str(&format!("header = \"If-Match: \\\"{tag}\\\"\"\n"));
        }
        // Keep the entire document off argv. Quote for curl's config grammar,
        // including embedded newlines, so XML cannot supply curl directives.
        let data = xml
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t");
        config.push_str(
            "request = \"PUT\"\nheader = \"Content-Type: application/xml; charset=UTF-8\"\n",
        );
        config.push_str(&format!("data-binary = \"{data}\"\n"));
    }
    // Keep curl's status and ETag on a separate, anonymous descriptor. A
    // long header must neither consume XML space nor block a second pipe.
    let metadata = File::from(
        memfd_create("kestrel-http", MFdFlags::MFD_CLOEXEC).map_err(|_| NotSent(super::INVALID))?,
    );
    let mut curl = Command::new("/usr/bin/curl")
        .env_clear()
        .args([
            "--disable",
            "--silent",
            "--globoff",
            "--digest",
            "--noproxy",
            "*",
            "--proto",
            if url.starts_with("https://") {
                "=https"
            } else {
                "=http"
            },
            "--connect-timeout",
            "2",
            "--max-time",
            "4",
            "--max-filesize",
            &MAX_XML.to_string(),
            "--write-out",
            "%{stderr}%{http_code}\n%{time_appconnect}\n%header{etag}",
            "--config",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(metadata.try_clone().map_err(|_| NotSent(super::INVALID))?)
        .spawn()
        .map_err(|_| NotSent("Install curl to read camera details."))?;
    let mut response = Vec::new();
    let mut transfer = || -> Option<()> {
        curl.stdin.take()?.write_all(config.as_bytes()).ok()?;
        curl.stdout
            .take()?
            .take(MAX_XML as u64 + 1)
            .read_to_end(&mut response)
            .ok()?;
        (response.len() <= MAX_XML).then_some(())
    };
    if transfer().is_none() {
        let _ = curl.kill();
        let _ = curl.wait();
        return Err(Ambiguous(super::INVALID));
    }
    let exit = curl.wait().map_err(|_| Ambiguous(super::INVALID))?;
    let mut status = [0; 4];
    metadata
        .read_exact_at(&mut status, 0)
        .map_err(|_| Ambiguous(super::INVALID))?;
    // The TLS setup time is emitted by curl, before any camera-provided
    // bytes. Keep room for an overlong tag so it can never be truncated
    // into an apparently strong revision.
    let mut meta = [0; 32 + MAX_TAG + 1];
    let n = metadata
        .read_at(&mut meta, 4)
        .map_err(|_| Ambiguous(super::INVALID))?;
    let mut fields = meta[..n].splitn(2, |c| *c == b'\n');
    let tls = fields.next().ok_or(Ambiguous(super::INVALID))?;
    let tag = fields.next().ok_or(Ambiguous(super::INVALID))?;
    if !exit.success() {
        let connecting = &status == b"000\n"
            && response.is_empty()
            && std::str::from_utf8(tls)
                .ok()
                .and_then(|s| s.parse::<f64>().ok())
                == Some(0.0);
        // Never recommend legacy transport after TLS succeeded or HTTP
        // started, including a stalled body that ends in curl error 28.
        return Err(Ambiguous(match exit.code() {
            Some(6 | 7 | 28 | 35 | 52 | 56 | 60) if connecting => FAILED,
            Some(28) => TIMEOUT,
            _ => super::INVALID,
        }));
    }
    match &status {
        b"204\n" | b"200\n" => {
            if &status == b"204\n" && (body.is_none() || !response.is_empty()) {
                return Err(Ambiguous(super::INVALID));
            }
            let revision = std::str::from_utf8(tag)
                .ok()
                .filter(|tag| strong_tag(tag).is_some())
                .map(str::to_owned);
            Ok(Some(Response {
                text: String::from_utf8(response).map_err(|_| Ambiguous(super::INVALID))?,
                revision,
            }))
        }
        b"412\n" if revision.is_some() => Err(Ambiguous(STALE)),
        b"401\n" | b"403\n" => Err(Rejected(
            "Access denied. Check the camera login and Digest support.",
        )),
        b"404\n" | b"405\n" | b"501\n" => Ok(None),
        // A redirect can describe where to look after a successful write.
        // Never follow it or infer whether a PUT committed from it.
        [b'3', _, _, b'\n'] => Err(Ambiguous(
            "The camera requested a redirect. Survey stopped.",
        )),
        _ => Err(Ambiguous("The camera web service rejected the request.")),
    }
}
