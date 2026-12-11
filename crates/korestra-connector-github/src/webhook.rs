// SPDX-License-Identifier: Apache-2.0
//! Webhook delivery de-duplication.
//!
//! GitHub redelivers webhooks (at-least-once). Every delivery carries a unique
//! `X-GitHub-Delivery` id; processing the same id twice must be idempotent and
//! must not append duplicate work. This module provides the deterministic
//! dedupe key and an in-process guard (a durable store is the job
//! milestone).

use std::collections::HashSet;
use std::sync::Mutex;

use sha2::{Digest, Sha256};

/// Stable dedupe key for a delivery. Used as an idempotency key downstream.
pub fn delivery_dedupe_key(delivery_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"github-delivery\x1f");
    hasher.update(delivery_id.as_bytes());
    hex::encode(hasher.finalize())
}

/// First-seen-wins guard. `record` returns `true` exactly once per key.
#[derive(Debug, Default)]
pub struct DedupeSet {
    seen: Mutex<HashSet<String>>,
}

impl DedupeSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if this key is new (process it), `false` if it is a
    /// duplicate delivery (skip it).
    pub fn record(&self, key: &str) -> bool {
        let mut seen = self.seen.lock().unwrap();
        seen.insert(key.to_string())
    }

    pub fn len(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_delivery_is_skipped_exactly_once() {
        let set = DedupeSet::new();
        let key = delivery_dedupe_key("d-123");
        assert!(set.record(&key), "first delivery processes");
        assert!(!set.record(&key), "redelivery is skipped");
        assert!(!set.record(&key), "still skipped on further redelivery");
        assert_eq!(set.len(), 1);

        // A different delivery id is independent.
        assert!(set.record(&delivery_dedupe_key("d-124")));
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn dedupe_key_is_stable_and_distinct() {
        assert_eq!(delivery_dedupe_key("a"), delivery_dedupe_key("a"));
        assert_ne!(delivery_dedupe_key("a"), delivery_dedupe_key("b"));
        assert_eq!(delivery_dedupe_key("a").len(), 64);
    }
}
