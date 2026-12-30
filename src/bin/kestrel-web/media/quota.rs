use axum::http::StatusCode;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

// A slow client must leave room for another account to seek and download.
// Never key the map by client input. Refresh only from verified accounts.
pub(super) const QUOTA_SIZE: usize = 4;
pub(crate) struct Quota {
    pub(super) shared: Arc<Semaphore>,
    pub(super) accounts: HashMap<String, Arc<Semaphore>>,
    enabled: HashSet<String>,
}

pub(crate) struct Lease {
    _shared: OwnedSemaphorePermit,
    _account: OwnedSemaphorePermit,
    pub(crate) terminal: Option<crate::access::TerminalGrant>,
}

impl Default for Quota {
    fn default() -> Self {
        Self::new(std::iter::empty())
    }
}

impl Quota {
    pub(crate) fn new<'a>(names: impl ExactSizeIterator<Item = &'a String>) -> Self {
        let mut quota = Self {
            shared: Arc::new(Semaphore::new(QUOTA_SIZE)),
            accounts: HashMap::new(),
            enabled: HashSet::new(),
        };
        quota.update(names);
        quota
    }

    pub(crate) fn update<'a>(&mut self, names: impl Iterator<Item = &'a String>) {
        self.enabled = names.cloned().collect();
        // Keep revoked names only while a worker or download still owns a
        // slot. Reissuing a name cannot reset its share of ongoing work.
        self.accounts.retain(|name, slots| {
            self.enabled.contains(name) || slots.available_permits() < QUOTA_SIZE
        });
        for name in &self.enabled {
            self.accounts
                .entry(name.clone())
                .or_insert_with(|| Arc::new(Semaphore::new(QUOTA_SIZE)));
        }
    }

    pub(crate) fn acquire(&self, name: &str) -> Result<Lease, StatusCode> {
        if !self.enabled.contains(name) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let slots = &self.accounts[name];
        // Require half the slots to remain free when sharing. Reserve them
        // atomically, then release the excess. Existing transfers can drain.
        let spare = if self.enabled.len() == 1 {
            0
        } else {
            QUOTA_SIZE / 2
        };
        let mut held = slots
            .clone()
            .try_acquire_many_owned((spare + 1) as u32)
            .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
        Ok(Lease {
            terminal: None,
            _account: held.split(1).ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
            _shared: self
                .shared
                .clone()
                .try_acquire_owned()
                .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_account_cannot_exhaust_a_shared_server() {
        let slots = Quota::new(["first".into(), "second".into(), "third".into()].iter());
        let one = slots.acquire("first").unwrap();
        let _two = slots.acquire("first").unwrap();
        assert!(matches!(
            slots.acquire("first"),
            Err(StatusCode::TOO_MANY_REQUESTS)
        ));
        let _three = slots.acquire("second").unwrap();
        let _four = slots.acquire("second").unwrap();
        assert!(matches!(
            slots.acquire("third"),
            Err(StatusCode::TOO_MANY_REQUESTS)
        ));
        assert!(matches!(
            slots.acquire("unknown"),
            Err(StatusCode::UNAUTHORIZED)
        ));
        drop(one);
        let _next = slots.acquire("third").unwrap();
        assert_eq!(slots.shared.available_permits(), 0);
        assert_eq!(slots.accounts["third"].available_permits(), QUOTA_SIZE - 1);
    }

    #[test]
    fn refreshed_limits_count_in_flight_work_across_deletion_and_reissue() {
        let names = ["reader".to_owned(), "other".to_owned()];
        let mut slots = Quota::new(names[..1].iter());
        let mut old = (0..QUOTA_SIZE)
            .map(|_| slots.acquire("reader").unwrap())
            .collect::<Vec<_>>();
        slots.update(names.iter());
        old.pop();
        assert!(slots.acquire("reader").is_err());
        let other = slots.acquire("other").unwrap();
        slots.update(names[1..].iter());
        old.pop();
        assert!(matches!(
            slots.acquire("reader"),
            Err(StatusCode::UNAUTHORIZED)
        ));
        slots.update(names.iter());
        assert!(matches!(
            slots.acquire("reader"),
            Err(StatusCode::TOO_MANY_REQUESTS)
        ));
        old.pop();
        assert!(slots.acquire("reader").is_ok());
        drop(other);
        slots.update(names[..1].iter());
        assert!(!slots.accounts.contains_key("other"));
        let _second = slots.acquire("reader").unwrap();
        let _third = slots.acquire("reader").unwrap();
        let _fourth = slots.acquire("reader").unwrap();
        assert!(slots.acquire("reader").is_err());
    }
}
