//! The one origin-only URL redactor (#1004): every server URL that reaches an
//! error, a log line or a `Debug` impl goes through [`redact_url`].
//!
//! Userinfo, path, query and fragment can each carry a credential
//! (`https://user:tok@host`, `https://host/mcp/<token>`, `?key=…`), so only
//! `scheme://host[:port]` is ever shown.

/// `scheme://host[:port]` of `url` (default port dropped, IPv6 bracketed),
/// or `None` when `url` is not an absolute URL with a host.
pub fn url_origin(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    Some(match parsed.port() {
        Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
        None => format!("{}://{host}", parsed.scheme()),
    })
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
    fn url_origin_is_none_without_a_host() {
        assert_eq!(url_origin("/mcp"), None);
        assert_eq!(url_origin("https://"), None);
        assert_eq!(
            url_origin("http://localhost/a/b").as_deref(),
            Some("http://localhost")
        );
    }
}
