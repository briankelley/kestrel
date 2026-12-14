//! Curl handles Digest and TLS, with no ambient config, proxies or redirects.
//! Pass both URL and login over stdin so process listings do not expose them.
use super::Result;
use std::{
    io::{Read, Write},
    process::{Command, Stdio},
};

const FAILED: &str = "Camera did not respond. Check its connection and web service.";
const MAX_XML: usize = 64 * 1024;
const MAX_OUTPUT: usize = MAX_XML + 4; // newline and three-digit status code

fn settings(url: &str, user: &str, password: &str) -> Result<String> {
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
    request(url, user, password, None)
}

pub(super) fn put(url: &str, user: &str, password: &str, body: &str) -> Result<()> {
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
    let reply = request(url, user, password, Some(body))?.ok_or(FAILED)?;
    if !reply.trim().is_empty() {
        let status = super::xml(&reply, "ResponseStatus")?;
        if super::number(status.root_element(), "statusCode")? != 1 {
            return Err("The camera rejected these changes.");
        }
    }
    Ok(())
}

fn request(url: &str, user: &str, password: &str, body: Option<&str>) -> Result<Option<String>> {
    let mut config = settings(url, user, password)?;
    if let Some(xml) = body {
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
            "=http,https",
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
        b"\n204" if body.is_some() && suffix == 0 => Ok(Some(String::new())),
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
