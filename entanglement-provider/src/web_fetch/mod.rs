//! The `web_fetch` mechanism (#736, ADR-0220): one SSRF-guarded HTTP request
//! with manual, re-validated redirects and a streamed byte cap — a GET for
//! `web_fetch`, any method for the rhai `http()` binding (ADR-0227,
//! [`request`]). Provider-owned
//! like every other outbound request (ADR-0053: `reqwest` lives here) — the
//! runtime's `web_fetch` tool parses arguments and renders the result, and
//! never sees a `reqwest` type.
//!
//! The client starts from [`client_builder`] (the crate's one TLS setup) but
//! is its own `reqwest::Client`, not the shared [`crate::HttpClient`]: the
//! SSRF guard has to *be* the DNS resolver, and a resolver is a client-wide
//! setting. It also deliberately skips the endpoint pool — that pool keys
//! resilience state per base URL, persisted cross-process (ADR-0144), and
//! every arbitrary site a model fetches would mint its own entry and state
//! file. A fetch is one attempt; a failure goes back to the model.
//!
//! Never uses a proxy (`no_proxy`): a proxy resolves the name itself, which
//! would bypass [`ssrf::GuardedResolver`] entirely.

mod request;
mod ssrf;

use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::header::{ACCEPT, CONTENT_TYPE, LOCATION};
use reqwest::Url;

use crate::client::client_builder;
pub use request::{parse_method, HttpRequest, HTTP_METHODS};
pub use ssrf::is_blocked;

/// Default response byte cap.
pub const DEFAULT_MAX_BYTES: usize = 2 * 1024 * 1024;
/// Ceiling a caller's `max_bytes` is clamped to.
pub const HARD_MAX_BYTES: usize = 10 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Per-request budget (headers + body); the whole redirect chain is bounded
/// by [`TOTAL_TIMEOUT`].
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(60);

/// What a fetch produced. A non-2xx status is a normal result, not an error
/// — the page body of a 404 is often
/// exactly what the model needs to see.
#[derive(Debug)]
pub struct FetchOutcome {
    /// The URL that answered, after redirects.
    pub final_url: String,
    pub status: u16,
    /// The response's media type (`text/html`), parameters stripped.
    pub mime: Option<String>,
    pub body: FetchBody,
}

#[derive(Debug)]
pub enum FetchBody {
    /// A textual response, lossily decoded as UTF-8 and cut at the byte cap.
    Text { text: String, truncated: bool },
    /// A non-text response. Its body is never read (no point downloading
    /// megabytes nobody will see) — `size` is the declared `Content-Length`.
    Binary { size: Option<u64> },
}

/// An SSRF-guarded fetch client. Cheap to clone.
#[derive(Clone)]
pub struct WebFetcher {
    client: reqwest::Client,
    guard: ssrf::Guard,
}

impl WebFetcher {
    /// Build the guarded client. Fails only if the TLS backend can't
    /// initialize — a host-environment condition, surfaced as an error.
    pub fn new() -> Result<Self> {
        Self::with_guard(ssrf::Guard::default())
    }

    fn with_guard(guard: ssrf::Guard) -> Result<Self> {
        let resolver = ssrf::GuardedResolver {
            guard: guard.clone(),
        };
        let client = client_builder()
            .dns_resolver(resolver)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("building the web_fetch client")?;
        Ok(Self { client, guard })
    }

    /// GET `url`, following up to [`MAX_REDIRECTS`] redirects (each target
    /// re-validated), reading at most `max_bytes` (clamped to
    /// [`HARD_MAX_BYTES`]) of a textual body.
    pub async fn fetch(&self, url: &str, max_bytes: usize) -> Result<FetchOutcome> {
        self.fetch_checked(url, max_bytes, |_| async { Ok(()) })
            .await
    }

    /// [`fetch`][Self::fetch], with `check_hop` consulted on every redirect
    /// target (its [`normalize_url`] form) *before* it is requested — the
    /// caller's policy seam (#808: the runtime grades each hop against the
    /// session's permission rules). An `Err` stops the fetch with that error.
    pub async fn fetch_checked<F, Fut>(
        &self,
        url: &str,
        max_bytes: usize,
        mut check_hop: F,
    ) -> Result<FetchOutcome>
    where
        F: FnMut(String) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let req = HttpRequest {
            method: "GET".to_string(),
            url: url.to_string(),
            headers: vec![(
                ACCEPT.to_string(),
                "text/markdown, text/html;q=0.9, text/plain;q=0.8, */*;q=0.5".to_string(),
            )],
            body: None,
            max_bytes,
        };
        self.request(req, |_, hop| check_hop(hop), |_| Vec::new())
            .await
    }
}

fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut out = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        out.push_str(": ");
        out.push_str(&s.to_string());
        source = s.source();
    }
    out
}

