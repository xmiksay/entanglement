//! A warning repeated on every launch or listing says nothing new: a left-out
//! script library, a skipped script binding, a library that does not compile
//! (#1020). [`first`] says whether a key is new, so each is logged once per
//! process. Bounded: past [`CAP`] keys the set starts over — a key may then
//! log once more, memory never grows.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock, PoisonError};

/// Keys remembered at most.
const CAP: usize = 1024;

fn seen() -> &'static Mutex<HashSet<String>> {
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SEEN.get_or_init(Mutex::default)
}

/// Whether `key` is seen for the first time (since the set last started
/// over) — the caller logs only then.
pub(crate) fn first(key: &str) -> bool {
    // A poisoned set is still a set of strings.
    let mut seen = seen().lock().unwrap_or_else(PoisonError::into_inner);
    if seen.contains(key) {
        return false;
    }
    if seen.len() >= CAP {
        seen.clear();
    }
    seen.insert(key.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_first_once_and_the_set_stays_bounded() {
        let key = "log_once-test-key";
        assert!(first(key));
        assert!(!first(key));
        for i in 0..CAP + 5 {
            first(&format!("log_once-test-{i}"));
        }
        assert!(seen().lock().unwrap().len() <= CAP);
    }
}
