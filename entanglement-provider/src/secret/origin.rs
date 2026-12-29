//! The one origin-only URL redactor (#1004): every server URL that reaches an
//! error, a log line or a `Debug` impl goes through [`redact_url`].
//!
//! Userinfo, path, query and fragment can each carry a credential
//! (`https://user:tok@host`, `https://host/mcp/<token>`, `?key=…`), so only
//! `scheme://host[:port]` is ever shown.

/// `scheme://host[:port]` of `url` (default port dropped, IPv6 bracketed),
/// or `None` when `url` is not an absolute URL with an unambiguous host.
pub(crate) fn url_origin(url: &str) -> Option<String> {
    parse_with_origin(url).map(|(_, origin)| origin)
}

/// [`url_origin`] plus the parsed URL, for callers that also need its path.
pub(crate) fn parse_with_origin(url: &str) -> Option<(url::Url, String)> {
    if has_at_past_authority(url) {
        return None;
    }
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    let origin = match parsed.port() {
        Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
        None => format!("{}://{host}", parsed.scheme()),
    };
    Some((parsed, origin))
}

/// Whether an `@` follows the authority (in the path, query or fragment).
///
/// WHY: a password holding an unescaped `/`, `\`, `?` or `#` ends the
/// authority early — `https://admin:4711/x@host` parses as host `admin`,
/// port `4711`, so its origin would show the username and the start of the
/// password (and discovery would query `admin:4711`). Such a URL is
/// byte-identical to a legitimate one with an `@` later on, so every `@` past
/// the authority counts as ambiguous and the URL gets no origin. A real `@`
/// in a path or query must be percent-encoded (`%40`); MCP URLs rarely carry
/// one, and the safe failure is a placeholder / a discovery error.
fn has_at_past_authority(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    rest.find(['/', '\\', '?', '#'])
        .is_some_and(|end| rest[end..].contains('@'))
}

/// [`url_origin`] for display: an unparseable `url` becomes a fixed
/// placeholder rather than echoing input that may hold a secret.
pub fn redact_url(url: &str) -> String {
    url_origin(url).unwrap_or_else(|| UNPARSEABLE_URL.to_string())
}

const UNPARSEABLE_URL: &str = "<unparseable url>";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_url_keeps_only_scheme_host_and_port() {
        for (url, want) in [
            (
                "https://user:s3cr3t@example.test:8443/mcp?key=s3cr3t#frag",
                "https://example.test:8443",
            ),
            ("https://example.test/s3cr3t/mcp", "https://example.test"),
            ("https://s3cr3t@example.test", "https://example.test"),
            ("https://example.test:443/mcp", "https://example.test"),
            ("http://[::1]:8080/mcp?t=s3cr3t", "http://[::1]:8080"),
            ("https://u:s3cr3t@[2001:db8::1]/", "https://[2001:db8::1]"),
            ("https://u:pa/ss@host/mcp", UNPARSEABLE_URL),
            ("https://u:p?ss@host", UNPARSEABLE_URL),
            ("u:s3cr3t@host/mcp", UNPARSEABLE_URL),
            ("https:u:s3cr3t@host", "https://host"),
            ("https://admin:4711/s3cr3t@host/mcp", UNPARSEABLE_URL),
            ("https://admin:4711?s3cr3t@host", UNPARSEABLE_URL),
            ("https://admin:4711#s3cr3t@host", UNPARSEABLE_URL),
            ("https://admin:4711\\s3cr3t@host", UNPARSEABLE_URL),
            ("https://u@admin:4711/s3cr3t@host", UNPARSEABLE_URL),
            ("file:///s3cr3t", UNPARSEABLE_URL),
            ("not a url?k=v", UNPARSEABLE_URL),
        ] {
            let got = redact_url(url);
            assert!(
                !got.contains("s3cr3t") && !got.contains("ss") && !got.contains('@'),
                "{url} -> {got}"
            );
            assert_eq!(got, want, "{url}");
        }
    }

    #[test]
    fn an_at_past_the_authority_is_ambiguous_even_when_legit() {
        assert_eq!(url_origin("https://host/users/@me"), None);
        assert_eq!(url_origin("https://host/mcp?u=a@b"), None);
        assert_eq!(
            url_origin("https://host/users/%40me").as_deref(),
            Some("https://host")
        );
    }

    #[test]
    fn url_origin_is_none_without_a_host() {
        assert_eq!(url_origin("/mcp"), None);
        assert_eq!(url_origin("https://"), None);
        assert_eq!(
            url_origin("http://localhost/a/b").as_deref(),
            Some("http://localhost")
        );
    }
}
