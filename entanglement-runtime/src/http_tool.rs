//! `http` — the tool behind a script's `http` module (ADR-0227, #1019). Registered, never advertised: a script reaches it,
//! graded on `"{METHOD} {url}"` through the same dispatch seam as every
//! other binding — a `GET`/`HEAD` as a fetch (`exec`, like `web_fetch`),
//! any other method as a write — and it rides `web_fetch`'s SSRF-guarded
//! client.
//!
//! Hidden credentials: `config.yml` `http_auth:` (user layer only) maps a
//! host to headers/cookies, injected here at send time — over https, on the
//! original host only, so a redirect elsewhere goes out bare. The script can
//! neither see nor supply them (an `Authorization`/`Cookie` header of its own
//! is refused), the result is the body alone (no response headers, so no
//! `Set-Cookie` echo), and resolved values are scrubbed from error text. A
//! token a server echoes inside a body is out of reach — accepted.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use serde::Deserialize;

use entanglement_core::web_fetch::{
    has_userinfo, parse_method, scheme_and_host, validate_target, FetchBody, FetchOutcome,
    HttpRequest, WebFetcher,
};
use entanglement_core::{ContentPart, SessionId};

use crate::capability::Capability;
use crate::http_gate::{HttpGate, HttpHop};
use crate::policy::Grade;
use crate::tool_names::HTTP_TOOL;
use crate::tools::{text_parts, ArgKind, CallGrading, PermissionScope, Tool};

/// Headers a script may not set: the credential carriers only `http_auth`
/// may fill, and the host overrides that would let a request matched (and
/// credentialed) for one host be routed as another.
const RESERVED_HEADERS: &[&str] = &[
    "authorization",
    "cookie",
    "proxy-authorization",
    "host",
    "x-forwarded-host",
];

/// The capabilities a `GET`/`HEAD` is graded with: those of a network
/// fetch — the direct `web_fetch` tool's (`skutter`'s, outbound network
/// graded like `curl`, #736). A fetch is egress, never a plain read.
pub const FETCH_CAPABILITIES: &[Capability] = &[Capability::Exec];

pub struct HttpTool {
    fetcher: WebFetcher,
    gate: Arc<HttpGate>,
}

impl HttpTool {
    /// Crate-private: the executor builder registers it with the very gate
    /// the dispatch seam forces approvals through (`ToolExecutorBuilder::
    /// http_gate`) — two separately wired gates would inject unapproved.
    pub(crate) fn new(gate: Arc<HttpGate>) -> Result<Self> {
        Ok(Self {
            fetcher: WebFetcher::new()?,
            gate,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    method: String,
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    body: Option<String>,
}

#[async_trait]
impl Tool for HttpTool {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(HTTP_TOOL)
    }

    fn capabilities(&self) -> &'static [Capability] {
        &[Capability::Exec]
    }

    /// Graded by its method (#1019, ADR-0273): `GET`/`HEAD` as
    /// [`FETCH_CAPABILITIES`] — what the direct `web_fetch` tool carries, so
    /// whatever a mode does to a fetch it does to a script's `GET` (no
    /// no-card egress in `research`/`plan`) — any other method as a write.
    /// An input with no readable method keeps the tool's own `exec`.
    fn call_grading(&self, input: &str) -> Option<CallGrading> {
        let value: serde_json::Value = serde_json::from_str(input).ok()?;
        let method =
            entanglement_core::web_fetch::parse_method(value.get("method")?.as_str()?).ok()?;
        let capabilities: &'static [Capability] = match method.as_str() {
            "GET" | "HEAD" => FETCH_CAPABILITIES,
            _ => &[Capability::Write],
        };
        Some(CallGrading {
            name: HTTP_TOOL.to_string(),
            capabilities,
        })
    }

    /// ADR-0227: `{METHOD} {url}`, so a rule can allow reads only —
    /// `http(GET https://api.github.com/*)`. Both halves normalized as sent;
    /// either unparseable → no argument (the call would fail).
    fn permission_scope(&self) -> PermissionScope {
        PermissionScope::arg(ArgKind::Text)
    }

