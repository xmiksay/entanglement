//! The general request behind both `web_fetch` (a GET) and the rhai `http()`
//! binding (ADR-0227): any method, caller headers and body, the same SSRF
//! guard and manual re-validated redirects. Two caller seams run per hop:
//! `check_hop` grades the next `(method, url)` before it is requested, and
//! `credentials` supplies the hidden headers for the URL about to be sent —
//! asked again on every hop, so the caller decides per target (the runtime
//! drops them on a cross-host or non-https hop).

use anyhow::{bail, Context, Result};
use reqwest::header::{HeaderName, HeaderValue, USER_AGENT};
use reqwest::{Method, StatusCode, Url};

use super::{error_chain, HARD_MAX_BYTES, MAX_REDIRECTS, TOTAL_TIMEOUT};
use super::{parse_normalized, read_body, redirect_target, ssrf, FetchOutcome, WebFetcher};

/// The methods `http()` accepts — a closed set, so a typo fails before any
/// grading or network.
pub const HTTP_METHODS: &[&str] = &["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"];

/// One request. `headers` are the caller's own (never credentials — those
/// come from the per-hop seam).
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub max_bytes: usize,
}

/// Uppercase `raw` and check it against [`HTTP_METHODS`].
pub fn parse_method(raw: &str) -> Result<String> {
    let upper = raw.trim().to_ascii_uppercase();
    if HTTP_METHODS.contains(&upper.as_str()) {
        Ok(upper)
    } else {
        bail!(
            "unsupported HTTP method `{raw}` (expected one of {})",
            HTTP_METHODS.join("/")
        )
    }
}

impl WebFetcher {
    /// Send `req`, following up to [`MAX_REDIRECTS`] redirects. Before each
    /// redirect hop — after the SSRF guard's URL check passed it —
    /// `check_hop(method, url)` may stop the request; `credentials(url)`
    /// is merged into the headers of every request sent, the first included.
    /// A non-2xx status is a normal result, as for [`WebFetcher::fetch`].
    pub async fn request<C, Fut, A>(
        &self,
        req: HttpRequest,
        check_hop: C,
        credentials: A,
    ) -> Result<FetchOutcome>
    where
        C: FnMut(String, String) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
        A: Fn(&str) -> Vec<(String, String)>,
    {
        let max_bytes = req.max_bytes.clamp(1, HARD_MAX_BYTES);
        tokio::time::timeout(
            TOTAL_TIMEOUT,
            self.request_inner(req, max_bytes, check_hop, credentials),
        )
        .await
        .map_err(|_| anyhow::anyhow!("request timed out after {TOTAL_TIMEOUT:?}"))?
    }

    async fn request_inner<C, Fut, A>(
        &self,
        req: HttpRequest,
        max_bytes: usize,
        mut check_hop: C,
        credentials: A,
    ) -> Result<FetchOutcome>
    where
        C: FnMut(String, String) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
        A: Fn(&str) -> Vec<(String, String)>,
    {
        let mut method = Method::from_bytes(parse_method(&req.method)?.as_bytes())
            .context("invalid HTTP method")?;
        let mut body = req.body;
        let mut url = parse_normalized(&req.url)?;
        ssrf::validate_url(&url, &self.guard)?;
        let mut redirects = 0;
        loop {
            let mut builder = self.client.request(method.clone(), url.clone()).header(
                USER_AGENT,
                concat!("entanglement-web-fetch/", env!("CARGO_PKG_VERSION")),
            );
            for (name, value) in hop_headers(&req.headers, &credentials(url.as_str()))? {
                builder = builder.header(name, value);
            }
            if let Some(b) = &body {
                builder = builder.body(b.clone());
            }
            let response = builder.send().await.map_err(|e| {
                anyhow::anyhow!("requesting {}: {}", redacted(&url), error_chain(&e))
            })?;
            if response.status().is_redirection() {
                if let Some(next) = redirect_target(&url, &response)? {
                    // Out of redirects: refuse before the guard or
                    // `check_hop` ever sees a target that won't be sent.
                    if redirects == MAX_REDIRECTS {
                        bail!("too many redirects (more than {MAX_REDIRECTS})");
                    }
                    redirects += 1;
                    // 303 always, and 301/302 for anything but GET/HEAD, turn
                    // into a body-less GET — what every browser does.
                    if response.status() == StatusCode::SEE_OTHER
                        || (matches!(
                            response.status(),
                            StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND
                        ) && method != Method::GET
                            && method != Method::HEAD)
                    {
                        method = Method::GET;
                        body = None;
                    }
                    // The guard runs first, so `check_hop` (and any embedder
                    // policy behind it) never sees a target it would refuse.
                    ssrf::validate_url(&next, &self.guard)?;
                    check_hop(method.to_string(), next.to_string()).await?;
                    url = next;
                    continue;
                }
            }
            return read_body(url, response, max_bytes).await;
        }
    }
}

/// `url` without its query string, for error text: a query can carry a
/// token the caller put there itself.
fn redacted(url: &Url) -> String {
    let mut shown = url.clone();
    shown.set_query(None);
    shown.to_string()
}

/// The caller's own headers, then the per-hop credentials. A credential value
/// is marked sensitive (as the MCP path does) so hyper's HPACK never indexes
/// it and `Debug` of the header map shows `Sensitive`, not the secret.
fn hop_headers(
    own: &[(String, String)],
    credentials: &[(String, String)],
) -> Result<Vec<(HeaderName, HeaderValue)>> {
    let tagged = own
        .iter()
        .map(|kv| (kv, false))
        .chain(credentials.iter().map(|kv| (kv, true)));
    tagged
        .map(|((name, value), sensitive)| {
            let header = header_name(name)?;
            let mut value = header_value(name, value)?;
            value.set_sensitive(sensitive);
            Ok((header, value))
        })
        .collect()
}

