//! Unit tests for [`super`] (`HttpTool`): credentials, scrubbing, per-hop
//! grading and the embedder hop check (#1000).

use std::sync::Mutex;

use super::*;
use crate::http_gate::DEFAULT_HTTP_MAX_BYTES;

fn creds() -> Vec<(String, String)> {
    vec![("Authorization".into(), "Bearer s3cret".into())]
}

#[test]
fn credentials_ride_only_https_hops_to_the_original_host() {
    let origin = Some("api.github.com");
    assert_eq!(
        hop_credentials(&creds(), origin, "https://api.github.com/next"),
        creds()
    );
    assert!(hop_credentials(&creds(), origin, "https://evil.example/x").is_empty());
    assert!(hop_credentials(&creds(), origin, "http://api.github.com/x").is_empty());
    assert!(hop_credentials(&creds(), None, "https://api.github.com/").is_empty());
}

#[test]
fn scrub_redacts_every_secret_value() {
    let out = scrub(
        "failed: Bearer s3cret at s3cret",
        &["s3cret".into(), String::new()],
    );
    assert_eq!(out, "failed: Bearer [redacted] at [redacted]");
}

/// ADR-0228: inside a trusted / **Run all** script's call, an
/// `Ask`-graded redirect hop is followed like the call itself was; a
/// `Deny` hop still stops. Outside one, the `Ask` hop stops.
#[tokio::test]
async fn a_run_all_call_follows_an_ask_hop_but_never_a_deny_hop() {
    use crate::mode::{Limits, Mode, Rules};
    use crate::tool_runner::call_grader::{scope, test_support::grader_for};
    use entanglement_core::Permission;
    let mode = || Mode {
        name: "build".into(),
        default: Permission::Ask,
        rules: Rules::from_lists(&["http(GET https://evil.example/*)".into()], &[], &[]),
        limits: Limits::default(),
    };
    let hops = || async {
        (
            check_hop("GET".into(), "https://ok.example/x".into()).await,
            check_hop("GET".into(), "https://evil.example/x".into()).await,
        )
    };
    let tools = || {
        let mut reg = crate::tools::ToolRegistry::new();
        reg.register(tool());
        reg
    };
    let mut grader = grader_for(mode(), tools());
    grader.run_all = true;
    let (ask, deny) = scope(grader, hops()).await;
    assert!(ask.is_ok(), "{ask:?}");
    assert!(deny.unwrap_err().to_string().contains("denied"));
    let grader = grader_for(mode(), tools());
    let (ask, _) = scope(grader, hops()).await;
    assert!(ask.unwrap_err().to_string().contains("needs approval"));
}

