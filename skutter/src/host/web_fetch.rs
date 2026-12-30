//! `web_fetch` (#736, ADR-0220): fetch one http(s) URL and hand the model
//! readable text. The network side — SSRF guard, pinned DNS, re-validated
//! redirects, byte cap, binary detection — is
//! [`entanglement_core::web_fetch::WebFetcher`] (provider-owned, ADR-0053);
//! this module only parses arguments, converts HTML, and pages the result.
//!
//! Capability is [`Capability::Exec`], not `Read`: the vocabulary's `Read` is
//! "reads the host", which `research`/`plan`/`auto` allow unprompted, while
//! an outbound request to a model-chosen URL is an outward effect (a query
//! string can carry data out). `Exec` is what every other outbound-network
//! tool already declares (`bash`, `http`), so the built-in modes grade
//! `web_fetch` exactly like `curl` with no new rule entries: `build` and
//! `auto` allow it, `research`/`plan` prompt. A script's `http` `GET`/`HEAD`
//! grades with the same capabilities (ADR-0273). A user who wants unprompted docs lookups
//! adds an argument-scoped rule such as `web_fetch(https://docs.rs/*)`.
//!
//! Every redirect hop is graded exactly like the initial URL (#808,
//! ADR-0225) through the executor's in-call grader ([`check_hop`]): a hop
//! that would be denied, or would need approval, stops the fetch — an
//! allow-listed site's open redirect can't reach a host the rules exclude.

use std::borrow::Cow;
use std::sync::LazyLock;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use regex::Regex;
use serde::Deserialize;

use entanglement_core::web_fetch::{FetchBody, FetchOutcome, WebFetcher, DEFAULT_MAX_BYTES};

use crate::capability::Capability;
use crate::output::MAX_OUTPUT_BYTES;
use crate::policy::Grade;
use crate::tools::{ArgKind, PermissionScope, Tool};

mod html;

pub const WEB_FETCH_TOOL: &str = "web_fetch";

pub struct WebFetchTool {
    fetcher: WebFetcher,
}

impl WebFetchTool {
    pub fn new() -> Result<Self> {
        Ok(Self {
            fetcher: WebFetcher::new()?,
        })
    }
}

#[derive(Deserialize, Default, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
enum Format {
    #[default]
    Markdown,
    Text,
    Raw,
}

#[derive(Deserialize)]
struct Input {
    url: String,
    #[serde(default)]
    format: Format,
    #[serde(default)]
    max_bytes: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
}

#[async_trait]
impl Tool for WebFetchTool {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(WEB_FETCH_TOOL)
    }

    /// A script's `http` `GET`/`HEAD` grades with these same capabilities
    /// (ADR-0273), so a mode treats both fetches alike.
    fn capabilities(&self) -> &'static [Capability] {
        entanglement_runtime::http_tool::FETCH_CAPABILITIES
    }

    fn advertised(&self) -> bool {
        true
    }

    /// #736: the URL *as it will be fetched* (WHATWG-normalized), so a
    /// `web_fetch(https://pastebin.com/*)` rule can't be dodged by
    /// `HTTPS://PASTEBIN.COM./x`. Unparseable → no argument (it can't fetch).
    fn permission_scope(&self) -> PermissionScope {
        PermissionScope::arg(ArgKind::Text)
    }

    fn permission_arg(&self, input: &str) -> Option<String> {
        entanglement_core::web_fetch::normalize_url(&crate::path_grading::str_arg(input, "url")?)
    }

    fn description(&self) -> &str {
        "Fetch a public http(s) URL and return its content as readable text. \
         HTML is converted to Markdown by default; binary content (images, PDFs, \
         archives) is reported, never inlined. Private, loopback and link-local \
         addresses are refused. Long pages come back in pages of 32 KiB — call \
         again with the `offset` the result names to read on."
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "The http:// or https:// URL to fetch."
                },
                "format": {
                    "type": "string",
                    "enum": ["markdown", "text", "raw"],
                    "description": "markdown (default): HTML converted to Markdown; text: the same without link/image URLs; raw: the body exactly as served."
                },
                "max_bytes": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Download cap in bytes (default 2 MiB, at most 10 MiB)."
                },
                "offset": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Byte offset into the converted content to start the returned page at (default 0)."
                }
            },
            "required": ["url"]
        })
    }

    async fn run(&self, input: &str) -> Result<String> {
        let input: Input = serde_json::from_str(input).context("invalid web_fetch arguments")?;
        let outcome = self
            .fetcher
            .fetch_checked(
                &input.url,
                input.max_bytes.unwrap_or(DEFAULT_MAX_BYTES),
                check_hop,
            )
            .await?;
        render(outcome, input.format, input.offset.unwrap_or(0)).await
    }
}

