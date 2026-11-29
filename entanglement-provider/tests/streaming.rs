//! End-to-end streaming tests for the OpenAI-compatible client
//! ([`entanglement_provider::OpenAiLlm`]) driven against a hand-rolled local
//! mock HTTP server (no `mockito`/`wiremock` dependency — just a
//! `tokio::net::TcpListener` writing a raw HTTP/1.1 + SSE response).
//!
//! Covers the full path the unit tests in `src/openai.rs` can't: HTTP POST →
//! SSE frame parse → [`LlmEvent`] assembly, over the real `reqwest` transport.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use entanglement_provider::{
    fixed_limits, fixed_thinking_spec, ContentPart, HttpClient, OpenAiLlm, RateLimits, RetryConfig,
    SharedStateLocation, ThinkingFormat, ThinkingSpec,
};
use entanglement_provider::{Llm, LlmEvent, LlmRequest, Message};
use futures::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

// ── shared-state isolation (#551) ───────────────────────────────────────────

/// Every test in this binary drives `execute_with_retry` against a local mock
/// server, not a real endpoint — the cross-process shared endpoint state
/// (#523) is disabled per client (#743) so nothing writes real `.state`/`.lock`
/// files into the developer's actual `${data_dir}/entanglement/endpoints/`.
fn test_http_client() -> HttpClient {
    test_http_client_with(RetryConfig::default())
}

fn test_http_client_with(config: RetryConfig) -> HttpClient {
    HttpClient::with_shared_state(SharedStateLocation::Disabled, config).unwrap()
}

// ── mock server ─────────────────────────────────────────────────────────────

/// Read one HTTP request off `stream` (headers + any `Content-Length` body) so
/// the client finishes sending before we reply — otherwise a premature close
/// can surface as a write error on the client side.
async fn read_http_request(stream: &mut TcpStream) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    // Read until the end of headers.
    let header_end = loop {
        let n = stream.read(&mut tmp).await.expect("read request");
        if n == 0 {
            return buf; // peer closed
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
    };
    // Honor Content-Length so the whole POST body is drained.
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
    let content_len = headers
        .split("\r\n")
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while buf.len() < header_end + content_len {
        let n = stream.read(&mut tmp).await.expect("read body");
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    buf
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Wrap SSE `data:` frames (already `\n\n`-terminated by the caller) in a raw
/// HTTP/1.1 200 response.
fn sse_response(body: &str) -> Vec<u8> {
    format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}")
        .into_bytes()
}

/// Bind an ephemeral port and serve exactly one SSE response, then close.
/// Returns the base URL to hand to [`OpenAiLlm::new`].
async fn serve_sse_once(body: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let _ = read_http_request(&mut stream).await;
        stream
            .write_all(&sse_response(&body))
            .await
            .expect("write response");
        stream.flush().await.expect("flush");
    });
    format!("http://{addr}")
}

/// Bind an ephemeral port and serve one SSE response split into two raw
/// writes at `split_at` (a byte offset into `body`, not necessarily a char
/// boundary), with a flush + short sleep between them so the two halves are
/// near-certain to arrive as separate `reqwest` chunks — reproducing a network
/// chunk boundary landing mid multi-byte UTF-8 character (#443).
async fn serve_sse_split(body: String, split_at: usize) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let _ = read_http_request(&mut stream).await;
        let full = sse_response(&body);
        // `split_at` indexes into `body`; offset by the header length so it
        // still lands at the intended byte inside the SSE body.
        let header_len = full.len() - body.len();
        let cut = header_len + split_at;
        stream
            .write_all(&full[..cut])
            .await
            .expect("write first half");
        stream.flush().await.expect("flush first half");
        tokio::time::sleep(Duration::from_millis(20)).await;
        stream
            .write_all(&full[cut..])
            .await
            .expect("write second half");
        stream.flush().await.expect("flush second half");
    });
    format!("http://{addr}")
}

/// Assemble an SSE body from JSON chunk strings, appending the terminal
/// `[DONE]` sentinel.
fn sse_body(chunks: &[&str]) -> String {
    let mut out = String::new();
    for c in chunks {
        out.push_str("data: ");
        out.push_str(c);
        out.push_str("\n\n");
    }
    out.push_str("data: [DONE]\n\n");
    out
}

// ── request/collection helpers ──────────────────────────────────────────────

/// Drive one full turn against `base_url` and collect every streamed event
/// (failing on the first error item).
async fn collect_events(base_url: &str) -> Vec<LlmEvent> {
    let mut llm = OpenAiLlm::new(
        base_url,
        Some("test-key".into()),
        "glm-5.2",
        fixed_limits(RateLimits::default()),
        false,
        fixed_thinking_spec(ThinkingSpec::default()),
        test_http_client(),
    );
    let messages = vec![Message::user("hello")];
    let req = LlmRequest {
        system: "be helpful",
        model: None,
        messages: &messages,
        tools: &[],
        generation: None,
        cache_key: None,
        trailing_notice: None,
        retry: None,
    };
    let stream = llm.stream(req).await.expect("stream should start");
    stream
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(|r| r.expect("no error items expected"))
        .collect()
}

// ── tests ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn happy_path_streams_text_deltas_and_finish_with_usage() {
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"content":"Hel"}}]}"#,
        r#"{"choices":[{"delta":{"content":"lo, world"}}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        r#"{"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":3,"total_tokens":14}}"#,
    ]);
    let base_url = serve_sse_once(body).await;

    let events = collect_events(&base_url).await;

    let text: String = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "Hello, world");

    let finish = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::Finish { stop_reason, usage } => {
                Some((usage.input_tokens, usage.output_tokens, *stop_reason))
            }
            _ => None,
        })
        .expect("a Finish event");
    assert_eq!(
        finish,
        (
            Some(11),
            Some(3),
            Some(entanglement_provider::StopReason::EndTurn)
        )
    );
}