    fn permission_arg(&self, input: &str) -> Option<String> {
        let value: serde_json::Value = serde_json::from_str(input).ok()?;
        let method =
            entanglement_core::web_fetch::parse_method(value.get("method")?.as_str()?).ok()?;
        let url = entanglement_core::web_fetch::normalize_url(value.get("url")?.as_str()?)?;
        Some(format!("{method} {url}"))
    }

    fn description(&self) -> &str {
        "Send one HTTP request (script binding `http`); returns the response body. \
         Credentials for the host come from the user's http_auth config, never the caller."
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "method": { "type": "string", "description": "GET/HEAD/POST/PUT/PATCH/DELETE." },
                "url": { "type": "string", "description": "The http(s) URL." },
                "headers": {
                    "type": "object",
                    "additionalProperties": { "type": "string" },
                    "description": "Extra request headers (not Authorization/Cookie)."
                },
                "body": { "type": "string", "description": "Request body." }
            },
            "required": ["method", "url"]
        })
    }

    /// Outside an executor (a direct call) there is no session to report.
    async fn run(&self, input: &str) -> Result<String> {
        self.send(None, input).await
    }

    async fn run_for_session(
        &self,
        session: &SessionId,
        _request_id: &str,
        input: &str,
    ) -> Result<Vec<ContentPart>> {
        Ok(text_parts(self.send(Some(session), input).await?))
    }
}

impl HttpTool {
    /// One `http` call; `session` is what the embedder's hop check sees.
    async fn send(&self, session: Option<&SessionId>, input: &str) -> Result<String> {
        let input: Input = serde_json::from_str(input).context("invalid http arguments")?;
        if let Some(name) = input
            .headers
            .keys()
            .find(|k| RESERVED_HEADERS.contains(&k.to_ascii_lowercase().as_str()))
        {
            bail!(
                "http: a script may not set the `{name}` header — credentials come from \
                 http_auth in the user config, and the host from the URL"
            );
        }
        // Userinfo would be a second, script-chosen credential channel.
        if has_userinfo(&input.url) {
            bail!("http: a URL with embedded credentials (user@host) is refused");
        }
        // Hop 0 meets the embedder's check only once the SSRF guard passed
        // it (the dispatcher already graded it), as every redirect hop does.
        let method = parse_method(&input.method).map_err(|e| anyhow::anyhow!("http: {e}"))?;
        // A GET/HEAD is graded as a fetch (`call_grading`), like `web_fetch`,
        // which sends no body: it must not carry data out in one.
        if input.body.is_some() && matches!(method.as_str(), "GET" | "HEAD") {
            bail!("http: a {method} request takes no body — send it with POST/PUT/PATCH");
        }
        let url = validate_target(&input.url).map_err(|e| anyhow::anyhow!("http: {e:#}"))?;
        embedder_check(&self.gate, &HttpHop::new(&method, &url, 0, session))?;
        // Everything past the guard keys on the URL it vetted, not the raw one.
        let auth = self
            .gate
            .credentials_for(&url)
            .map_err(|e| anyhow::anyhow!("http: {e}"))?;
        let (credentials, secrets) = (auth.headers, auth.secrets);
        let origin = scheme_and_host(&url).map(|(_, host)| host);
        let req = self.request_for(method, url, input);
        let max_bytes = req.max_bytes;
        let mut index = 0;
        let outcome = self
            .fetcher
            .request(
                req,
                |method, url| {
                    index += 1;
                    redirect_hop(&self.gate, session, index, method, url)
                },
                |url| hop_credentials(&credentials, origin.as_deref(), url),
            )
            .await
            .map_err(|e| anyhow::anyhow!(scrub(&format!("{e:#}"), &secrets)))?;
        render(outcome, &secrets, max_bytes)
    }

