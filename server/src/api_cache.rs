//! The replica's micro-cache for the customer door (gapclose/design/A11-app-apis.md 2.11, R17; API-6): only a visitor's
//! answer to a `GET` of a query that declares `cache`, with no customer token and no handle, after `admits` and the
//! visitor's rights said yes; keyed on everything the answer depends on (the workspace, its schema version, the key, the
//! visitor's rights as they stand, the envelope version, the operation and its version, the canonical input), so an answer
//! is never served to a caller other than the one whose rights produced it. Fresh for the declared `cache` (60 s at most);
//! served stale for 300 s more only while the database errors. At most 256 KiB an entry and 64 MiB in all.

use bytes::Bytes;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// The longest an answer is fresh here, whatever the operation declares.
const MAX_FRESH: u64 = 60;
/// How long past fresh an answer is served while the database errors (`stale-if-error=300`).
pub const STALE_SECS: u64 = 300;
const ENTRY_BYTES: usize = 256 * 1024;
const TOTAL_BYTES: usize = 64 * 1024 * 1024;

/// A cached answer.
#[derive(Clone)]
pub struct Entry {
    pub body: Bytes,
    pub etag: String,
    pub max_age: u16,
    at: Instant,
}

impl Entry {
    fn fresh_for(&self) -> Duration {
        Duration::from_secs(u64::from(self.max_age).min(MAX_FRESH))
    }
}

#[derive(Default)]
pub struct MicroCache {
    entries: Mutex<(HashMap<String, Entry>, usize)>,
}

/// Whether an answer may be cached at all (R17): a visitor's (no customer token), with no handle, to a `GET` of a query
/// that declares `cache`. A customer's, a handle's, a change, anything without `cache`: never.
pub fn cacheable(customer: bool, handles: bool, get: bool, cache: Option<u16>) -> bool {
    !customer && !handles && get && cache.is_some()
}

/// The cache's key (R17): `{tenant}|{schema version}|{key id}|{Ferrum-Version}|{capability}|{version and the visitor's
/// rights}|{canonical query}`.
pub fn key(tenant: Uuid, schema_version: i64, key_id: Uuid, envelope: &str, capability: &str, rights: &str, query: &str) -> String {
    format!("{tenant}|{schema_version}|{key_id}|{envelope}|{capability}|{rights}|{query}")
}

/// An answer's `ETag`: the first 16 bytes of the SHA-256 of its body, in hex, quoted.
pub fn etag(body: &[u8]) -> String {
    format!("\"{}\"", hex::encode(&Sha256::digest(body)[..16]))
}

impl MicroCache {
    /// The fresh answer under `k`.
    pub fn fresh(&self, k: &str) -> Option<Entry> {
        let e = self.entries.lock().unwrap_or_else(|e| e.into_inner()).0.get(k).cloned()?;
        (e.at.elapsed() < e.fresh_for()).then_some(e)
    }

    /// The answer under `k` while it may still be served stale (the database erring).
    pub fn stale(&self, k: &str) -> Option<Entry> {
        let e = self.entries.lock().unwrap_or_else(|e| e.into_inner()).0.get(k).cloned()?;
        (e.at.elapsed() < e.fresh_for() + Duration::from_secs(STALE_SECS)).then_some(e)
    }

    /// Keeps `body` under `k` for `max_age` seconds (an entry past 256 KiB is not kept; past 64 MiB the cache starts again).
    pub fn put(&self, k: String, body: Bytes, max_age: u16) -> Entry {
        let e = Entry { etag: etag(&body), body, max_age, at: Instant::now() };
        if e.body.len() > ENTRY_BYTES {
            return e;
        }
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let (map, bytes) = &mut *guard;
        if *bytes + e.body.len() > TOTAL_BYTES {
            map.clear();
            *bytes = 0;
        }
        *bytes += e.body.len();
        if let Some(old) = map.insert(k, e.clone()) {
            *bytes = bytes.saturating_sub(old.body.len());
        }
        e
    }
}

impl MicroCache {
    /// How many answers are kept.
    pub fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).0.len()
    }

    /// Whether none is.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Every answer made `by` older (the suites' clock: past fresh, past stale).
    #[doc(hidden)]
    pub fn backdate(&self, by: Duration) {
        for e in self.entries.lock().unwrap_or_else(|e| e.into_inner()).0.values_mut() {
            e.at = e.at.checked_sub(by).unwrap_or(e.at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_visitors_declared_get_is_cacheable_and_keys_name_the_key() {
        assert!(cacheable(false, false, true, Some(60)));
        for (c, h, g, s) in [(true, false, true, Some(60)), (false, true, true, Some(60)), (false, false, false, Some(60)), (false, false, true, None)] {
            assert!(!cacheable(c, h, g, s));
        }
        let t = Uuid::nil();
        assert_ne!(key(t, 1, Uuid::from_u128(1), "v", "c", "r", "q"), key(t, 1, Uuid::from_u128(2), "v", "c", "r", "q"));
        assert_eq!(etag(b"x").len(), 34);
    }
}
