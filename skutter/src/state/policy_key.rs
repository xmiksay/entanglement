//! The session-policy fingerprint key (#1045): one random secret, created
//! once in the managed-state dir (`<state dir>/policy-key`, relocated by
//! `ENTANGLEMENT_STATE_DIR`) and handed to the engine, so the
//! `PolicyChanged` fingerprints a log records stay comparable across
//! restarts — a cold resume then reports a change only when the policy
//! really changed.
//!
//! It keys an HMAC over the MCP config (headers, tokens included), so it is a
//! secret: written `0o600` by [`atomic_write`], created under the same
//! advisory lock the other managed files use (two `skutter` instances
//! starting at once agree on one key). The file is 64 hex characters; a
//! missing or malformed one is replaced with a fresh key. Any failure only
//! warns: the engine then keys with a per-process random key.

use std::path::Path;

use anyhow::{Context, Result};

use crate::config::atomic::atomic_write;
use crate::config::lock::with_locked_file;

/// The key at `path`, created there first when absent or unreadable as one.
/// `None` when there is no state dir or the file cannot be written.
pub fn load_or_create(path: Option<&Path>) -> Option<Vec<u8>> {
    let path = path?;
    match with_locked_file(path, || read_or_create(path)) {
        Ok(key) => Some(key),
        Err(e) => {
            tracing::warn!(
                "policy fingerprint key unavailable ({e:#}); fingerprints compare only within this run"
            );
            None
        }
    }
}

fn read_or_create(path: &Path) -> Result<Vec<u8>> {
    if let Some(key) = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| decode(s.trim()))
    {
        return Ok(key);
    }
    let key = entanglement_runtime::session_policy::random_key().to_vec();
    atomic_write(path, &format!("{}\n", encode(&key)))
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(key)
}

fn encode(key: &[u8]) -> String {
    key.iter().map(|b| format!("{b:02x}")).collect()
}

fn decode(hex: &str) -> Option<Vec<u8>> {
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_created_once_private_and_then_reused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy-key");
        let first = load_or_create(Some(&path)).expect("created");
        assert_eq!(first.len(), 32);
        assert_eq!(load_or_create(Some(&path)), Some(first.clone()), "reused");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::write(&path, "not a key").unwrap();
        let fresh = load_or_create(Some(&path)).expect("replaced");
        assert_ne!(fresh, first);
        assert_eq!(load_or_create(None), None);
    }
}
