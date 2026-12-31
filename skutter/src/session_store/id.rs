//! A session id as a path component (#1106): every id the store turns into a
//! file or directory name is checked here first.

use anyhow::{bail, Result};
use entanglement_core::SessionId;

/// `id` as a single, inert path component, or an error naming why it is not
/// one.
///
/// Ids reach the store from the command line (`--session`, `--resume`,
/// `inspect session`) and from the wire (`ReplayFrom`), so a separator or a
/// `.`/`..` would let a caller read or write outside the store
/// (`--session ../x`). NUL is refused because the OS would cut the name there.
/// An empty id would name the store directory itself.
pub fn path_component(id: &SessionId) -> Result<&str> {
    let s = id.0.as_str();
    if s.is_empty() || s == "." || s == ".." {
        bail!("invalid session id `{s}`: not usable as a file name");
    }
    if let Some(c) = s.chars().find(|c| matches!(c, '/' | '\\' | '\0')) {
        bail!(
            "invalid session id `{}`: it contains {:?}, which a session id may not",
            s.escape_debug(),
            c
        );
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_and_tenant_ids_pass() {
        for ok in ["s-1a2b", "acme:s-1a2b", "my session", "a.b", "..a", "a.."] {
            assert_eq!(path_component(&SessionId::new(ok)).unwrap(), ok);
        }
    }

    #[test]
    fn separators_dots_nul_and_empty_are_refused() {
        for bad in [
            "", ".", "..", "../x", "a/b", "/abs", "a\\b", "..\\x", "a\0b",
        ] {
            assert!(
                path_component(&SessionId::new(bad)).is_err(),
                "{bad:?} must be refused"
            );
        }
    }
}