#[tokio::test]
async fn tool_call_stream_assembles_and_emits_tool_call() {
    // `id` + name on the first delta, arguments streamed across two more, then
    // `finish_reason: tool_calls` flushes the assembled call.
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"get_weather","arguments":"{\"city\":"}}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"Prague\"}"}}]}}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
    ]);
    let base_url = serve_sse_once(body).await;

    let events = collect_events(&base_url).await;

    let call = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ToolCall(tc) => Some(tc),
            _ => None,
        })
        .expect("a ToolCall event");
    assert_eq!(call.id, "call_1");
    assert_eq!(call.name, "get_weather");
    assert_eq!(call.input, r#"{"city":"Prague"}"#);

    assert!(
        events.iter().any(|e| matches!(e, LlmEvent::Finish { .. })),
        "stream must still terminate with Finish"
    );
}

#[tokio::test]
async fn tool_call_with_malformed_json_args_is_skipped_on_explicit_finish_reason() {
    // #445: the explicit `finish_reason: "tool_calls"` flush must apply the
    // same JSON-object validation as the no-finish-reason fallback — a call
    // whose streamed `arguments` never parse as a JSON object is dropped
    // instead of forwarded with malformed `input`, and with nothing valid
    // actually emitted this turn, `stop_reason` degrades (ADR-0118) instead
    // of falsely reporting a confident `ToolUse` stop.
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"get_weather","arguments":"not json"}}]}}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
    ]);
    let base_url = serve_sse_once(body).await;

    let events = collect_events(&base_url).await;

    assert!(
        !events.iter().any(|e| matches!(e, LlmEvent::ToolCall(_))),
        "malformed tool call must not be emitted: {events:?}"
    );
    let stop_reason = events.iter().find_map(|e| match e {
        LlmEvent::Finish { stop_reason, .. } => Some(*stop_reason),
        _ => None,
    });
    assert_eq!(
        stop_reason,
        Some(None),
        "no valid tool call emitted ⇒ stop_reason degrades instead of a confident ToolUse"
    );
}

// ── rate-limit / retry path (per endpoint) ──────────────────────────────────
//
// A 429 is "wait your turn", not a failure: the client parks the endpoint and
// retries **until it clears**, never surfacing it as an error. These tests
// drive a `[429, ok]` mock and assert the client rides past the 429 to the good
// stream. A tiny-429-backoff test config keeps the retry wait from dominating
// wall-clock. `retryable_500_then_success` drives
// the *bounded* 5xx retry path with a two-response mock (500 then a good stream).

/// Bind an ephemeral port and serve `responses` in order, one per accepted
/// connection (reqwest opens a fresh connection per attempt with `Connection:
/// close`), then stop. Lets a test drive the retry loop deterministically.
async fn serve_raw_seq(responses: Vec<Vec<u8>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        for response in responses {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let _ = read_http_request(&mut stream).await;
            let _ = stream.write_all(&response).await;
            let _ = stream.flush().await;
        }
    });
    format!("http://{addr}")
}

/// A retry config with a tiny 429 schedule, so a `[429, ok]` sequence
/// retries near-instantly instead of on the production ≈5s→10min ramp.
fn fast_rate_limit_config() -> RetryConfig {
    RetryConfig {
        rate_limit_initial_backoff: Duration::from_millis(10),
        rate_limit_max_backoff: Duration::from_millis(50),
        ..RetryConfig::default()
    }
}

/// Drive one turn with a custom retry `config` and collect every streamed event.
async fn collect_events_with(base_url: &str, config: RetryConfig) -> Vec<LlmEvent> {
    let mut llm = OpenAiLlm::new(
        base_url,
        Some("k".into()),
        "glm-5.2",
        fixed_limits(RateLimits::default()),
        false,
        fixed_thinking_spec(ThinkingSpec::default()),
        test_http_client_with(config),
    );
    let messages = vec![Message::user("hi")];
    let req = LlmRequest {
        system: "s",
        model: None,
        messages: &messages,
        tools: &[],
        generation: None,
        cache_key: None,
        trailing_notice: None,
        retry: None,
    };
    let stream = llm
        .stream(req)
        .await
        .expect("stream should start after retrying past the 429");
    stream
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(|r| r.expect("no error items expected"))
        .collect()
}