    /// The provider request for `input`, sent as `method` to the vetted `url`
    /// and capped at the
    /// gate's `max_bytes`.
    fn request_for(&self, method: String, url: String, input: Input) -> HttpRequest {
        HttpRequest {
            method,
            url,
            headers: input.headers.into_iter().collect(),
            body: input.body,
            max_bytes: self.gate.max_bytes(),
        }
    }
}

/// One redirect hop (already past the SSRF guard): graded as a fresh `http`
/// call first, then — only if that lets it through — the embedder's check.
async fn redirect_hop(
    gate: &HttpGate,
    session: Option<&SessionId>,
    index: usize,
    method: String,
    url: String,
) -> Result<()> {
    check_hop(method.clone(), url.clone()).await?;
    embedder_check(gate, &HttpHop::new(&method, &url, index, session))
}

/// The embedder's hop check as a plain tool error naming its policy — never
/// an approval: the embedder said no, nobody in the session can say yes.
fn embedder_check(gate: &HttpGate, hop: &HttpHop<'_>) -> Result<()> {
    gate.check_hop(hop).map_err(|reason| {
        let what = if hop.index == 0 {
            format!("http: request to {} refused", hop.url)
        } else {
            format!("redirect to {} not followed", hop.url)
        };
        anyhow::anyhow!("{what}: the embedder's http policy refused it: {reason}")
    })
}

/// Room [`render`] keeps above `max_bytes` for the cut note (the longest,
/// at a 10 MiB cap, is 33 bytes) or the error cut marker.
pub(crate) const CUT_NOTE_ROOM: usize = 64;

/// Ends a non-2xx error that was cut to fit, so it does not read as whole.
const ERROR_CUT_MARKER: &str = "\n[error cut]";

/// The longest mime type a binary placeholder shows: the header is the
/// server's, and the placeholder must stay far below any string cap.
const MAX_SHOWN_MIME: usize = 64;

/// The script-visible result: the body, never longer than `max_bytes` +
/// [`CUT_NOTE_ROOM`], or a short binary placeholder; a non-2xx status is an
/// error — under the same bound — whose text, body included, is scrubbed of
/// every secret value before any cut, so no cut leaves a secret's prefix.
fn render(outcome: FetchOutcome, secrets: &[String], max_bytes: usize) -> Result<String> {
    let failed = !(200..300).contains(&outcome.status);
    // Only an error's body is scrubbed: a 2xx body is the server's data.
    let body_secrets = if failed { secrets } else { &[] };
    let body = match outcome.body {
        FetchBody::Binary { size } => format!(
            "[binary omitted: {}, {} bytes]",
            outcome
                .mime
                .as_deref()
                .unwrap_or("unknown")
                .chars()
                .take(MAX_SHOWN_MIME)
                .collect::<String>(),
            size.map_or_else(|| "unknown".to_string(), |n| n.to_string())
        ),
        FetchBody::Text {
            text,
            mut truncated,
        } => {
            let mut text = scrub(&text, body_secrets);
            // Lossy UTF-8 decoding can grow the cut bytes (each invalid byte
            // becomes a 3-byte U+FFFD), so the cap is re-applied to the text.
            truncated |= cut_at(&mut text, max_bytes);
            if truncated {
                // The provider's cut or this one may have split a secret.
                drop_secret_prefix(&mut text, body_secrets);
                text.push_str(&format!("\n[response cut at {max_bytes} bytes]"));
            }
            text
        }
    };
    if failed {
        // The URL and the `[redacted]` swaps can push the error past the
        // body's bound; it is cut back to it.
        let mut err = scrub(
            &format!("HTTP {} from {}: ", outcome.status, outcome.final_url),
            secrets,
        );
        err.push_str(&body);
        let room = max_bytes + CUT_NOTE_ROOM;
        if err.len() > room {
            cut_at(&mut err, room - ERROR_CUT_MARKER.len());
            drop_secret_prefix(&mut err, secrets);
            err.push_str(ERROR_CUT_MARKER);
        }
        bail!(err);
    }
    Ok(body)
}

