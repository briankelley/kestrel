//! Curl handles Digest and TLS, with no ambient config, proxies or redirects.
//! Pass both URL and login over stdin so process listings do not expose them.
use super::Result;
use std::{
    io::{Read, Write},
    process::{Command, Stdio},
};

const FAILED: &str = "Survey failed. Check camera HTTPS and certificate trust, or import a survey.";
const MAX_XML: usize = 64 * 1024;
const MAX_OUTPUT: usize = MAX_XML + 4; // newline and three-digit status code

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
    if !url.starts_with("https://") {
        return Err("Camera surveys require verified HTTPS.");
    }
    request(settings(url, user, password)?, "=https")
}

// Exercise the Digest challenge with a local HTTP fixture and no real login.
// The installed survey client accepts only HTTPS.
#[cfg(test)]
pub(super) fn loopback(url: &str, user: &str, password: &str) -> Result<Option<String>> {
    assert!(url.starts_with("http://127.0.0.1:"));
    request(settings(url, user, password)?, "=http")
}

fn request(config: String, protocol: &str) -> Result<Option<String>> {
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
            protocol,
            "--connect-timeout",
            "2",
            "--max-time",
            "4",
            "--max-filesize",
            &MAX_XML.to_string(),
            "--write-out",
            "\n%{http_code}",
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
        b"\n200" => {
            response.truncate(suffix);
            String::from_utf8(response)
                .map(Some)
                .map_err(|_| super::INVALID)
        }
        b"\n401" | b"\n403" => Err("Access denied. Check the camera login and Digest support."),
        b"\n404" | b"\n405" | b"\n501" => Ok(None),
        [b'\n', b'3', _, _] => Err("The camera requested a redirect. Survey stopped."),
        _ => Err(FAILED),
    }
}