fn streamed_text(events: &[LlmEvent]) -> String {
    events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn rate_limit_429_without_retry_after_retries_until_clear() {
    // A headerless 429 must NOT surface as an error — it parks the endpoint and
    // is retried until the next response succeeds.
    let err429 = b"HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":\"slow down\"}".to_vec();
    let ok = sse_response(&sse_body(&[
        r#"{"choices":[{"delta":{"content":"recovered"}}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
    ]));
    let base_url = serve_raw_seq(vec![err429, ok]).await;

    let events = collect_events_with(&base_url, fast_rate_limit_config()).await;
    assert_eq!(
        streamed_text(&events),
        "recovered",
        "a headerless 429 should be retried until the stream succeeds"
    );
}

#[tokio::test]
async fn rate_limit_429_honors_retry_after_then_succeeds() {
    // A server `Retry-After: 1` steers the wait (≈1s, overriding the tiny test
    // backoff) and the client then rides past to the good stream.
    let err429 = b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":\"rate limited\"}".to_vec();
    let ok = sse_response(&sse_body(&[
        r#"{"choices":[{"delta":{"content":"ok"}}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
    ]));
    let base_url = serve_raw_seq(vec![err429, ok]).await;

    let start = std::time::Instant::now();
    let events = collect_events_with(&base_url, fast_rate_limit_config()).await;
    assert!(
        start.elapsed() >= Duration::from_millis(900),
        "the server Retry-After: 1 wait should be honored, elapsed {:?}",
        start.elapsed()
    );
    assert_eq!(streamed_text(&events), "ok");
}

#[tokio::test]
async fn huge_retry_after_does_not_park_a_sibling_caller_for_the_full_duration() {
    // #547: a server `Retry-After: 3600` must not park every *other* caller of
    // this endpoint for an hour — the endpoint-wide cool-down every caller
    // waits on is clamped to `rate_limit_max_backoff`, even though the
    // offending caller's own give-up decision still honors the raw value.
    let huge_429 = b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3600\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":\"slow down\"}".to_vec();
    let ok = sse_response(&ok_body());
    let base_url = serve_raw_seq(vec![huge_429, ok]).await;

    let config = RetryConfig {
        rate_limit_max_backoff: Duration::from_millis(50),
        rate_limit_max_elapsed: Duration::from_millis(200),
        ..RetryConfig::default()
    };
    let http = test_http_client_with(config);
    let messages = vec![Message::user("hi")];
    let req = || LlmRequest {
        system: "s",
        model: None,
        messages: &messages,
        tools: &[],
        generation: None,
        cache_key: None,
        trailing_notice: None,
        retry: None,
    };

    // Caller A hits the 429 and gives up well within its own
    // `rate_limit_max_elapsed` budget — driving the endpoint's cool-down to
    // be set to the raw (huge) `Retry-After` before clamping.
    let mut llm_a = OpenAiLlm::new(
        base_url.as_str(),
        Some("k".into()),
        "glm-5.2",
        fixed_limits(RateLimits::default()),
        false,
        fixed_thinking_spec(ThinkingSpec::default()),
        http.clone(),
    );
    let _ = tokio::time::timeout(Duration::from_secs(2), llm_a.stream(req()))
        .await
        .expect("caller A must give up well within its own budget, not hang");

    // Caller B, a fresh request to the *same* endpoint (same base URL + key,
    // so the same limiter), must not be parked for anywhere near the
    // raw 3600s `Retry-After` — only up to the clamped `rate_limit_max_backoff`.
    let mut llm_b = OpenAiLlm::new(
        base_url.as_str(),
        Some("k".into()),
        "glm-5.2",
        fixed_limits(RateLimits::default()),
        false,
        fixed_thinking_spec(ThinkingSpec::default()),
        http,
    );
    let start = Instant::now();
    let events = tokio::time::timeout(Duration::from_secs(2), llm_b.stream(req()))
        .await
        .expect("a sibling caller must not be parked for anywhere near the raw Retry-After")
        .expect("stream should start once the clamped cool-down clears")
        .collect::<Vec<_>>()
        .await;
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "the endpoint-wide park must be clamped to rate_limit_max_backoff, not \
         the raw Retry-After — elapsed {:?}",
        start.elapsed()
    );
    assert!(events.iter().all(|r| r.is_ok()));
}

