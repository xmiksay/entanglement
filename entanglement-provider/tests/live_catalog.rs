//! An embedder's catalog built from data, swapped live (#1030): a
//! [`ModelResolver`] over a shared `RwLock<Catalog>` resolves every new
//! session or model switch against the catalog current at that call, a
//! backend built before the swap keeps the entry it was built from, and the
//! per-endpoint limiter state carries across the swap — the new limits apply
//! from the next request, the request window keeps counting.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use entanglement_provider::{
    resolve_model, Catalog, HttpClient, LimitUsage, Llm, LlmRequest, Message, ModelResolver,
    ProviderEntry, RateLimits, RetryConfig, SharedStateLocation,
};
use futures::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const SSE: &str =
    "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n\
                   data: [DONE]\n\n";

/// A local OpenAI-compatible endpoint answering every request with one short
/// SSE reply; returns its base URL and a count of requests served.
async fn mock_endpoint() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let served = Arc::new(AtomicUsize::new(0));
    let count = served.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let count = count.clone();
            tokio::spawn(async move {
                read_request(&mut stream).await;
                count.fetch_add(1, Ordering::SeqCst);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                     Connection: close\r\n\r\n{SSE}"
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}/v1"), served)
}

/// Drain one request (headers, then `Content-Length` bytes of body).
async fn read_request(stream: &mut tokio::net::TcpStream) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf).to_ascii_lowercase();
        if let Some(end) = text.find("\r\n\r\n") {
            let body_len = text
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= end + 4 + body_len {
                return;
            }
        }
    }
}

/// What an embedder wires as `EngineConfig::model_resolver`: every call
/// reads the catalog current at that moment.
fn live_resolver(catalog: Arc<RwLock<Catalog>>, http: HttpClient) -> ModelResolver {
    Arc::new(move |_user, provider, model| {
        let catalog = catalog.read().expect("catalog lock");
        let entry = catalog
            .provider(provider)
            .ok_or_else(|| format!("unknown provider `{provider}`"))?;
        resolve_model(entry, model, Some("site-key"), &http).map_err(|e| e.to_string())
    })
}

async fn one_turn(llm: &mut Box<dyn Llm>) {
    let messages = vec![Message::user("hello")];
    let request = LlmRequest {
        system: "be brief",
        model: None,
        messages: &messages,
        tools: &[],
        generation: None,
        cache_key: None,
        trailing_notice: None,
        retry: None,
    };
    let stream = llm.stream(request).await.expect("stream starts");
    for event in stream.collect::<Vec<_>>().await {
        event.expect("no error event");
    }
}

fn usage_of(http: &HttpClient, base: &str) -> (LimitUsage, Vec<(String, LimitUsage)>) {
    let status = http
        .throttle_statuses()
        .into_iter()
        .find(|s| s.endpoint == base)
        .expect("endpoint resolved");
    (status.usage, status.model_usage.into_iter().collect())
}