fn header_name(name: &str) -> Result<HeaderName> {
    HeaderName::from_bytes(name.as_bytes()).with_context(|| format!("invalid header name `{name}`"))
}

/// The value never appears in the error: it may be a credential.
fn header_value(name: &str, value: &str) -> Result<HeaderValue> {
    HeaderValue::from_str(value).with_context(|| format!("invalid value for header `{name}`"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderMap;

    fn pair(name: &str, value: &str) -> (String, String) {
        (name.to_string(), value.to_string())
    }

    #[test]
    fn hop_headers_marks_only_credentials_sensitive() {
        let own = [pair("Accept", "application/json")];
        let creds = [
            pair("Authorization", "Bearer s3cr3t-token"),
            pair("Cookie", "sid=c00kie-secret"),
        ];
        let headers = hop_headers(&own, &creds).expect("valid headers");
        let sensitive: Vec<_> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.is_sensitive()))
            .collect();
        assert_eq!(
            sensitive,
            [("accept", false), ("authorization", true), ("cookie", true)]
        );
        let map: HeaderMap = headers.into_iter().collect();
        let debug = format!("{map:?}");
        assert!(!debug.contains("s3cr3t-token"), "{debug}");
        assert!(!debug.contains("c00kie-secret"), "{debug}");
        assert!(debug.contains("application/json"), "{debug}");
    }

    #[test]
    fn hop_headers_errors_name_the_header_never_the_value() {
        let secret = "s3cr3t\ntoken";
        for (own, creds, want) in [
            // Invalid name and invalid value together: the name fails first.
            (
                vec![pair("Bad Name", secret)],
                vec![],
                "invalid header name",
            ),
            (
                vec![],
                vec![pair("Bad Name", secret)],
                "invalid header name",
            ),
            (vec![], vec![pair("Authorization", secret)], "Authorization"),
            (
                vec![pair("X-Ok", "fine")],
                vec![pair("Bad Name", secret)],
                "Bad Name",
            ),
        ] {
            let err = hop_headers(&own, &creds).expect_err("invalid header");
            let text = format!("{err:#} {err:?}");
            assert!(text.contains(want), "{text}");
            assert!(!text.contains("s3cr3t"), "{text}");
        }
    }

    /// #1000: a redirect to a target the SSRF guard refuses stops there —
    /// `check_hop` (where an embedder's own policy sits) is never asked.
    #[tokio::test]
    async fn the_guard_refuses_a_redirect_hop_before_check_hop_sees_it() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        std::thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                let _ = sock.read(&mut [0u8; 4096]);
                let _ = sock.write_all(
                    b"HTTP/1.1 302 Found\r\nConnection: close\r\nContent-Length: 0\r\n\
                      Location: http://10.0.0.1/x\r\n\r\n",
                );
            }
        });
        let fetcher = WebFetcher::with_guard(ssrf::Guard {
            allow_loopback: true,
            fake_dns: Vec::new(),
        })
        .unwrap();
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let req = HttpRequest {
            method: "GET".into(),
            url: format!("http://{addr}/"),
            headers: Vec::new(),
            body: None,
            max_bytes: 1024,
        };
        let err = fetcher
            .request(
                req,
                |_, _| {
                    asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async { Ok(()) }
                },
                |_| Vec::new(),
            )
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("10.0.0.1"), "{err:#}");
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// #1000: past the last allowed redirect the request fails before
    /// `check_hop` is asked about a target it will never send.
    #[tokio::test]
    async fn check_hop_never_sees_the_redirect_past_the_limit() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        std::thread::spawn(move || {
            for (n, sock) in listener.incoming().enumerate().take(MAX_REDIRECTS + 1) {
                let Ok(mut sock) = sock else { return };
                let _ = sock.read(&mut [0u8; 4096]);
                let _ = sock.write_all(
                    format!(
                        "HTTP/1.1 302 Found\r\nConnection: close\r\nContent-Length: 0\r\n\
                         Location: http://{addr}/{}\r\n\r\n",
                        n + 1
                    )
                    .as_bytes(),
                );
            }
        });
        let fetcher = WebFetcher::with_guard(ssrf::Guard {
            allow_loopback: true,
            fake_dns: Vec::new(),
        })
        .unwrap();
        let asked = std::sync::Mutex::new(Vec::new());
        let req = HttpRequest {
            method: "GET".into(),
            url: format!("http://{addr}/0"),
            headers: Vec::new(),
            body: None,
            max_bytes: 1024,
        };
        let err = fetcher
            .request(
                req,
                |_, url| {
                    asked.lock().unwrap().push(url);
                    async { Ok(()) }
                },
                |_| Vec::new(),
            )
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("too many redirects"), "{err:#}");
        let asked = asked.into_inner().unwrap();
        assert_eq!(asked.len(), MAX_REDIRECTS, "{asked:?}");
        assert!(asked
            .last()
            .unwrap()
            .ends_with(&format!("/{MAX_REDIRECTS}")));
    }

    #[test]
    fn validate_target_normalizes_or_refuses() {
        use super::super::validate_target;
        assert_eq!(
            validate_target("HTTPS://Example.COM./a").unwrap(),
            "https://example.com/a"
        );
        for bad in [
            "http://127.0.0.1/",
            "ftp://example.com/",
            "http://localhost/",
        ] {
            assert!(validate_target(bad).is_err(), "{bad}");
        }
    }
}