#[tokio::test]
async fn billing_429_fails_fast_and_does_not_park_the_endpoint() {
    // #982: z.ai's "insufficient balance" 429 never clears by waiting. It must
    // fail the request on the first attempt with the provider's message, and
    // leave the endpoint unparked for a sibling caller.
    let billing_429 = b"HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":{\"code\":\"1113\",\"message\":\"Insufficient balance or no resource package. Please recharge.\"}}".to_vec();
    let ok = sse_response(&ok_body());
    let base_url = serve_raw_seq(vec![billing_429, ok]).await;

    // The default schedule: a retry would wait ≈5s, a park ≈5s for B.
    let http = test_http_client();
    let messages = vec![Message::user("hi")];
    let req = || LlmRequest {
        system: "s",
        model: None,
        messages: &messages,
        tools: &[],
        generation: None,
        cache_key: None,
        trailing_notice: None,
        retry: None,
    };
    let llm = || {
        OpenAiLlm::new(
            base_url.as_str(),
            Some("k".into()),
            "glm-5.2",
            fixed_limits(RateLimits::default()),
            false,
            fixed_thinking_spec(ThinkingSpec::default()),
            http.clone(),
        )
    };

    let start = Instant::now();
    let err = match tokio::time::timeout(Duration::from_secs(2), llm().stream(req()))
        .await
        .expect("a billing 429 must fail fast, not retry")
    {
        Ok(_) => panic!("a billing 429 must fail the request"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("429"), "{err}");
    assert!(err.contains("Insufficient balance"), "{err}");

    // Caller B on the same endpoint (same limiter) is admitted at once.
    let events = tokio::time::timeout(Duration::from_secs(2), llm().stream(req()))
        .await
        .expect("the endpoint must not be parked by a billing 429")
        .expect("stream should start")
        .collect::<Vec<_>>()
        .await;
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "no retry and no park, elapsed {:?}",
        start.elapsed()
    );
    assert!(events.iter().all(|r| r.is_ok()));
}

#[tokio::test]
async fn zai_rate_limit_429_code_still_parks_and_retries() {
    // z.ai's own rate-limit code (`1302`) is a plain 429: it keeps the
    // park-and-retry path, unlike its billing codes (#982).
    let rate_429 = b"HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":{\"code\":\"1302\",\"message\":\"Rate limit reached for requests\"}}".to_vec();
    let base_url = serve_raw_seq(vec![rate_429, sse_response(&ok_body())]).await;

    let events = collect_events_with(&base_url, fast_rate_limit_config()).await;
    assert_eq!(streamed_text(&events), "ok");
}

#[tokio::test]
async fn retryable_500_then_success_retries_and_streams() {
    // #193/#217: a 500 *response* (not a reqwest::Error) is now classified inside
    // the retry loop and retried per endpoint. The first connection gets a 500,
    // the retry gets a clean SSE stream.
    let err500 = b"HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":\"boom\"}".to_vec();
    let ok = sse_response(&sse_body(&[
        r#"{"choices":[{"delta":{"content":"recovered"}}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
    ]));
    let base_url = serve_raw_seq(vec![err500, ok]).await;

    // Default retry config (5 attempts, 200ms initial backoff) retries the 500.
    let events = collect_events(&base_url).await;
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        text, "recovered",
        "the retry should surface the good stream"
    );
}

// ── multi-byte UTF-8 split across a network chunk boundary (#443) ──────────

#[tokio::test]
async fn text_delta_survives_multibyte_char_split_across_chunks() {
    // "🎉" (U+1F389) is 4 bytes; split the raw response so the boundary falls
    // inside the emoji, exactly like an arbitrary TCP/HTTP-chunk boundary.
    let body = sse_body(&[r#"{"choices":[{"delta":{"content":"party 🎉 time"}}]}"#]);
    let emoji_byte_offset = body.find('🎉').expect("emoji present in body");
    let split_at = emoji_byte_offset + 2; // inside the 4-byte sequence

    let base_url = serve_sse_split(body, split_at).await;
    let events = collect_events(&base_url).await;

    let text: String = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "party 🎉 time");
    assert!(
        !text.contains('\u{FFFD}'),
        "split emoji must reassemble losslessly, got {text:?}"
    );
}

#[tokio::test]
async fn tool_call_argument_survives_multibyte_char_split_across_chunks() {
    // A non-ASCII value ("Curaçao") inside the streamed `function.arguments`
    // fragment, split mid-character across the raw chunk boundary.
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"get_weather","arguments":"{\"city\": \"Curaçao\"}"}}]}}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
    ]);
    let c_cedilla_offset = body.find('ç').expect("ç present in body");
    let split_at = c_cedilla_offset + 1; // inside the 2-byte sequence

    let base_url = serve_sse_split(body, split_at).await;
    let events = collect_events(&base_url).await;

    let call = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ToolCall(tc) => Some(tc),
            _ => None,
        })
        .expect("a ToolCall event, not dropped as malformed JSON");
    assert_eq!(call.input, r#"{"city": "Curaçao"}"#);
}

// ── per-model concurrency admission (#521) ──────────────────────────────────
//
// z.ai enforces concurrency per *model*, not just per endpoint — GLM-4.7-Flash
// allows only 1 in-flight stream, GLM-5.2 allows 5, on the same base URL/key.
// The per-model semaphore permit is held for the whole streamed body exactly
// like the endpoint-wide one, so a second caller of a model already at its
// cap must not even open its TCP connection until the first's stream ends.
// These tests drive that over the real transport (unlike the semaphore-level
// unit tests in `src/client/tests.rs`), asserting on *when the mock server
// sees each connection arrive*.

/// A limits resolver capping every model at `cap` in flight, endpoint at
/// its defaults.
fn model_cap(cap: usize) -> entanglement_provider::LimitsResolver {
    Arc::new(move |_: &str| entanglement_provider::RequestLimits {
        endpoint: RateLimits::default(),
        model: RateLimits {
            concurrency: Some(cap),
            ..RateLimits::default()
        },
    })
}

/// Serve exactly `n` connections **one at a time**: `listener.accept()` for
/// the next connection only happens after the previous one's response has
/// been written and its socket dropped (closing the stream). Records each
/// connection's accept time so a test can assert on the gap between them.
async fn serve_sequential_with_delay(
    body: String,
    n: usize,
    delay_before_first: Duration,
) -> (String, Arc<StdMutex<Vec<Instant>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let accept_times = Arc::new(StdMutex::new(Vec::new()));
    let times = accept_times.clone();
    tokio::spawn(async move {
        for i in 0..n {
            let (mut stream, _) = listener.accept().await.expect("accept");
            times.lock().unwrap().push(Instant::now());
            let _ = read_http_request(&mut stream).await;
            if i == 0 {
                tokio::time::sleep(delay_before_first).await;
            }
            let _ = stream.write_all(&sse_response(&body)).await;
            let _ = stream.flush().await;
            // `stream` drops at the end of this iteration, closing the
            // socket — the client's streamed body (and held permit) ends
            // here, before the next connection is even accepted.
        }
    });
    (format!("http://{addr}"), accept_times)
}

/// Serve `n` connections **concurrently**: every connection is accepted and
/// handled by its own task, so two in-flight streams never block each
/// other's TCP-level admission (only their respective semaphores do).
async fn serve_concurrent(bodies_and_delays: Vec<(String, Duration)>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        for (body, delay) in bodies_and_delays {
            let (mut stream, _) = listener.accept().await.expect("accept");
            tokio::spawn(async move {
                let _ = read_http_request(&mut stream).await;
                tokio::time::sleep(delay).await;
                let _ = stream.write_all(&sse_response(&body)).await;
                let _ = stream.flush().await;
            });
        }
    });
    format!("http://{addr}")
}

fn ok_body() -> String {
    sse_body(&[
        r#"{"choices":[{"delta":{"content":"ok"}}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
    ])
}