/// The argument is `{METHOD} {url}`, both normalized (ADR-0227).
#[test]
fn the_argument_is_the_normalized_method_and_url() {
    let arg = |input: &str| tool().permission_arg(input);
    assert_eq!(
        arg(r#"{"method":"get","url":"HTTPS://API.github.com./r"}"#).as_deref(),
        Some("GET https://api.github.com/r")
    );
    assert_eq!(arg(r#"{"method":"TRACE","url":"https://a/"}"#), None);
}

fn tool() -> HttpTool {
    let gate = HttpGate::new(
        serde_yaml::from_str("example.com: {headers: {X-Key: \"${ENTANGLEMENT_TEST_UNSET_VAR}\"}}")
            .unwrap(),
        |_| None,
    );
    HttpTool::new(Arc::new(gate)).unwrap()
}

#[tokio::test]
async fn a_script_supplied_credential_or_host_header_is_refused() {
    for name in [
        "Authorization",
        "cookie",
        "Proxy-Authorization",
        "Host",
        "X-Forwarded-Host",
    ] {
        let input = serde_json::json!({
            "method": "GET",
            "url": "https://example.com/",
            "headers": { name: "x" },
        });
        let err = tool().run(&input.to_string()).await.unwrap_err();
        assert!(format!("{err}").contains("may not set"), "{name}: {err}");
    }
}

#[tokio::test]
async fn an_unset_credential_var_fails_naming_the_var() {
    let input = serde_json::json!({ "method": "GET", "url": "https://api.example.com/" });
    let err = tool().run(&input.to_string()).await.unwrap_err();
    assert!(
        format!("{err}").contains("ENTANGLEMENT_TEST_UNSET_VAR"),
        "{err}"
    );
}

#[tokio::test]
async fn a_url_with_userinfo_is_refused_before_anything_else() {
    let input = serde_json::json!({ "method": "GET", "url": "https://u:p@api.example.com/" });
    let err = tool().run(&input.to_string()).await.unwrap_err();
    assert!(format!("{err}").contains("embedded credentials"), "{err}");
    let input = serde_json::json!({ "method": "GET", "url": "https:u:p@api.example.com/" });
    let err = tool().run(&input.to_string()).await.unwrap_err();
    assert!(format!("{err}").contains("embedded credentials"), "{err}");
}

/// The runtime has no loopback bypass to fetch from a local server (the
/// SSRF guard's test switch is provider-`cfg(test)`-only, by design), so
/// the non-2xx rendering `run` ends with is driven directly: a body
/// echoing the bare token comes back scrubbed.
#[test]
fn a_non_2xx_body_echoing_the_bare_token_is_scrubbed() {
    let entry: crate::http_auth::HttpAuthEntry =
        serde_yaml::from_str("headers: {Authorization: \"Bearer ${T}\"}").unwrap();
    let auth = entry.resolve(|_| Some("tok123".into())).unwrap();
    let outcome = FetchOutcome {
        final_url: "https://api.example.com/x".into(),
        status: 401,
        mime: Some("text/plain".into()),
        body: FetchBody::Text {
            text: "bad token tok123".into(),
            truncated: false,
        },
    };
    let err = render(outcome, &auth.secrets, DEFAULT_HTTP_MAX_BYTES)
        .unwrap_err()
        .to_string();
    assert!(!err.contains("tok123"), "{err}");
    assert!(
        err.contains("HTTP 401") && err.contains("[redacted]"),
        "{err}"
    );
}

#[tokio::test]
async fn the_ssrf_guard_still_applies() {
    let input = serde_json::json!({ "method": "GET", "url": "http://127.0.0.1:9/" });
    assert!(tool().run(&input.to_string()).await.is_err());
}

/// What an embedder's hop check saw: `(method, url, index, session)`.
type Seen = Arc<Mutex<Vec<(String, String, usize, Option<String>)>>>;

/// A gate whose hop check records every hop and refuses any URL holding
/// `evil`.
fn policed() -> (Arc<HttpGate>, Seen) {
    let seen: Seen = Arc::default();
    let log = Arc::clone(&seen);
    let gate = HttpGate::default().with_hop_check(move |hop| {
        log.lock().unwrap().push((
            hop.method.to_string(),
            hop.url.to_string(),
            hop.index,
            hop.session.map(|s| s.to_string()),
        ));
        if hop.url.contains("evil") {
            Err("evil hosts are off limits".into())
        } else {
            Ok(())
        }
    });
    (Arc::new(gate), seen)
}

/// #1000: hop 0 meets the embedder's check before anything is sent, in its
/// normalized form; the refusal names the embedder's policy and reason.
#[tokio::test]
async fn a_rejecting_hop_check_blocks_the_first_hop() {
    let (gate, seen) = policed();
    let tool = HttpTool::new(gate).unwrap();
    let input = serde_json::json!({ "method": "get", "url": "HTTPS://Evil.Example./x" });
    let err = tool.run(&input.to_string()).await.unwrap_err().to_string();
    assert!(
        err.contains("embedder's http policy") && err.contains("evil hosts are off limits"),
        "{err}"
    );
    assert_eq!(
        *seen.lock().unwrap(),
        [("GET".into(), "https://evil.example/x".into(), 0, None)]
    );
}

/// #1000: redirect hops carry their index and the session; a refused one
/// stops the request (outside an executor the grading lets every hop
/// through, so only the embedder's check decides).
#[tokio::test]
async fn a_rejecting_hop_check_blocks_a_redirect_hop() {
    let (gate, seen) = policed();
    let session = SessionId::new("s1");
    redirect_hop(
        &gate,
        Some(&session),
        1,
        "GET".into(),
        "https://ok.example/1".into(),
    )
    .await
    .unwrap();
    let err = redirect_hop(
        &gate,
        Some(&session),
        2,
        "GET".into(),
        "https://evil.example/2".into(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("redirect to https://evil.example/2 not followed")
            && err.contains("embedder's http policy")
            && err.contains("evil hosts are off limits"),
        "{err}"
    );
    let indices: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(_, _, i, s)| (*i, s.clone()))
        .collect();
    assert_eq!(indices, [(1, Some("s1".into())), (2, Some("s1".into()))]);
}

/// #1000: a hop the built-in checks refuse — the SSRF guard on hop 0, the
/// session's grading on a redirect — never reaches the embedder's check, so
/// it can't let one through either.
#[tokio::test]
async fn the_hop_check_is_not_consulted_for_a_hop_the_built_in_check_rejects() {
    use crate::mode::{Limits, Mode, Rules};
    use crate::tool_runner::call_grader::{scope, test_support::grader_for};
    use entanglement_core::Permission;
    let (gate, seen) = policed();
    let tool = HttpTool::new(Arc::clone(&gate)).unwrap();
    let input = serde_json::json!({ "method": "GET", "url": "http://127.0.0.1:9/" });
    let err = tool.run(&input.to_string()).await.unwrap_err().to_string();
    assert!(
        err.contains("127.0.0.1") && !err.contains("embedder"),
        "{err}"
    );
    assert!(seen.lock().unwrap().is_empty());

    let mode = Mode {
        name: "build".into(),
        default: Permission::Allow,
        rules: Rules::from_lists(&["http(GET https://denied.example/*)".into()], &[], &[]),
        limits: Limits::default(),
    };
    let mut reg = crate::tools::ToolRegistry::new();
    reg.register(tool);
    let hop = redirect_hop(
        &gate,
        None,
        1,
        "GET".into(),
        "https://denied.example/x".into(),
    );
    let err = scope(grader_for(mode, reg), hop).await.unwrap_err();
    assert!(err.to_string().contains("denied"), "{err}");
    assert!(seen.lock().unwrap().is_empty());
}

/// #1000: a configured cap is what a cut body's note names (the cap itself
/// is the provider's `HttpRequest::max_bytes`, which `run` fills from the
/// gate).
#[test]
fn a_cut_body_names_the_configured_cap() {
    let outcome = FetchOutcome {
        final_url: "https://example.com/".into(),
        status: 200,
        mime: Some("text/plain".into()),
        body: FetchBody::Text {
            text: "x".repeat(1024),
            truncated: true,
        },
    };
    let cap = HttpGate::default().with_max_bytes(1024).max_bytes();
    let out = render(outcome, &[], cap).unwrap();
    assert!(out.ends_with("[response cut at 1024 bytes]"), "{out}");
}

/// #1000: the request `run` sends carries the gate's cap.
#[test]
fn the_request_carries_the_gates_cap() {
    let gate = HttpGate::default().with_max_bytes(1234);
    let tool = HttpTool::new(Arc::new(gate)).unwrap();
    let input: Input =
        serde_json::from_str(r#"{"method":"GET","url":"https://example.com/"}"#).unwrap();
    let req = tool.request_for("GET".into(), "https://example.com/".into(), input);
    assert_eq!(req.max_bytes, 1234);
}

/// A non-2xx error is cut (char boundary, marked) to the bound however long
/// its URL or its 1→10-byte `[redacted]` swaps; wrapped, it still fits.
#[tokio::test]
async fn a_cut_non_2xx_error_is_marked_and_fits_once_wrapped() {
    struct Failing(String);
    #[async_trait]
    impl Tool for Failing {
        fn name(&self) -> Cow<'static, str> {
            Cow::Borrowed(HTTP_TOOL)
        }
        async fn run(&self, _: &str) -> Result<String> {
            bail!("{}", self.0)
        }
    }
    let cap = 1024;
    let outcome = FetchOutcome {
        final_url: format!("https://example.com/{}", "é".repeat(2000)),
        status: 500,
        ..text("k".repeat(cap), false)
    };
    let err = render(outcome, &["k".into()], cap).unwrap_err().to_string();
    assert!(err.len() <= cap + CUT_NOTE_ROOM, "{}", err.len());
    assert!(err.starts_with("HTTP 500 from https://example.com/é"));
    assert!(err.ends_with(ERROR_CUT_MARKER), "{err}");
    let mut reg = crate::tools::ToolRegistry::new();
    reg.register(Failing(err));
    let call = entanglement_core::ToolCall {
        id: "1".into(),
        name: HTTP_TOOL.into(),
        input: String::new(),
        provider_meta: None,
    };
    let run = reg.execute(&call, &SessionId::new("s")).await;
    let caught = entanglement_core::content_text(&run.content) + "\n\n" + LOOP_BREAKER_NOTE;
    assert!(caught.len() <= longest_result(cap), "{}", caught.len());
}

/// An error body is scrubbed before a cut; a split secret leaves no prefix.
#[test]
fn a_cut_never_leaves_a_secrets_prefix() {
    let secrets = ["s3cret".to_string()];
    let failed = |body: String, truncated, cap| {
        let outcome = FetchOutcome {
            status: 500,
            ..text(body, truncated)
        };
        render(outcome, &secrets, cap).unwrap_err().to_string()
    };
    let err = failed(format!("{}s3cr", "a".repeat(10)), true, 1024);
    assert!(!err.contains("s3c"), "{err}");
    assert!(err.contains("[response cut"), "{err}");
    let err = failed(format!("{}s3cret", "a".repeat(1020)), false, 1024);
    assert!(!err.contains("s3") && err.contains("[red"), "{err}");
}

fn text(text: String, truncated: bool) -> FetchOutcome {
    FetchOutcome {
        final_url: "https://example.com/".into(),
        status: 200,
        mime: Some("text/plain".into()),
        body: FetchBody::Text { text, truncated },
    }
}

/// #1000: a textual result fits `HttpGate::longest_result` — a body cut at
/// the cap plus its note, a lossy-decoded body grown past the cap — and a
/// binary placeholder stays short whatever mime type the server sent.
#[test]
fn the_rendered_result_fits_the_longest_result() {
    let gate = HttpGate::default().with_max_bytes(entanglement_core::web_fetch::HARD_MAX_BYTES);
    let (cap, longest) = (gate.max_bytes(), gate.longest_result());
    let cut = render(text("x".repeat(cap), true), &[], cap).unwrap();
    assert!(cut.len() <= longest, "{}", cut.len());
    assert!(cut.starts_with(&"x".repeat(cap)));

    // 1000 invalid bytes decode to 3000 bytes of U+FFFD against a 1024 cap.
    let grown = String::from_utf8_lossy(&[0xff; 1000]).into_owned();
    let out = render(text(grown, false), &[], 1024).unwrap();
    assert!(out.len() <= 1024 + CUT_NOTE_ROOM, "{}", out.len());
    assert!(out.ends_with("[response cut at 1024 bytes]"), "{out}");

    let binary = FetchOutcome {
        mime: Some("a".repeat(100_000)),
        body: FetchBody::Binary { size: Some(1) },
        ..text(String::new(), false)
    };
    assert!(render(binary, &[], 1).unwrap().len() < 200);
}
