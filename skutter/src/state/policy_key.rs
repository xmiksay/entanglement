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
//! starting at once agree on one key). The file is 64 hex characters; only a
//! missing (`NotFound`) or malformed one is replaced with a fresh key — a
//! file that exists but cannot be read (`EACCES`, `EIO`, …) is never
//! overwritten, since replacing a key that is merely unreadable for now
//! would silently make every recorded fingerprint incomparable. An existing
//! key file readable by others is tightened back to `0o600` with a warning.
//! Any failure warns and leaves the file alone: the engine then keys with a
//! per-process random key.

use std::path::Path;

use anyhow::{Context, Result};

use crate::config::atomic::atomic_write;
use crate::config::lock::with_locked_file;

/// The key at `path`, created there first when absent or malformed.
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
    match std::fs::read(path) {
        Ok(bytes) => {
            if let Some(key) = std::str::from_utf8(&bytes)
                .ok()
                .and_then(|s| decode(s.trim()))
            {
                tighten(path)?;
                return Ok(key);
            }
            tracing::warn!(
                "policy fingerprint key {} is malformed; replacing it",
                path.display()
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| format!("reading {} (left as is)", path.display()))
        }
    }
    let key = entanglement_runtime::session_policy::random_key().to_vec();
    atomic_write(path, &format!("{}\n", encode(&key)))
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(key)
}

/// Put an existing key file readable or writable by others back to
/// `0o600` — a secret left wider (a copy, a restore, a hand edit) is warned
/// about and fixed, never silently kept.
#[cfg(unix)]
fn tighten(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)
        .with_context(|| format!("reading the mode of {}", path.display()))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        tracing::warn!(
            "policy fingerprint key {} was mode {:o}; tightening it to 600",
            path.display(),
            mode & 0o777
        );
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("tightening {}", path.display()))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn tighten(_: &Path) -> Result<()> {
    Ok(())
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

    /// Only a missing file may be created: one that exists but cannot be
    /// read (here a directory, `EISDIR` — any non-`NotFound` error) fails
    /// and is left alone, never replaced by a fresh key.
    #[test]
    fn an_unreadable_key_is_never_regenerated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy-key");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("inside"), "kept").unwrap();
        let err = read_or_create(&path).unwrap_err();
        assert!(format!("{err:#}").contains("left as is"), "{err:#}");
        assert_eq!(load_or_create(Some(&path)), None);
        assert!(path.is_dir(), "not replaced");
        assert_eq!(
            std::fs::read_to_string(path.join("inside")).unwrap(),
            "kept"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_wider_key_file_is_tightened_and_kept() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy-key");
        let key = load_or_create(Some(&path)).expect("created");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(load_or_create(Some(&path)), Some(key), "the same key");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