/// Grade a redirect target as if the model had called `web_fetch` on it.
/// `Ask` stops rather than parking an approval mid-fetch (KISS): the model
/// is told to fetch the target directly, which goes through the ordinary
/// approval. No grader in scope (a direct, un-dispatched call) means the
/// initial URL wasn't graded either — follow, still SSRF-guarded.
async fn check_hop(url: String) -> Result<()> {
    let input = serde_json::json!({ "url": url }).to_string();
    hop_verdict(
        &url,
        crate::tool_runner::grade_in_scope(WEB_FETCH_TOOL, &input).await,
    )
}

/// What [`check_hop`] makes of the in-scope grade of a hop to `url`.
fn hop_verdict(url: &str, graded: Option<(Grade, String)>) -> Result<()> {
    match graded {
        None | Some((Grade::Allow, _)) => Ok(()),
        Some((Grade::Deny(Some(reason)), _)) => bail!("redirect to {url} not followed: {reason}"),
        Some((Grade::Deny(None), mode)) => bail!(
            "redirect to {url} not followed: `web_fetch` of that URL is denied by mode `{mode}`"
        ),
        Some((Grade::Ask(_), _)) => bail!(
            "redirect to {url} not followed: fetching that URL needs approval — call \
             web_fetch on it directly to request it"
        ),
    }
}

/// Render a fetch outcome as the tool result: a short header, then one page
/// of the converted content.
async fn render(outcome: FetchOutcome, format: Format, offset: usize) -> Result<String> {
    let mime = outcome.mime.as_deref().unwrap_or("unknown");
    let (text, truncated) = match outcome.body {
        FetchBody::Binary { size } => {
            let size = size.map_or_else(|| "unknown size".to_string(), |n| format!("{n} bytes"));
            return Ok(format!(
                "[binary omitted: {mime}, {size}, {}] (HTTP {})",
                outcome.final_url, outcome.status
            ));
        }
        FetchBody::Text { text, truncated } => (text, truncated),
    };
    let is_html = matches!(mime, "text/html" | "application/xhtml+xml");
    let (content, fallback) = match format {
        Format::Markdown | Format::Text if is_html => {
            let converted = html::to_markdown(text).await;
            let content = if format == Format::Text {
                strip_link_targets(&converted.text)
            } else {
                converted.text
            };
            (content, converted.fallback)
        }
        Format::Raw | Format::Markdown | Format::Text => (text, None),
    };
    let mut header = format!(
        "URL: {}\nStatus: {}\nContent-Type: {mime}\n",
        outcome.final_url, outcome.status
    );
    if let Some(why) = fallback {
        header.push_str(&format!("[{why} — showing extracted plain text]\n"));
    }
    if truncated {
        header.push_str("[download stopped at the byte cap — raise max_bytes for more]\n");
    }
    header.push('\n');
    header.push_str(&page(&content, offset)?);
    Ok(header)
}

/// One [`MAX_OUTPUT_BYTES`] page of `content` starting at byte `offset`
/// (snapped to a char boundary), with a pointer to the next page — the same
/// context budget every other host tool's output gets (ADR-0008).
fn page(content: &str, offset: usize) -> Result<String> {
    if offset > content.len() {
        bail!(
            "offset {offset} is past the end of the content ({} bytes)",
            content.len()
        );
    }
    let start = floor_boundary(content, offset);
    let end = floor_boundary(content, start.saturating_add(MAX_OUTPUT_BYTES));
    let mut out = content[start..end].to_string();
    if end < content.len() {
        out.push_str(&format!(
            "\n\n[page {start}..{end} of {} bytes — call again with offset={end} for more]",
            content.len()
        ));
    }
    Ok(out)
}

fn floor_boundary(s: &str, idx: usize) -> usize {
    let mut idx = idx.min(s.len());
    while !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Drop link and image targets from Markdown: `[text](url)` → `text`,
/// `![alt](url)` → `alt`. `text` format's whole point — prose without the
/// URL noise that can double a page's token count.
fn strip_link_targets(markdown: &str) -> String {
    static LINK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"!?\[([^\]]*)\]\([^)]*\)").expect("invariant: static regex compiles")
    });
    LINK.replace_all(markdown, "$1").into_owned()
}

#[cfg(test)]
mod tests;