#[tokio::test]
async fn per_model_concurrency_cap_serializes_two_calls_to_the_same_model() {
    // GLM-4.7-Flash's documented cap is 1: a second concurrent call to the
    // *same* model must queue behind the first, not race it.
    let delay = Duration::from_millis(300);
    let (base_url, accept_times) = serve_sequential_with_delay(ok_body(), 2, delay).await;

    let http = test_http_client();
    let mut llm_a = OpenAiLlm::new(
        base_url.as_str(),
        Some("k".into()),
        "glm-4.7-flash",
        model_cap(1),
        false,
        fixed_thinking_spec(ThinkingSpec::default()),
        http.clone(),
    );
    let mut llm_b = OpenAiLlm::new(
        base_url.as_str(),
        Some("k".into()),
        "glm-4.7-flash",
        model_cap(1),
        false,
        fixed_thinking_spec(ThinkingSpec::default()),
        http,
    );
    let messages = vec![Message::user("hi")];
    let req = || LlmRequest {
        system: "s",
        model: None,
        messages: &messages,
        tools: &[],
        generation: None,
        cache_key: None,
        trailing_notice: None,
        retry: None,
    };

    let (a, b) = tokio::join!(
        async {
            llm_a
                .stream(req())
                .await
                .expect("a starts")
                .collect::<Vec<_>>()
                .await
        },
        async {
            llm_b
                .stream(req())
                .await
                .expect("b starts")
                .collect::<Vec<_>>()
                .await
        },
    );
    assert!(a.iter().all(|r| r.is_ok()) && b.iter().all(|r| r.is_ok()));

    let times = accept_times.lock().unwrap().clone();
    assert_eq!(times.len(), 2, "both calls must eventually connect");
    let gap = times[1].duration_since(times[0]);
    assert!(
        gap >= delay - Duration::from_millis(50),
        "the second Flash call must not connect until the first's stream \
         (holding the model=1 permit) finished, gap={gap:?}"
    );
}

#[tokio::test]
async fn model_concurrency_resolves_the_requests_model_not_the_clients_default() {
    // #550: a profile's `model:` set without `provider:` sends a request whose
    // `LlmRequest::model` diverges from the client's own `default_model` (the
    // documented request-level fallback — `Agent::model_pin` returns
    // `None` so `SetAgent` never rebinds the client to a fresh backend). Both
    // clients below are constructed with `default_model = "glm-5.2"` (cap 5)
    // but every actual request asks for `"glm-4.7-flash"` (cap 1) — proving
    // the per-model cap tracks the *request's* model, not whatever the client
    // happened to be built with. Before #550 the cap was resolved once at
    // construction from `default_model`, so this would have (wrongly) used
    // cap 5 and let both calls race instead of serializing.
    let delay = Duration::from_millis(300);
    let (base_url, accept_times) = serve_sequential_with_delay(ok_body(), 2, delay).await;

    let resolver: entanglement_provider::LimitsResolver =
        Arc::new(|model: &str| entanglement_provider::RequestLimits {
            endpoint: RateLimits::default(),
            model: RateLimits {
                concurrency: match model {
                    "glm-4.7-flash" => Some(1),
                    "glm-5.2" => Some(5),
                    _ => None,
                },
                ..RateLimits::default()
            },
        });
    let http = test_http_client();
    let mut llm_a = OpenAiLlm::new(
        base_url.as_str(),
        Some("k".into()),
        "glm-5.2",
        resolver.clone(),
        false,
        fixed_thinking_spec(ThinkingSpec::default()),
        http.clone(),
    );
    let mut llm_b = OpenAiLlm::new(
        base_url.as_str(),
        Some("k".into()),
        "glm-5.2",
        resolver,
        false,
        fixed_thinking_spec(ThinkingSpec::default()),
        http,
    );
    let messages = vec![Message::user("hi")];
    let req = || LlmRequest {
        system: "s",
        model: Some("glm-4.7-flash"),
        messages: &messages,
        tools: &[],
        generation: None,
        cache_key: None,
        trailing_notice: None,
        retry: None,
    };

    let (a, b) = tokio::join!(
        async {
            llm_a
                .stream(req())
                .await
                .expect("a starts")
                .collect::<Vec<_>>()
                .await
        },
        async {
            llm_b
                .stream(req())
                .await
                .expect("b starts")
                .collect::<Vec<_>>()
                .await
        },
    );
    assert!(a.iter().all(|r| r.is_ok()) && b.iter().all(|r| r.is_ok()));

    let times = accept_times.lock().unwrap().clone();
    assert_eq!(times.len(), 2, "both calls must eventually connect");
    let gap = times[1].duration_since(times[0]);
    assert!(
        gap >= delay - Duration::from_millis(50),
        "the request's model (flash, cap 1) must govern admission even though \
         the client's default_model (glm-5.2, cap 5) differs, gap={gap:?}"
    );
}

