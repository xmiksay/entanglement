//! Generic OpenAI-compatible streaming client — hand-rolled over `reqwest`,
//! no SDK crate. One [`OpenAiLlm`] serves any provider that speaks the
//! `/chat/completions` wire format: **z.ai** (GLM models, entanglement's primary),
//! **OpenAI**, and **Ollama**'s `/v1` compat endpoint. The only differences
//! between them are config: base URL, whether a key is required, and the model
//! name — all injected by the host.
//!
//! Implements [`crate::Llm`] by POSTing to `/chat/completions` with
//! `stream: true` and parsing the Server-Sent-Events stream into [`LlmEvent`]s
//! (incremental text, assembled tool calls, usage).
//!
//! Split to stay under the project's file-size cap (#481, #745): this module
//! owns the client + transport; [`request`] owns request-body construction
//! (`Message` history → OpenAI wire); [`stream`] decodes the response into
//! events; [`sse`] owns SSE chunk parsing; [`think`] splits inline think tags.
//!
//! # Preset base URLs
//! - [`ZAI_CODING_PLAN_BASE`] — GLM Coding Plan (dedicated tier), entanglement default.
//! - [`ZAI_GENERAL_BASE`] — z.ai pay-as-you-go.
//! - [`OPENAI_BASE`] — OpenAI.
//! - [`OLLAMA_BASE`] — local Ollama (keyless).
//!
//! # Wire shape (OpenAI Chat Completions streaming)
//! Frames are `data: <json>\n\n`; the stream ends with `data: [DONE]`. Per chunk:
//! - `choices[0].delta.content`        → incremental text
//! - `choices[0].delta.tool_calls[]`   → per-index tool assembly (`id` +
//!   `function.name` on the first delta, `function.arguments` appended after)
//! - `choices[0].finish_reason`        → `"stop"` (text done) or `"tool_calls"`
//!   (the model wants to run tools; every assembled tool flushes as a
//!   validated [`LlmEvent::ToolCall`] once the stream ends — see
//!   `sse::flush_pending_tools`, #445)
//! - `usage` (final chunk)             → token counts
//!
//! Tool-result messages round-trip as `role: "tool"` **per call** — unlike
//! Anthropic, which merges consecutive results into one user turn (that's why
//! Anthropic keeps its own module). See ADR-0007 for why backends live outside
//! `entanglement-core`.

mod request;
mod sse;
mod stream;
#[cfg(test)]
mod tests;
mod think;

use crate::client::HttpClient;
use crate::{LimitsResolver, Llm, LlmRequest, LlmStream, MessageRole};
use async_trait::async_trait;
use sse::PendingTool;
use think::ThinkSplitter;

/// 429 `error.code` / `error.type` values that mean billing or quota, not a
/// rate limit (#982): waiting won't clear them, so the request fails on the
/// first attempt instead of parking the endpoint. z.ai's balance / quota /
/// plan group (`1113`, `1308`–`1321`; its rate limits are `1302`/`1305`) and
/// OpenAI's billing shapes — per both providers' error-code docs.
pub(crate) const NON_RETRYABLE_429: &[&str] = &[
    "1113",
    "1308",
    "1309",
    "1310",
    "1311",
    "1313",
    "1314",
    "1315",
    "1316",
    "1317",
    "1318",
    "1319",
    "1320",
    "1321",
    "insufficient_quota",
    "credit_balance_exhausted",
    "organization_spend_limit_exceeded",
    "project_spend_limit_exceeded",
    "organization_usage_limit_exceeded",
];

/// z.ai GLM Coding Plan (dedicated tier) — entanglement's default base URL.
pub const ZAI_CODING_PLAN_BASE: &str = "https://api.z.ai/api/coding/paas/v4";
/// z.ai general (pay-as-you-go) tier.
pub const ZAI_GENERAL_BASE: &str = "https://api.z.ai/api/paas/v4";
/// OpenAI.
pub const OPENAI_BASE: &str = "https://api.openai.com/v1";
/// Local Ollama (OpenAI-compatible `/v1`). Keyless.
pub const OLLAMA_BASE: &str = "http://localhost:11434/v1";

/// Streaming OpenAI-compatible client. `api_key = None` skips the
/// `Authorization` header (for keyless backends like local Ollama). Cheap to
/// clone (the HTTP client is `Arc`-shared internally); build one per session via
/// [`openai_factory`].
#[derive(Clone)]
pub struct OpenAiLlm {
    base_url: String,
    api_key: Option<String>,
    default_model: String,
    /// Resolves the endpoint's and the requested model's rate limits, per
    /// request (#550).
    limits: LimitsResolver,
    /// Whether to forward [`LlmRequest::cache_key`] as OpenAI's
    /// `prompt_cache_key` implicit-cache routing hint (#673). Catalog-gated
    /// per provider (`ProviderEntry::prompt_cache_key`) — off for endpoints
    /// not verified to tolerate the extra body field.
    send_prompt_cache_key: bool,
    /// Resolves the thinking handling ([`crate::ThinkingSpec`], ADR-0191) for
    /// whichever model a given request actually names, re-run per request
    /// rather than baked in at construction (#550) — an inline-tags model's
    /// `<think>` spans must be split from its spoken text even when the client
    /// was constructed for a different model.
    thinking_spec: crate::ThinkingSpecResolver,
    http: HttpClient,
}

