//! Curl handles Digest and TLS, with no ambient config, proxies or redirects.
//! Pass both URL and login over stdin so process listings do not expose them.
use super::Result;
use std::{
    io::{Read, Write},
    process::{Command, Stdio},
};

pub(super) const FAILED: &str = "Camera did not respond. Check its connection and web service.";
const MAX_XML: usize = 64 * 1024;
const MAX_TAG: usize = 256;
const MAX_OUTPUT: usize = MAX_XML + MAX_TAG + 5; // two separators, ETag and three-digit status
pub(super) const STALE: &str = "The camera rejected a stale revision. Reload before editing.";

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
    Ok(request(url, user, password, None, None)?.map(|r| r.text))
}

pub(super) fn page(url: &str, user: &str, password: &str) -> Result<Response> {
    request(url, user, password, None, None)?.ok_or(FAILED)
}

pub(super) fn put(
    url: &str,
    user: &str,
    password: &str,
    body: &str,
    revision: Option<&str>,
    mode: WriteMode,
) -> Result<()> {
    mode.validate(url)?;
    if user.is_empty()
        || password.is_empty()
        || body.len() > MAX_XML
        || !body
            .trim_start_matches('\u{feff}')
            .trim_start()
            .starts_with('<')
        || body.contains('\0')
    {
        return Err(super::INVALID);
    }
    let reply = request(url, user, password, Some(body), revision)?
        .ok_or(FAILED)?
        .text;
    if !reply.trim().is_empty() {
        let status = super::xml(&reply, "ResponseStatus")?;
        if super::number(status.root_element(), "statusCode")? != 1 {
            return Err("The camera rejected these changes.");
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
) -> Result<Option<Response>> {
    let mut config = settings(url, user, password)?;
    if let Some(xml) = body {
        if let Some(header) = revision {
            let tag = strong_tag(header).ok_or(super::INVALID)?;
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
            "\n%header{etag}\n%{http_code}",
            "--config",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "Install curl to read camera details.")?;
    let mut response = Vec::new();
    let mut transfer = || -> Option<()> {
        curl.stdin.take()?.write_all(config.as_bytes()).ok()?;
        curl.stdout
            .take()?
            .take(MAX_OUTPUT as u64 + 1)
            .read_to_end(&mut response)
            .ok()?;
        (response.len() <= MAX_OUTPUT).then_some(())
    };
    if transfer().is_none() {
        let _ = curl.kill();
        let _ = curl.wait();
        return Err(FAILED);
    }
    if !curl.wait().map_err(|_| FAILED)?.success() {
        return Err(FAILED);
    }
    let suffix = response.len().checked_sub(4).ok_or(FAILED)?;
    match &response[suffix..] {
        b"\n204" | b"\n200" => {
            let end = response[..suffix]
                .iter()
                .rposition(|&b| b == b'\n')
                .ok_or(FAILED)?;
            if end > MAX_XML || (&response[suffix..] == b"\n204" && (body.is_none() || end != 0)) {
                return Err(FAILED);
            }
            let revision = std::str::from_utf8(&response[end + 1..suffix])
                .ok()
                .filter(|tag| strong_tag(tag).is_some())
                .map(str::to_owned);
            response.truncate(end);
            Ok(Some(Response {
                text: String::from_utf8(response).map_err(|_| super::INVALID)?,
                revision,
            }))
        }
        b"\n412" if revision.is_some() => Err(STALE),
        b"\n401" | b"\n403" => Err("Access denied. Check the camera login and Digest support."),
        b"\n404" | b"\n405" | b"\n501" => Ok(None),
        [b'\n', b'3', _, _] => Err("The camera requested a redirect. Survey stopped."),
        _ => Err(FAILED),
    }
}
