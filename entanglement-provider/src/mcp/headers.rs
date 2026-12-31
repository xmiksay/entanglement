//! Static per-server request headers for the MCP HTTP transport (#312).
//!
//! Split out of `http.rs` along the 400-line file cap when the transport moved
//! into this crate (ADR-0153). Header *values* are sent exactly as configured:
//! this crate never expands `${VAR}` from the process environment (#1124,
//! ADR-0276), so a value an embedder built from tenant data cannot pull a
//! server secret onto the wire. A head whose config file references env vars
//! (`skutter`'s user `mcp:` map) resolves them before handing the config in.

use std::collections::HashMap;

use anyhow::{Context, Result};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use secrecy::{ExposeSecret, SecretString};

/// The challenge header a `401` carries, pointing at the protected-resource
/// metadata document (RFC 9728) that bootstraps OAuth discovery.
const WWW_AUTHENTICATE: &str = "WWW-Authenticate";

/// Parse the config header map into a `HeaderMap`, every value verbatim. An invalid header name/value is a hard
/// error so a misconfigured auth header fails loudly at connect time. Every
/// value is marked sensitive: these are the server's credentials (#997).
pub fn build_headers(headers: &HashMap<String, SecretString>) -> Result<HeaderMap> {
    let mut out = HeaderMap::new();
    for (name, raw) in headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .with_context(|| format!("invalid header name `{name}`"))?;
        let mut value = HeaderValue::from_str(raw.expose_secret())
            .with_context(|| format!("invalid value for header `{name}`"))?;
        value.set_sensitive(true);
        out.insert(name, value);
    }
    Ok(out)
}

/// Extract the `resource_metadata="…"` parameter from a `WWW-Authenticate`
/// challenge (RFC 9728 §5.1). Returns `None` when the header is absent or
/// carries no such parameter — discovery then falls back to the well-known path
/// derived from the server URL.
pub fn resource_metadata_url(headers: &HeaderMap) -> Option<String> {
    let challenge = headers.get(WWW_AUTHENTICATE)?.to_str().ok()?;
    let start = challenge.find("resource_metadata=")? + "resource_metadata=".len();
    let rest = &challenge[start..];
    let value = if let Some(unquoted) = rest.strip_prefix('"') {
        unquoted.split('"').next()?
    } else {
        // Unquoted parameters run to the next comma or whitespace.
        rest.split([',', ' ']).next()?
    };
    (!value.is_empty()).then(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #1124: a `${VAR}` reference is sent as written, never resolved
    /// against the process env — whatever the variable holds.
    #[test]
    fn env_reference_is_sent_literally() {
        let mut h = HashMap::new();
        h.insert("Authorization".to_string(), "Bearer ${PATH}".into());
        let map = build_headers(&h).unwrap();
        assert_eq!(map.get("authorization").unwrap(), "Bearer ${PATH}");
    }

    #[test]
    fn builds_auth_header() {
        let mut h = HashMap::new();
        h.insert("Authorization".to_string(), "Bearer abc".into());
        let map = build_headers(&h).unwrap();
        assert_eq!(map.get("authorization").unwrap(), "Bearer abc");
        assert!(map.get("authorization").unwrap().is_sensitive());
        assert!(!format!("{map:?}").contains("abc"));
    }

    #[test]
    fn rejects_invalid_header_name() {
        let mut h = HashMap::new();
        h.insert("bad header".to_string(), "x".into());
        assert!(build_headers(&h).is_err());
    }

    fn challenge(v: &'static str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(WWW_AUTHENTICATE, HeaderValue::from_static(v));
        h
    }

    #[test]
    fn extracts_quoted_resource_metadata() {
        let h = challenge(
            r#"Bearer error="invalid_token", resource_metadata="https://ex.com/.well-known/oauth-protected-resource""#,
        );
        assert_eq!(
            resource_metadata_url(&h).unwrap(),
            "https://ex.com/.well-known/oauth-protected-resource"
        );
    }

    #[test]
    fn extracts_unquoted_resource_metadata() {
        let h = challenge("Bearer resource_metadata=https://ex.com/meta, error=x");
        assert_eq!(resource_metadata_url(&h).unwrap(), "https://ex.com/meta");
    }

    #[test]
    fn absent_or_irrelevant_challenge_yields_none() {
        assert!(resource_metadata_url(&HeaderMap::new()).is_none());
        assert!(resource_metadata_url(&challenge("Bearer error=\"invalid_token\"")).is_none());
    }
}