impl OpenAiLlm {
    /// `api_key = None` sends no `Authorization` header (Ollama). A `Some` key is
    /// sent as `Bearer`. `limits` is consulted per request (#550).
    /// `thinking_spec` resolves the model's thinking handling per request
    /// (ADR-0191); `fixed_thinking_spec(ThinkingSpec::default())` keeps the
    /// pre-ADR-0191 behavior.
    pub fn new(
        base_url: impl Into<String>,
        api_key: Option<String>,
        default_model: impl Into<String>,
        limits: LimitsResolver,
        send_prompt_cache_key: bool,
        thinking_spec: crate::ThinkingSpecResolver,
        http: HttpClient,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            api_key,
            default_model: default_model.into(),
            limits,
            send_prompt_cache_key,
            thinking_spec,
            http,
        }
    }
}

/// Factory for one per-session [`OpenAiLlm`]. Pass the provider's base URL, an
/// optional key, the default model id, the rate-limit resolver
/// (`Catalog::limits_resolver`, or `fixed_limits`). `thinking_spec` resolves
/// the model's thinking handling per request (ADR-0191) —
/// `Catalog::thinking_spec_resolver(provider)` is the catalog-driven form.
pub fn openai_factory(
    base_url: impl Into<String>,
    api_key: Option<String>,
    default_model: impl Into<String>,
    limits: LimitsResolver,
    send_prompt_cache_key: bool,
    thinking_spec: crate::ThinkingSpecResolver,
    http: HttpClient,
) -> crate::LlmFactory {
    let llm = OpenAiLlm::new(
        base_url,
        api_key,
        default_model,
        limits,
        send_prompt_cache_key,
        thinking_spec,
        http,
    );
    std::sync::Arc::new(move || Box::new(llm.clone()) as Box<dyn Llm>)
}

#[async_trait]
impl Llm for OpenAiLlm {
    async fn stream(&mut self, req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        let model = req.model.unwrap_or(&self.default_model).to_string();
        // Resolved against *this* request's model, not baked in at
        // construction (#550) — a profile's `model:`-only pin can send a
        // request under a different model than `default_model`.
        let limits = (self.limits)(&model);
        let thinking = (self.thinking_spec)(&model);
        let think = match thinking.format {
            crate::ThinkingFormat::InlineTags => Some(ThinkSplitter::new()),
            crate::ThinkingFormat::Fields => None,
        };
        let body = request::build_body(
            &model,
            req.system,
            req.messages,
            req.tools,
            req.generation,
            req.cache_key.filter(|_| self.send_prompt_cache_key),
            thinking,
            req.trailing_notice.as_deref(),
        );
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));

        tracing::debug!(
            model = %model,
            base = %self.base_url,
            messages_count = req.messages.len(),
            tools_count = req.tools.len(),
            has_tool_role_messages = req.messages.iter().any(|m| m.role == MessageRole::Tool),
            "openai-compat request"
        );
        crate::client::log_request_body("openai", &body);

        let (response, guard) = self
            .http
            .execute_with_retry(
                &self.base_url,
                self.api_key.as_deref(),
                &model,
                limits,
                limits.estimate_tokens(&body),
                req.retry,
                NON_RETRYABLE_429,
                || {
                    let mut request = self.http.client().post(&url);
                    if let Some(key) = &self.api_key {
                        request = request.bearer_auth(key);
                    }
                    request.json(&body).send()
                },
            )
            .await
            .map_err(|e| match e {
                crate::client::RetryError::Permanent(e) => {
                    anyhow::anyhow!("openai-compat request failed: {e}")
                }
                crate::client::RetryError::Exhausted(attempts, e) => anyhow::anyhow!(
                    "openai-compat request failed after {} attempts: {e}",
                    attempts
                ),
                crate::client::RetryError::RateLimited => anyhow::anyhow!(
                    "openai-compat rate limited: gave up waiting for the endpoint to clear"
                ),
                crate::client::RetryError::HeaderTimeout(timeout, attempts) => anyhow::anyhow!(
                    "openai-compat request failed: no response headers within {timeout:?} \
                     after {attempts} attempt(s)"
                ),
            })?;

        if !response.status().is_success() {
            let status = response.status();
            let retry_after = crate::client::extract_retry_after_from_response(&response);
            let text = response.text().await.unwrap_or_default();
            tracing::error!(status = %status, response = %text, "openai-compat request failed");

            if status.as_u16() == 429 {
                if let Some(retry_after) = retry_after {
                    tracing::warn!(retry_after = ?retry_after, "rate limited, backing off");
                    return Err(anyhow::anyhow!(
                        "openai-compat rate limited, retry after {:?}: {text}",
                        retry_after
                    ));
                }
            }

            anyhow::bail!("openai-compat HTTP {status}: {text}");
        }

        // Forward the SSE body with a per-chunk idle-gap watchdog (#241): a long
        // healthy stream runs to completion, a hung one dies within the gap.
        let rx = crate::client::spawn_byte_stream(response, "openai-compat", guard);
        tracing::debug!(model = %model, base = %self.base_url, "openai-compat stream started");
        Ok(stream::decode(rx, think, model))
    }
}
