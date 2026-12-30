//! The executor's parse cache (#1020): checked library sources keyed by
//! the SHA-256 of their text, so many tenants (or sessions) sharing one
//! source check it once — a refused source included, so its warning is
//! logged once, not at every launch. Bounded: past [`CAP`] entries the
//! least recently used one goes.
//!
//! What is cached is the check, not Rune's compile: Rune links no units
//! together, so a library is compiled with each run that calls it, against
//! that run's own context (its connected MCP servers, its bindings).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use sha2::{Digest, Sha256};

use super::parse::{parse, Parsed};

/// Entries kept at most.
pub(super) const CAP: usize = 256;

type Checked = Result<Arc<Parsed>, String>;

/// A source's cache key: the SHA-256 of its text.
pub(super) type Key = [u8; 32];

/// `source`'s [`Key`].
pub(super) fn key(source: &str) -> Key {
    Sha256::digest(source.as_bytes()).into()
}

#[derive(Default)]
pub(super) struct Cache {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// hash → (last use, the check's outcome)
    map: HashMap<Key, (u64, Checked)>,
    tick: u64,
    /// How many sources were actually checked — the tests' probe.
    parses: u64,
}

impl Cache {
    /// `source` (whose [`key`] is `key`) checked, and whether this call
    /// did the check (`true` on a miss — the caller logs a refusal only
    /// then).
    pub(super) fn get(&self, key: &Key, source: &str) -> (Checked, bool) {
        let key = *key;
        {
            let mut inner = self.lock();
            inner.tick += 1;
            let tick = inner.tick;
            if let Some((used, checked)) = inner.map.get_mut(&key) {
                *used = tick;
                return (checked.clone(), false);
            }
        }
        // Outside the lock: a check of a large source must not hold up
        // every other launch. Two racing misses both check; one wins.
        let checked = parse(source).map(Arc::new);
        let mut inner = self.lock();
        inner.parses += 1;
        if inner.map.len() >= CAP {
            if let Some(oldest) = inner
                .map
                .iter()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(k, _)| *k)
            {
                inner.map.remove(&oldest);
            }
        }
        let tick = inner.tick;
        inner.map.insert(key, (tick, checked.clone()));
        (checked, true)
    }

    #[cfg(test)]
    pub(super) fn parses(&self) -> u64 {
        self.lock().parses
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.lock().map.len()
    }

    /// Every write replaces whole entries, so a poisoned lock still holds
    /// a consistent map.
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Cache {
        fn of(&self, source: &str) -> (Checked, bool) {
            self.get(&key(source), source)
        }
    }

    #[test]
    fn one_source_is_checked_once_and_the_cache_stays_bounded() {
        let cache = Cache::default();
        let (first, fresh) = cache.of("pub fn f() { 1 }");
        assert!(first.is_ok() && fresh);
        let (again, fresh) = cache.of("pub fn f() { 1 }");
        assert!(!fresh);
        assert!(Arc::ptr_eq(&first.unwrap(), &again.unwrap()));
        // A refusal is cached too: reported once.
        assert!(cache.of("let x = 1;").1);
        assert!(!cache.of("let x = 1;").1);
        assert_eq!(cache.parses(), 2);
        for i in 0..CAP + 10 {
            let _ = cache.of(&format!("pub fn f{i}() {{ 1 }}"));
        }
        assert_eq!(cache.len(), CAP);
    }
}