/// Drop the longest tail of `text` that begins a secret — what is left of
/// one a cut split.
fn drop_secret_prefix(text: &mut String, secrets: &[String]) {
    let tail = secrets
        .iter()
        .filter_map(|s| {
            (1..=s.len())
                .rev()
                .find(|&n| s.is_char_boundary(n) && text.ends_with(&s[..n]))
        })
        .max();
    if let Some(n) = tail {
        text.truncate(text.len() - n);
    }
}

/// Cut `text` to at most `max` bytes on a char boundary; whether it cut.
fn cut_at(text: &mut String, max: usize) -> bool {
    if text.len() <= max {
        return false;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    true
}

/// The credentials a hop to `url` may carry: all of them over https to the
/// original host, none anywhere else.
fn hop_credentials(
    credentials: &[(String, String)],
    origin: Option<&str>,
    url: &str,
) -> Vec<(String, String)> {
    match (scheme_and_host(url), origin) {
        (Some((scheme, host)), Some(origin)) if scheme == "https" && host == origin => {
            credentials.to_vec()
        }
        _ => Vec::new(),
    }
}

/// `text` with every non-empty secret value replaced.
fn scrub(text: &str, secrets: &[String]) -> String {
    secrets
        .iter()
        .filter(|s| !s.is_empty())
        .fold(text.to_string(), |acc, s| {
            acc.replace(s.as_str(), "[redacted]")
        })
}

/// Grade a redirect hop as a fresh `http` call under the session's rules
/// (ADR-0225's `check_hop`, applied to `http`). `Ask` stops rather than
/// parking mid-request.
async fn check_hop(method: String, url: String) -> Result<()> {
    let input = serde_json::json!({ "method": method, "url": url }).to_string();
    match crate::tool_runner::grade_in_scope(HTTP_TOOL, &input).await {
        None | Some((Grade::Allow, _)) => Ok(()),
        Some((Grade::Deny(Some(reason)), _)) => bail!("redirect to {url} not followed: {reason}"),
        Some((Grade::Deny(None), mode)) => {
            bail!("redirect to {url} not followed: `http` of that URL is denied by mode `{mode}`")
        }
        Some((Grade::Ask(_), _)) => bail!(
            "redirect to {url} not followed: requesting that URL needs approval — call \
             http on it directly to request it"
        ),
    }
}

#[cfg(test)]
#[path = "http_tool_tests.rs"]
mod tests;

#[cfg(test)]
mod grading_tests {
    use super::*;

    /// ADR-0273: `GET`/`HEAD` grade as a fetch (`exec`, like `web_fetch`),
    /// every other method as a write, under the tool's own name; no
    /// readable method keeps `exec`.
    #[test]
    fn the_method_picks_the_graded_capability() {
        let t = tool();
        for (method, cap) in [
            ("GET", Capability::Exec),
            ("head", Capability::Exec),
            ("POST", Capability::Write),
            ("PUT", Capability::Write),
            ("PATCH", Capability::Write),
            ("DELETE", Capability::Write),
        ] {
            let input = serde_json::json!({"method": method, "url": "https://a.io"}).to_string();
            let g = t.call_grading(&input).expect(method);
            assert_eq!(
                (g.name.as_str(), g.capabilities),
                ("http", &[cap][..]),
                "{method}"
            );
        }
        assert!(t
            .call_grading(r#"{"method":"BREW","url":"https://a.io"}"#)
            .is_none());
        assert!(t.call_grading("not json").is_none());
    }

    /// #1019: a GET/HEAD may carry no body (a fetch sends none) — the tool
    /// refuses it before anything is sent.
    #[tokio::test]
    async fn a_get_or_head_with_a_body_is_refused() {
        for method in ["GET", "head"] {
            let input = serde_json::json!({
                "method": method,
                "url": "https://example.com/",
                "body": "data",
            });
            let err = tool().run(&input.to_string()).await.unwrap_err();
            assert!(
                format!("{err}").contains("takes no body"),
                "{method}: {err}"
            );
        }
    }

    fn tool() -> HttpTool {
        HttpTool::new(Arc::new(crate::http_gate::HttpGate::default())).unwrap()
    }
}
