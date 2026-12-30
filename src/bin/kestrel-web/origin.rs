//! A loopback cookie is shared with other ports. Require an independent
//! same-origin proof for API calls. Native video elements cannot add a
//! header, so the two media routes require an unguessable handle from
//! this session's catalog in addition to its cookie.
use super::{StatusCode, WebResult};
use axum::http::{header, HeaderMap, HeaderName};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

pub(super) const PROOF: HeaderName = HeaderName::from_static("x-kestrel-session");

pub(super) struct Binding {
    name: String,
    secret: [u8; 32],
}

impl Binding {
    pub fn new(port: u16) -> anyhow::Result<Self> {
        let mut secret = [0; 32];
        getrandom::fill(&mut secret).map_err(|_| anyhow::anyhow!("Cannot start session checks"))?;
        Ok(Self {
            name: format!("kestrel_session_{port}="),
            secret,
        })
    }

    fn proof(&self, id: &str) -> String {
        let mut hash = Sha256::new();
        hash.update(b"kestrel-origin-v1\0");
        hash.update(id.as_bytes());
        hash.update(self.secret);
        format!("{:x}", hash.finalize())
    }

    pub fn cookie(&self, value: &str) -> WebResult<String> {
        let suffix = value
            .strip_prefix("kestrel_session=")
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(format!("{}{suffix}", self.name))
    }

    pub fn issued(&self, value: &str) -> WebResult<[(HeaderName, String); 2]> {
        let cookie = self.cookie(value)?;
        let id = self
            .read(&cookie)
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
        let proof = self.proof(id);
        Ok([(header::SET_COOKIE, cookie), (PROOF, proof)])
    }

    fn read<'a>(&self, cookies: &'a str) -> Option<&'a str> {
        let mut matches = cookies
            .split(';')
            .filter_map(|s| s.trim().strip_prefix(&self.name));
        let id = matches.next()?;
        (matches.next().is_none() && id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            .then_some(id)
    }

    /// Normalize only the selected cookie for the account layer. Never
    /// forward another port's credentials, or accept a legacy cookie.
    pub fn session(&self, headers: &HeaderMap, clip: bool) -> WebResult<HeaderMap> {
        let mut cookies = headers.get_all(header::COOKIE).iter();
        let id = cookies
            .next()
            .and_then(|v| v.to_str().ok())
            .and_then(|v| self.read(v))
            .filter(|_| cookies.next().is_none())
            .ok_or(StatusCode::UNAUTHORIZED)?;
        if !clip {
            let supplied = headers.get(PROOF).ok_or(StatusCode::UNAUTHORIZED)?;
            if !bool::from(self.proof(id).as_bytes().ct_eq(supplied.as_bytes())) {
                return Err(StatusCode::UNAUTHORIZED);
            }
        }
        let mut normalized = HeaderMap::new();
        let cookie = format!("kestrel_session={id}")
            .parse()
            .map_err(|_| StatusCode::UNAUTHORIZED)?;
        normalized.insert(header::COOKIE, cookie);
        Ok(normalized)
    }
}