#[tokio::test]
async fn per_model_concurrency_is_independent_across_models_on_one_endpoint() {
    // The mixed-model scenario: GLM-4.7-Flash (cap 1)
    // occupies its one slot for `delay`, but a concurrent GLM-5.2 (cap 5) call
    // on the *same endpoint* must not wait behind it.
    let delay = Duration::from_millis(300);
    let base_url = serve_concurrent(vec![
        (ok_body(), delay),                    // the Flash call
        (ok_body(), Duration::from_millis(0)), // the GLM-5.2 call
    ])
    .await;

    let http = test_http_client();
    let mut flash = OpenAiLlm::new(
        base_url.as_str(),
        Some("k".into()),
        "glm-4.7-flash",
        model_cap(1),
        false,
        fixed_thinking_spec(ThinkingSpec::default()),
        http.clone(),
    );
    let mut glm52 = OpenAiLlm::new(
        base_url.as_str(),
        Some("k".into()),
        "glm-5.2",
        model_cap(5),
        false,
        fixed_thinking_spec(ThinkingSpec::default()),
        http,
    );
    let messages = vec![Message::user("hi")];
    let req = || LlmRequest {
        system: "s",
        model: None,
        messages: &messages,
        tools: &[],
        generation: None,
        cache_key: None,
        trailing_notice: None,
        retry: None,
    };

    let flash_events = flash.stream(req()).await.expect("flash starts");
    let start = Instant::now();
    let glm52_events = glm52.stream(req()).await.expect("glm-5.2 starts");
    let (_flash, glm52_result) = tokio::join!(
        flash_events.collect::<Vec<_>>(),
        glm52_events.collect::<Vec<_>>(),
    );
    assert!(glm52_result.iter().all(|r| r.is_ok()));
    assert!(
        start.elapsed() < delay / 2,
        "GLM-5.2 must complete promptly, not wait behind Flash's in-flight \
         call — elapsed {:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn absent_model_cap_admits_solely_through_the_endpoint_cap() {
    // A model with no catalog `limits` entry
    // must behave byte-identically to pre-#521: two concurrent calls admit
    // together, bounded only by the (generous, default) endpoint cap.
    let delay = Duration::from_millis(200);
    let base_url = serve_concurrent(vec![(ok_body(), delay), (ok_body(), delay)]).await;

    let http = test_http_client();
    let mut llm_a = OpenAiLlm::new(
        base_url.as_str(),
        Some("k".into()),
        "glm-4.6",
        fixed_limits(RateLimits::default()), // no per-model cap
        false,
        fixed_thinking_spec(ThinkingSpec::default()),
        http.clone(),
    );
    let mut llm_b = OpenAiLlm::new(
        base_url.as_str(),
        Some("k".into()),
        "glm-4.6",
        fixed_limits(RateLimits::default()),
        false,
        fixed_thinking_spec(ThinkingSpec::default()),
        http,
    );
    let messages = vec![Message::user("hi")];
    let req = || LlmRequest {
        system: "s",
        model: None,
        messages: &messages,
        tools: &[],
        generation: None,
        cache_key: None,
        trailing_notice: None,
        retry: None,
    };

    let start = Instant::now();
    let (a, b) = tokio::join!(
        async {
            llm_a
                .stream(req())
                .await
                .expect("a starts")
                .collect::<Vec<_>>()
                .await
        },
        async {
            llm_b
                .stream(req())
                .await
                .expect("b starts")
                .collect::<Vec<_>>()
                .await
        },
    );
    assert!(a.iter().all(|r| r.is_ok()) && b.iter().all(|r| r.is_ok()));
    assert!(
        start.elapsed() < delay * 2,
        "two calls with no per-model cap must run concurrently, not \
         serialize — elapsed {:?}",
        start.elapsed()
    );
}

// ── permit release after the connection stays open past `[DONE]` (#552) ────

#[tokio::test]
async fn endpoint_permit_frees_promptly_when_a_keep_alive_proxy_holds_the_body_open() {
    // A keep-alive proxy can hold the connection open after `[DONE]` without
    // ever sending another byte. The consumer (`OpenAiLlm`'s SSE loop) sees
    // `[DONE]`, stops reading, and returns — but before #552 the endpoint's
    // concurrency permit was held by a detached pump task that only noticed
    // on its *next* chunk-send attempt or the 120s idle timeout, neither of
    // which the held-open, byte-silent connection ever triggers. Assert the
    // permit is free again almost immediately, not "eventually".
    let body = sse_body(&[r#"{"choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}]}"#]);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let _ = read_http_request(&mut stream).await;
        // Chunked framing (no `Content-Length`, no `Connection: close`) with
        // the SSE body as one chunk, but no terminating `0\r\n\r\n` — the
        // client has no way to know the body is complete except by waiting
        // for bytes that (in this test) never come.
        let head =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
        let framed = format!("{:x}\r\n{body}\r\n", body.len());
        stream.write_all(head.as_bytes()).await.expect("write head");
        stream
            .write_all(framed.as_bytes())
            .await
            .expect("write chunk");
        stream.flush().await.expect("flush");
        tokio::time::sleep(Duration::from_secs(2)).await;
        // `stream` drops here, well after the assertion below has already run.
    });
    let base_url = format!("http://{addr}");

    let http = test_http_client();
    let mut llm = OpenAiLlm::new(
        base_url.as_str(),
        Some("test-key".into()),
        "glm-5.2",
        fixed_limits(RateLimits {
            concurrency: Some(1),
            ..RateLimits::default()
        }),
        false,
        fixed_thinking_spec(ThinkingSpec::default()),
        http.clone(),
    );
    let messages = vec![Message::user("hello")];
    let req = LlmRequest {
        system: "be helpful",
        model: None,
        messages: &messages,
        tools: &[],
        generation: None,
        cache_key: None,
        trailing_notice: None,
        retry: None,
    };
    let stream = llm.stream(req).await.expect("stream should start");
    let events: Vec<_> = stream.collect().await;
    assert!(events.iter().all(|r| r.is_ok()));

    // Give the pump task's `tokio::select!` a moment to notice the dropped
    // receiver — near-instant, nowhere close to the 120s idle timeout.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        http.throttle_status().is_none(),
        "the endpoint's concurrency permit must be released promptly, not held \
         while the connection sits open past [DONE]"
    );
}

