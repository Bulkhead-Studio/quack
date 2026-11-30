// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! One paired phone approval window for an exact voice request.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::sync::watch;

const MAX_LABEL_BYTES: usize = 128;

#[derive(Default)]
pub(crate) struct Grants {
    current: Mutex<Option<Grant>>,
}

struct Grant {
    owner: String,
    nonce: String,
    expires: Instant,
    result: watch::Sender<Option<bool>>,
}

impl Grant {
    fn revoke(&self) {
        self.result.send_replace(Some(false));
    }

    fn pending(&self) -> bool {
        if Instant::now() >= self.expires {
            self.revoke();
            return false;
        }
        self.result.borrow().is_none()
    }
}

impl Grants {
    pub(crate) fn offer(
        &self,
        owner: &str,
        nonce: &str,
        ttl: Duration,
    ) -> watch::Receiver<Option<bool>> {
        if !valid_label(owner) || !valid_label(nonce) {
            return watch::channel(Some(false)).1;
        }

        let mut current = self.current.lock().unwrap();
        if let Some(grant) = current.as_ref().filter(|grant| grant.nonce == nonce) {
            if grant.owner != owner {
                return watch::channel(Some(false)).1;
            }
            // Observe expiry before subscribing. The original deadline and
            // terminal result also apply to all subsequent calls for this nonce.
            grant.pending();
            return grant.result.subscribe();
        }
        let now = Instant::now();
        let Some(expires) = now.checked_add(ttl).filter(|end| *end > now) else {
            return watch::channel(Some(false)).1;
        };
        if let Some(grant) = current.take() {
            grant.revoke();
        }

        let (result, receiver) = watch::channel(None);
        *current = Some(Grant {
            owner: owner.to_owned(),
            nonce: nonce.to_owned(),
            expires,
            result,
        });
        receiver
    }

    pub(crate) fn pending(&self, owner: &str) -> Option<String> {
        let current = self.current.lock().unwrap();
        let grant = current.as_ref()?;
        (grant.owner == owner && grant.pending()).then(|| grant.nonce.clone())
    }

    /// The paired caller must present the exact request nonce. Only the first
    /// decision within the original window resolves the offer.
    pub(crate) fn decide(&self, owner: &str, nonce: &str, allow: bool) -> bool {
        let current = self.current.lock().unwrap();
        let Some(grant) = current.as_ref() else {
            return false;
        };
        if grant.owner != owner || grant.nonce != nonce || !grant.pending() {
            return false;
        }
        grant.result.send_replace(Some(allow));
        true
    }

    pub(crate) fn cancel(&self, nonce: &str) {
        let current = self.current.lock().unwrap();
        if let Some(grant) = current.as_ref().filter(|grant| grant.nonce == nonce) {
            grant.revoke();
        }
    }

    pub(crate) fn approved(&self, owner: &str, nonce: &str) -> bool {
        self.current.lock().unwrap().as_ref().is_some_and(|grant| {
            grant.owner == owner
                && grant.nonce == nonce
                && Instant::now() < grant.expires
                && *grant.result.borrow() == Some(true)
        })
    }

    pub(crate) fn approved_owner(&self, nonce: &str) -> Option<String> {
        self.current
            .lock()
            .unwrap()
            .as_ref()
            .filter(|grant| {
                grant.nonce == nonce
                    && Instant::now() < grant.expires
                    && *grant.result.borrow() == Some(true)
            })
            .map(|grant| grant.owner.clone())
    }

    pub(crate) fn forget_owner(&self, owner: &str) {
        if let Some(grant) = self
            .current
            .lock()
            .unwrap()
            .as_ref()
            .filter(|g| g.owner == owner)
        {
            grant.revoke();
        }
    }

    pub(crate) fn clear(&self) {
        // Keep the terminal denial until another request replaces it, so a
        // repeated offer from the revoked request cannot start a fresh window.
        if let Some(grant) = self.current.lock().unwrap().as_ref() {
            grant.revoke();
        }
    }
}

