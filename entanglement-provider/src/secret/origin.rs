//! The one origin-only URL redactor (#1004): every server URL that reaches an
//! error, a log line or a `Debug` impl goes through [`redact_url`].
//!
//! Userinfo, path, query and fragment can each carry a credential
//! (`https://user:tok@host`, `https://host/mcp/<token>`, `?key=…`), so only
//! `scheme://host[:port]` is ever shown.

/// `scheme://host[:port]` of `parsed` (default port dropped, IPv6 bracketed,
/// IDN as punycode), or `None` for an opaque origin (no host, `file:`, a
/// non-special scheme). Userinfo is never part of it.
pub(crate) fn url_origin(parsed: &url::Url) -> Option<String> {
    let origin = parsed.origin();
    origin.is_tuple().then(|| origin.ascii_serialization())
}

/// How `origin` (parsed from `raw`) may be displayed: itself, or the fixed
/// placeholder when `raw`'s host is ambiguous (see [`has_ambiguous_at`]).
pub(crate) fn shown_origin(raw: &str, origin: &str) -> String {
    if has_ambiguous_at(raw) {
        UNPARSEABLE_URL.to_string()
    } else {
        origin.to_string()
    }
}

/// Whether an `@` past the authority could be the end of the userinfo.
///
/// WHY: a password holding an unescaped `/`, `\`, `?` or `#` ends the
/// authority early — `https://admin:4711/x@host` parses as host `admin`, port
/// `4711`, so its origin would show the username and the start of the
/// password. That only matters for display: the transport connects to the
/// same parsed host either way, so discovery uses the parsed origin as is.
/// An `@` right after a `/` or `\` (`https://host/@owner/mcp`, common in MCP
/// URLs) is taken as a path segment; any other `@` past the authority —
/// including one in a query value (`?u=a@b`) — is ambiguous and the URL is
/// shown as the placeholder. A real `@` there should be `%40`.
///
/// The authority starts after the scheme's `:` and any run of `/` and `\`:
/// the WHATWG parser accepts `https:host`, `https:/host` and `https:\\host`
/// for special schemes, so splitting at `://` would miss those (or find one
/// inside a query).
fn has_ambiguous_at(url: &str) -> bool {
    let Some((_, rest)) = url.split_once(':') else {
        return false;
    };
    let rest = rest.trim_start_matches(['/', '\\']);
    let Some(end) = rest.find(['/', '\\', '?', '#']) else {
        return false;
    };
    let tail = &rest[end..];
    tail.match_indices('@')
        .any(|(at, _)| !tail[..at].ends_with(['/', '\\']))
}

/// The display form of `url`: its origin, or a fixed placeholder when it is
/// unparseable or ambiguous, rather than echoing input that may hold a secret.
pub fn redact_url(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .as_ref()
        .and_then(url_origin)
        .map_or_else(|| UNPARSEABLE_URL.to_string(), |o| shown_origin(url, &o))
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
            (
                "https://bücher.example/mcp",
                "https://xn--bcher-kva.example",
            ),
            ("https://u:pa/ss@host/mcp", UNPARSEABLE_URL),
            ("https://u:p?ss@host", UNPARSEABLE_URL),
            ("u:s3cr3t@host/mcp", UNPARSEABLE_URL),
            ("https:u:s3cr3t@host", "https://host"),
            ("https://admin:4711/s3cr3t@host/mcp", UNPARSEABLE_URL),
            ("https://admin:4711?s3cr3t@host", UNPARSEABLE_URL),
            ("https://admin:4711#s3cr3t@host", UNPARSEABLE_URL),
            ("https://admin:4711\\s3cr3t@host", UNPARSEABLE_URL),
            ("https://u@admin:4711/s3cr3t@host", UNPARSEABLE_URL),
            ("https:admin:4711/s3cr3t@host", UNPARSEABLE_URL),
            ("https:/admin:4711/s3cr3t@host", UNPARSEABLE_URL),
            ("https:\\\\admin:4711/s3cr3t@host", UNPARSEABLE_URL),
            ("https:admin:4711/s3cr3t@host?r=http://y", UNPARSEABLE_URL),
            ("https://host/@owner/s3cr3t@x", UNPARSEABLE_URL),
            ("file:///s3cr3t", UNPARSEABLE_URL),
            ("not a url?k=v", UNPARSEABLE_URL),
        ] {
            let got = redact_url(url);
            for leak in ["s3cr3t", "ss", "@", "admin", "4711"] {
                assert!(!got.contains(leak), "{url} -> {got}");
            }
            assert_eq!(got, want, "{url}");
        }
    }

    #[test]
    fn only_an_at_not_right_after_a_slash_is_ambiguous() {
        for (url, want) in [
            ("https://host/@owner/mcp", "https://host"),
            ("https://host/users/@me", "https://host"),
            ("https://host\\@owner/mcp", "https://host"),
            ("https://host/users/%40me", "https://host"),
            ("https://host/mcp?u=a@b", UNPARSEABLE_URL),
            ("https://host/mcp?user=a@b.com", UNPARSEABLE_URL),
        ] {
            assert_eq!(redact_url(url), want, "{url}");
        }
    }

    #[test]
    fn url_origin_is_none_for_an_opaque_origin() {
        let origin = |u: &str| url::Url::parse(u).ok().as_ref().and_then(url_origin);
        assert_eq!(origin("/mcp"), None);
        assert_eq!(origin("https://"), None);
        assert_eq!(origin("file:///etc/passwd"), None);
        assert_eq!(origin("foo://host/x"), None);
        assert_eq!(
            origin("http://localhost/a/b").as_deref(),
            Some("http://localhost")
        );
    }
}