// ── inline think-tags end to end (ADR-0191) ─────────────────────────────────

/// Serve `responses` in order, capturing each request's raw bytes (headers +
/// body), so a test can assert on what the client actually sent back.
async fn serve_capture_seq(
    responses: Vec<Vec<u8>>,
    captured: Arc<StdMutex<Vec<Vec<u8>>>>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        for response in responses {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let raw = read_http_request(&mut stream).await;
            captured.lock().unwrap().push(raw);
            let _ = stream.write_all(&response).await;
            let _ = stream.flush().await;
        }
    });
    format!("http://{addr}")
}

fn inline_thinking_spec() -> ThinkingSpec {
    ThinkingSpec {
        format: ThinkingFormat::InlineTags,
        replay: false,
        ..ThinkingSpec::default()
    }
}

#[tokio::test]
async fn inline_think_stream_routes_reasoning_and_captures_a_block() {
    // A parser-less qwen3.5-style stream: thinking arrives inline in
    // `content`. With `thinking_format: inline_tags`, the span streams as
    // Reasoning (never Text), the spoken answer as Text, and the round ends
    // with one persisted `ContentPart::Reasoning` block.
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"content":"<think>"}}]}"#,
        r#"{"choices":[{"delta":{"content":"planning the edit"}}]}"#,
        r#"{"choices":[{"delta":{"content":"</think>"}}]}"#,
        r#"{"choices":[{"delta":{"content":"Done."}}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
    ]);
    let captured: Arc<StdMutex<Vec<Vec<u8>>>> = Arc::new(StdMutex::new(Vec::new()));
    let base_url = serve_capture_seq(vec![sse_response(&body)], captured.clone()).await;

    let mut llm = OpenAiLlm::new(
        base_url.as_str(),
        Some("k".into()),
        "qwen3.5",
        fixed_limits(RateLimits::default()),
        false,
        fixed_thinking_spec(inline_thinking_spec()),
        test_http_client(),
    );
    let messages = vec![Message::user("fix it")];
    let req = LlmRequest {
        system: "s",
        model: None,
        messages: &messages,
        tools: &[],
        generation: None,
        cache_key: None,
        trailing_notice: None,
        retry: None,
    };
    let events: Vec<_> = llm
        .stream(req)
        .await
        .expect("stream")
        .map(|r| r.expect("ok"))
        .collect()
        .await;

    let reasoning: String = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::Reasoning(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reasoning, "planning the edit");
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "Done.");
    // The captured block — what a later request replays (or, with replay off,
    // drops) — arrives on the stream before `Finish`.
    assert!(events.iter().any(|e| matches!(
        e,
        LlmEvent::ContentBlock(ContentPart::Reasoning { provider, .. }) if provider == "openai"
    )));
    assert!(matches!(events.last(), Some(LlmEvent::Finish { .. })));
}

#[tokio::test]
async fn second_request_never_carries_thinking_back_to_an_inline_model() {
    // The full qwen3.5 breakage loop: round 1 answers with inline thinking,
    // the history commits text + a captured Reasoning block, round 2 sends
    // that history back. With the flag on and replay off, the second request
    // body contains neither the think-span text nor any reasoning field.
    let round1 = sse_body(&[
        r#"{"choices":[{"delta":{"content":"<think>inner deliberation</think>"}}]}"#,
        r#"{"choices":[{"delta":{"content":"Fixed."}}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
    ]);
    let round2 = sse_body(&[r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#]);
    let captured: Arc<StdMutex<Vec<Vec<u8>>>> = Arc::new(StdMutex::new(Vec::new()));
    let base_url = serve_capture_seq(
        vec![sse_response(&round1), sse_response(&round2)],
        captured.clone(),
    )
    .await;

    let mut llm = OpenAiLlm::new(
        base_url.as_str(),
        Some("k".into()),
        "qwen3.5",
        fixed_limits(RateLimits::default()),
        false,
        fixed_thinking_spec(inline_thinking_spec()),
        test_http_client(),
    );
    // Round 1: just the prompt.
    let msgs1 = vec![Message::user("fix it")];
    let req1 = LlmRequest {
        system: "s",
        model: None,
        messages: &msgs1,
        tools: &[],
        generation: None,
        cache_key: None,
        trailing_notice: None,
        retry: None,
    };
    let events: Vec<_> = llm
        .stream(req1)
        .await
        .expect("stream 1")
        .map(|r| r.expect("ok"))
        .collect()
        .await;
    assert!(events
        .iter()
        .any(|e| matches!(e, LlmEvent::ContentBlock(ContentPart::Reasoning { .. }))));

    // Round 2: the history the turn loop would have committed — spoken text
    // plus the captured block, plus the next user prompt.
    let history = vec![
        Message::user("fix it"),
        Message::assistant_content(
            vec![
                ContentPart::Reasoning {
                    provider: "openai".into(),
                    text: "inner deliberation".into(),
                    data: serde_json::json!({"format": "inline_tags", "model": "qwen3.5"}),
                },
                ContentPart::text("Fixed."),
            ],
            vec![],
        ),
        Message::user("thanks"),
    ];
    let req2 = LlmRequest {
        system: "s",
        model: None,
        messages: &history,
        tools: &[],
        generation: None,
        cache_key: None,
        trailing_notice: None,
        retry: None,
    };
    let _ = llm
        .stream(req2)
        .await
        .expect("stream 2")
        .collect::<Vec<_>>()
        .await;

    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let second = String::from_utf8_lossy(&requests[1]).to_string();
    assert!(
        !second.contains("inner deliberation"),
        "thinking must not be sent back: {second}"
    );
    assert!(
        !second.contains("<think>"),
        "think tags must not be sent back: {second}"
    );
    assert!(
        !second.contains("reasoning_content"),
        "replay is off — no reasoning field: {second}"
    );
    // The spoken answer itself does ride, as ordinary assistant text.
    assert!(second.contains("Fixed."));
}

fn fields_thinking_spec(replay: bool) -> ThinkingSpec {
    ThinkingSpec {
        format: ThinkingFormat::Fields,
        replay,
        ..ThinkingSpec::default()
    }
}

#[tokio::test]
async fn fields_reasoning_stream_captures_a_block() {
    // ADR-0200: a qwen-derivative server (`thinking_format: fields`, the
    // default) streams structured `delta.reasoning_content` — those already
    // routed to `LlmEvent::Reasoning` for display, but nothing minted a
    // persisted block, so the next request re-sent the assistant turn
    // without the reasoning the server generated and KV-cached. Capture must
    // be unconditional (`replay: false` here), mirroring the inline-tags path.
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"reasoning_content":"let's "}}]}"#,
        r#"{"choices":[{"delta":{"reasoning_content":"think"}}]}"#,
        r#"{"choices":[{"delta":{"content":"Done."}}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
    ]);
    let captured: Arc<StdMutex<Vec<Vec<u8>>>> = Arc::new(StdMutex::new(Vec::new()));
    let base_url = serve_capture_seq(vec![sse_response(&body)], captured.clone()).await;

    let mut llm = OpenAiLlm::new(
        base_url.as_str(),
        Some("k".into()),
        "qwen-fields",
        fixed_limits(RateLimits::default()),
        false,
        fixed_thinking_spec(fields_thinking_spec(false)),
        test_http_client(),
    );
    let messages = vec![Message::user("fix it")];
    let req = LlmRequest {
        system: "s",
        model: None,
        messages: &messages,
        tools: &[],
        generation: None,
        cache_key: None,
        trailing_notice: None,
        retry: None,
    };
    let events: Vec<_> = llm
        .stream(req)
        .await
        .expect("stream")
        .map(|r| r.expect("ok"))
        .collect()
        .await;

    let reasoning: String = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::Reasoning(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reasoning, "let's think");
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "Done.");
    let block = events.iter().find_map(|e| match e {
        LlmEvent::ContentBlock(ContentPart::Reasoning { provider, text, .. }) => {
            Some((provider.as_str(), text.as_str()))
        }
        _ => None,
    });
    assert_eq!(block, Some(("openai", "let's think")));
    assert!(matches!(events.last(), Some(LlmEvent::Finish { .. })));
}