fn valid_label(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_LABEL_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Duration = Duration::from_secs(20);

    #[test]
    fn decisions_require_exact_phone_and_request_and_are_one_shot() {
        let grants = Grants::default();
        let pending = grants.offer("paired-a", "request-1", WINDOW);
        assert_eq!(grants.pending("paired-b"), None);
        assert_eq!(grants.pending("paired-a").as_deref(), Some("request-1"));
        assert!(!grants.decide("paired-b", "request-1", true));
        assert!(!grants.decide("paired-a", "old-request", true));
        assert_eq!(*pending.borrow(), None);

        assert!(grants.decide("paired-a", "request-1", false));
        assert_eq!(*pending.borrow(), Some(false));
        assert!(!grants.decide("paired-a", "request-1", true));
        assert_eq!(grants.pending("paired-a"), None);
        assert_eq!(
            *grants.offer("paired-a", "request-1", WINDOW).borrow(),
            Some(false)
        );
    }

    #[test]
    fn repeated_offers_join_without_extending_the_deadline() {
        let grants = Grants::default();
        let original = grants.offer("paired-a", "request-1", WINDOW);
        let expires = grants.current.lock().unwrap().as_ref().unwrap().expires;
        let joined = grants.offer("paired-a", "request-1", WINDOW * 2);
        assert_eq!(
            grants.current.lock().unwrap().as_ref().unwrap().expires,
            expires
        );
        assert_eq!(
            *grants.offer("paired-b", "request-1", WINDOW).borrow(),
            Some(false)
        );
        assert!(grants.decide("paired-a", "request-1", true));
        assert_eq!(*original.borrow(), Some(true));
        assert_eq!(*joined.borrow(), Some(true));
        assert_eq!(
            *grants.offer("paired-a", "request-1", WINDOW).borrow(),
            Some(true)
        );
    }

    #[test]
    fn expired_approval_cannot_be_decided_or_reopened() {
        let grants = Grants::default();
        let original = grants.offer("paired-a", "request-1", WINDOW);
        grants.current.lock().unwrap().as_mut().unwrap().expires = Instant::now();

        assert!(!grants.decide("paired-a", "request-1", true));
        assert_eq!(*original.borrow(), Some(false));
        assert_eq!(grants.pending("paired-a"), None);
        assert_eq!(
            *grants.offer("paired-a", "request-1", WINDOW).borrow(),
            Some(false)
        );
    }

    #[test]
    fn replacement_cancel_and_clear_revoke_exact_waiters() {
        let grants = Grants::default();
        let first = grants.offer("paired-a", "request-1", WINDOW);
        let second = grants.offer("paired-b", "request-2", WINDOW);
        assert_eq!(*first.borrow(), Some(false));
        assert!(!grants.decide("paired-a", "request-1", true));
        grants.cancel("request-1");
        assert_eq!(*second.borrow(), None);
        assert!(grants.decide("paired-b", "request-2", true));
        assert_eq!(*second.borrow(), Some(true));
        grants.cancel("request-2");
        assert_eq!(*second.borrow(), Some(false));

        let third = grants.offer("paired-a", "request-3", WINDOW);
        grants.clear();
        assert_eq!(*third.borrow(), Some(false));
        assert!(!grants.decide("paired-a", "request-3", true));
        assert_eq!(grants.pending("paired-a"), None);
    }

    #[test]
    fn invalid_labels_and_windows_cannot_replace_valid_offers() {
        let grants = Grants::default();
        let original = grants.offer("paired-a", "request-1", WINDOW);
        for (owner, nonce, ttl) in [
            ("", "request-2", WINDOW),
            ("paired-b", "", WINDOW),
            ("paired-b", "request-2", Duration::ZERO),
            ("paired-b", "request-2", Duration::MAX),
        ] {
            assert_eq!(*grants.offer(owner, nonce, ttl).borrow(), Some(false));
        }
        assert_eq!(*original.borrow(), None);
    }
}