#[tokio::test]
async fn a_live_catalog_swap_reaches_new_resolutions_and_keeps_limiter_state() {
    let (base_a, served_a) = mock_endpoint().await;
    let (base_b, served_b) = mock_endpoint().await;
    let http = HttpClient::with_shared_state(SharedStateLocation::Disabled, RetryConfig::default())
        .expect("client builds");

    // v1: an in-memory overlay (a settings blob, no file) over the defaults.
    let v1 = Catalog::with_overlay(&format!(
        "providers:\n  - name: site\n    base_url: {base_a}\n    default_model: m1\n    \
         limits: {{rpm: 10, tpm: 100000, concurrency: 2}}\n    \
         models:\n      - id: m1\n        limits: {{concurrency: 1}}\n"
    ))
    .expect("overlay merges");
    let catalog = Arc::new(RwLock::new(v1));
    let resolver = live_resolver(catalog.clone(), http.clone());

    let resolved = resolver(None, "site", "m1").unwrap_or_else(|e| panic!("{e}"));
    let mut before_swap = (resolved.llm_factory)();
    one_turn(&mut before_swap).await;
    assert!(
        resolver(None, "other", "x").is_err(),
        "not in the catalog yet"
    );

    let (usage, models) = usage_of(&http, &base_a);
    let v1_limits = RateLimits {
        rpm: Some(10),
        tpm: Some(100_000),
        concurrency: Some(2),
    };
    assert_eq!(usage.limits, v1_limits);
    assert_eq!(usage.requests_in_window, 1);
    assert!(
        usage.tokens_in_window > 0,
        "tpm set: input tokens estimated"
    );
    assert_eq!(usage.in_flight, 0, "the stream ended");
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].0, "m1");
    assert_eq!(models[0].1.limits.concurrency, Some(1));

    // v2: built as literals — a DB row each, no YAML at all — and swapped in.
    let v2_limits = RateLimits {
        rpm: Some(5),
        ..RateLimits::default()
    };
    *catalog.write().expect("catalog lock") = Catalog {
        providers: vec![
            ProviderEntry {
                name: "site".into(),
                base_url: Some(base_a.clone()),
                default_model: "m2".into(),
                limits: v2_limits,
                ..Default::default()
            },
            ProviderEntry {
                name: "other".into(),
                base_url: Some(base_b.clone()),
                default_model: "x".into(),
                ..Default::default()
            },
        ],
    };

    // A new resolution sees v2 at once.
    let mut other = (resolver(None, "other", "x")
        .unwrap_or_else(|e| panic!("{e}"))
        .llm_factory)();
    one_turn(&mut other).await;
    assert_eq!(served_b.load(Ordering::SeqCst), 1);
    let (other_usage, _) = usage_of(&http, &base_b);
    assert_eq!(
        other_usage.limits,
        RateLimits::DEFAULT,
        "no limits: defaults"
    );

    // The same endpoint under v2: its new limits apply from this request,
    // the window keeps the request sent under v1.
    let mut after_swap = (resolver(None, "site", "m2")
        .unwrap_or_else(|e| panic!("{e}"))
        .llm_factory)();
    one_turn(&mut after_swap).await;
    let (usage, _) = usage_of(&http, &base_a);
    assert_eq!(usage.limits, v2_limits.or(RateLimits::DEFAULT));
    assert_eq!(usage.requests_in_window, 2);

    // A backend built before the swap keeps the entry it was built from, and
    // its request admits under that entry's limits again.
    one_turn(&mut before_swap).await;
    assert_eq!(served_a.load(Ordering::SeqCst), 3);
    let (usage, _) = usage_of(&http, &base_a);
    assert_eq!(usage.limits, v1_limits);
    assert_eq!(usage.requests_in_window, 3);
}

fn site_catalog(base: &str, model_limits: &str) -> Catalog {
    Catalog::with_overlay(&format!(
        "providers:\n  - name: site\n    base_url: {base}\n    default_model: m1\n    \
         models:\n      - id: m1\n{model_limits}"
    ))
    .expect("overlay merges")
}

#[tokio::test]
async fn a_client_default_tpm_counts_tokens_on_an_entry_without_one() {
    let (base, _) = mock_endpoint().await;
    let default_tpm = RateLimits {
        tpm: Some(100_000),
        ..RateLimits::DEFAULT
    };
    let http = HttpClient::with_shared_state(SharedStateLocation::Disabled, RetryConfig::default())
        .expect("client builds")
        .with_default_limits(default_tpm);
    let catalog = Arc::new(RwLock::new(site_catalog(&base, "")));
    let resolver = live_resolver(catalog, http.clone());

    let mut llm = (resolver(None, "site", "m1")
        .unwrap_or_else(|e| panic!("{e}"))
        .llm_factory)();
    one_turn(&mut llm).await;
    let (usage, _) = usage_of(&http, &base);
    assert_eq!(
        usage.limits.tpm,
        Some(100_000),
        "the client default applies"
    );
    assert!(
        usage.tokens_in_window > 0,
        "a default tpm is enforced, so input tokens are estimated"
    );
}

#[tokio::test]
async fn a_model_whose_limits_a_swap_removed_leaves_model_usage() {
    let (base, _) = mock_endpoint().await;
    let http = HttpClient::with_shared_state(SharedStateLocation::Disabled, RetryConfig::default())
        .expect("client builds");
    let catalog = Arc::new(RwLock::new(site_catalog(
        &base,
        "        limits: {concurrency: 1}\n",
    )));
    let resolver = live_resolver(catalog.clone(), http.clone());
    let resolve = || {
        (resolver(None, "site", "m1")
            .unwrap_or_else(|e| panic!("{e}"))
            .llm_factory)()
    };

    one_turn(&mut resolve()).await;
    let (_, models) = usage_of(&http, &base);
    assert_eq!(models.len(), 1, "m1 carries its own limits");

    *catalog.write().expect("catalog lock") = site_catalog(&base, "");
    one_turn(&mut resolve()).await;
    let (_, models) = usage_of(&http, &base);
    assert!(
        models.is_empty(),
        "m1's next request brought no limits: no stale gate is reported, got {models:?}"
    );
}