#[tokio::test]
async fn second_request_replays_fields_reasoning_byte_identical_when_on() {
    // Fix A's golden: the captured Fields-format block replays as the
    // assistant message's `reasoning_content` field byte-identical to what
    // streamed (concatenated deltas, no reformatting) — only when
    // `replay_thinking` is on (ADR-0160's per-model gate).
    let round1 = sse_body(&[
        r#"{"choices":[{"delta":{"reasoning_content":"step one "}}]}"#,
        r#"{"choices":[{"delta":{"reasoning_content":"step two"}}]}"#,
        r#"{"choices":[{"delta":{"content":"Fixed."},"finish_reason":"stop"}]}"#,
    ]);
    let round2 = sse_body(&[r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#]);
    let captured: Arc<StdMutex<Vec<Vec<u8>>>> = Arc::new(StdMutex::new(Vec::new()));
    let base_url = serve_capture_seq(
        vec![sse_response(&round1), sse_response(&round2)],
        captured.clone(),
    )
    .await;

    let mut llm = OpenAiLlm::new(
        base_url.as_str(),
        Some("k".into()),
        "qwen-fields",
        fixed_limits(RateLimits::default()),
        false,
        fixed_thinking_spec(fields_thinking_spec(true)),
        test_http_client(),
    );
    let msgs1 = vec![Message::user("fix it")];
    let req1 = LlmRequest {
        system: "s",
        model: None,
        messages: &msgs1,
        tools: &[],
        generation: None,
        cache_key: None,
        trailing_notice: None,
        retry: None,
    };
    let events: Vec<_> = llm
        .stream(req1)
        .await
        .expect("stream 1")
        .map(|r| r.expect("ok"))
        .collect()
        .await;
    let block_text = events.iter().find_map(|e| match e {
        LlmEvent::ContentBlock(ContentPart::Reasoning { text, .. }) => Some(text.clone()),
        _ => None,
    });
    assert_eq!(block_text.as_deref(), Some("step one step two"));

    let history = vec![
        Message::user("fix it"),
        Message::assistant_content(
            vec![
                ContentPart::Reasoning {
                    provider: "openai".into(),
                    text: "step one step two".into(),
                    data: serde_json::json!({"format": "fields", "model": "qwen-fields"}),
                },
                ContentPart::text("Fixed."),
            ],
            vec![],
        ),
        Message::user("thanks"),
    ];
    let req2 = LlmRequest {
        system: "s",
        model: None,
        messages: &history,
        tools: &[],
        generation: None,
        cache_key: None,
        trailing_notice: None,
        retry: None,
    };
    let _ = llm
        .stream(req2)
        .await
        .expect("stream 2")
        .collect::<Vec<_>>()
        .await;

    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let second = String::from_utf8_lossy(&requests[1]).to_string();
    assert!(
        second.contains("\"reasoning_content\":\"step one step two\""),
        "byte-identical replay expected: {second}"
    );
}