/// The next hop of a 3xx, resolved against the current URL. `None` for a
/// redirect status with no `Location` (a 304, say) — that response is the
/// result.
fn redirect_target(current: &Url, response: &reqwest::Response) -> Result<Option<Url>> {
    let Some(location) = response.headers().get(LOCATION) else {
        return Ok(None);
    };
    let location = location
        .to_str()
        .context("redirect Location header is not valid text")?;
    let next = current
        .join(location)
        .with_context(|| format!("invalid redirect target `{location}`"))?;
    Ok(Some(strip_root_dot(next)?))
}

async fn read_body(
    url: Url,
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<FetchOutcome> {
    let status = response.status().as_u16();
    let mime = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|m| !m.is_empty());
    if mime.as_deref().is_some_and(|m| !is_textual(m)) {
        return Ok(FetchOutcome {
            final_url: url.to_string(),
            status,
            mime,
            body: FetchBody::Binary {
                size: response.content_length(),
            },
        });
    }
    let mut bytes = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = response.chunk().await.context("reading response body")? {
        let room = max_bytes - bytes.len();
        if chunk.len() > room {
            bytes.extend_from_slice(&chunk[..room]);
            truncated = true;
            break;
        }
        bytes.extend_from_slice(&chunk);
    }
    // No declared type: judge by the bytes. A NUL in the first KiB is the
    // classic binary tell; text never carries one.
    if mime.is_none() && bytes.iter().take(1024).any(|&b| b == 0) {
        return Ok(FetchOutcome {
            final_url: url.to_string(),
            status,
            mime,
            body: FetchBody::Binary {
                size: response.content_length(),
            },
        });
    }
    Ok(FetchOutcome {
        final_url: url.to_string(),
        status,
        mime,
        body: FetchBody::Text {
            text: String::from_utf8_lossy(&bytes).into_owned(),
            truncated,
        },
    })
}

/// The URL exactly as [`WebFetcher::fetch`] will request it: WHATWG-parsed
/// (scheme/host lowercased, default port dropped, surrounding whitespace and
/// embedded tabs/newlines removed) with a trailing root dot stripped from the
/// host. Permission rules must grade *this* string, not the raw model text —
/// otherwise `HTTPS://PASTEBIN.COM./x` slips past a `web_fetch(https://pastebin.com/*)`
/// deny while fetching the same page. `None` if it doesn't parse (the fetch
/// would fail the same way).
pub fn normalize_url(raw: &str) -> Option<String> {
    parse_normalized(raw).ok().map(String::from)
}

/// `raw` in its [`normalize_url`] form, once the SSRF guard's URL check
/// (scheme, userinfo, IP literal, `localhost`-style name) passes it — the
/// check every hop of [`WebFetcher::request`] runs before anything else. A
/// caller layering its own per-hop policy on top runs this first, so its
/// policy never sees a target the guard refuses. Resolved addresses are
/// still vetted at connect time.
pub fn validate_target(raw: &str) -> Result<String> {
    let url = parse_normalized(raw)?;
    ssrf::validate_url(&url, &ssrf::Guard::default())?;
    Ok(url.into())
}

/// The scheme and host of `raw` in its [`normalize_url`] form — what the
/// runtime matches `http_auth` entries against (ADR-0227).
pub fn scheme_and_host(raw: &str) -> Option<(String, String)> {
    let url = parse_normalized(raw).ok()?;
    Some((url.scheme().to_string(), url.host_str()?.to_string()))
}

/// Whether `raw` parses to a URL carrying userinfo (`user[:pass]@host`) —
/// judged on the WHATWG parse, so `https:u:p@host/` counts too.
pub fn has_userinfo(raw: &str) -> bool {
    Url::parse(raw).is_ok_and(|u| !u.username().is_empty() || u.password().is_some())
}

fn parse_normalized(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).with_context(|| format!("invalid URL `{raw}`"))?;
    strip_root_dot(url)
}

fn strip_root_dot(mut url: Url) -> Result<Url> {
    let trimmed = url
        .host_str()
        .filter(|h| h.len() > 1 && h.ends_with('.'))
        .map(|h| h.trim_end_matches('.').to_string());
    if let Some(host) = trimmed {
        url.set_host(Some(&host))
            .with_context(|| format!("invalid host `{host}`"))?;
    }
    Ok(url)
}

/// Whether a media type is text a model can read. Everything else is
/// reported as a binary placeholder, never inlined (the #727 rule for MCP
/// results, applied here too).
pub fn is_textual(mime: &str) -> bool {
    mime.starts_with("text/")
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
        || matches!(
            mime,
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/ecmascript"
                | "application/x-javascript"
                | "application/yaml"
                | "application/x-yaml"
                | "application/toml"
                | "application/x-sh"
        )
}

#[cfg(test)]
mod tests;
