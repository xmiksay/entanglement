//! #1000: an embedder's `HttpGate::with_hop_check` refuses a script's
//! `http()` call through the real dispatch seam — a plain catchable error
//! naming the embedder's policy, never an approval card — and is never
//! consulted for a target the built-in SSRF guard refuses.

use std::sync::{Arc, Mutex};

use entanglement_core::{OutEvent, Permission};
use entanglement_runtime::http_gate::HttpGate;
use entanglement_runtime::tool_names::SCRIPT_TOOL;

use super::unified_harness::{run, Setup};
use super::TempDir;

/// `(url, index, session)` of every hop the embedder's check saw.
type Seen = Arc<Mutex<Vec<(String, usize, Option<String>)>>>;

fn policed(seen: &Seen) -> Arc<HttpGate> {
    let log = Arc::clone(seen);
    Arc::new(HttpGate::default().with_hop_check(move |hop| {
        log.lock().unwrap().push((
            hop.url.to_string(),
            hop.index,
            hop.session.map(|s| s.to_string()),
        ));
        Err("only the allowlisted API".into())
    }))
}

fn script_result(events: &[OutEvent]) -> String {
    events
        .iter()
        .find_map(|e| match e {
            OutEvent::ToolOutput { tool, output, .. } if tool == SCRIPT_TOOL => {
                Some(output.clone())
            }
            _ => None,
        })
        .expect("a script result")
}

fn nested_cards(events: &[OutEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, OutEvent::ToolRequest { tool, .. } if tool != SCRIPT_TOOL))
        .count()
}

#[tokio::test]
async fn an_embedder_hop_check_refuses_a_scripts_http_call() {
    let dir = TempDir::new("http-hop-check-refuses");
    let seen = Seen::default();
    let mut setup = Setup::mode(Permission::Ask, &["http(GET https://example.com/*)"], 0);
    setup.gate = policed(&seen);
    let events = run(
        r#"match http::get("https://example.com/x").await { Ok(_) => "sent", Err(e) => e }"#,
        &dir.path,
        setup,
    )
    .await;
    let out = script_result(&events);
    assert!(
        out.contains("embedder's http policy") && out.contains("only the allowlisted API"),
        "{out}"
    );
    assert_eq!(nested_cards(&events), 0, "a policy refusal is never a card");
    assert_eq!(
        *seen.lock().unwrap(),
        [(
            "https://example.com/x".to_string(),
            0,
            Some("s1".to_string())
        )]
    );
}

#[tokio::test]
async fn an_ssrf_refused_target_never_reaches_the_hop_check() {
    let dir = TempDir::new("http-hop-check-ssrf");
    let seen = Seen::default();
    let mut setup = Setup::mode(Permission::Allow, &[], 0);
    setup.gate = policed(&seen);
    let events = run(
        r#"match http::get("https://127.0.0.1/x").await { Ok(_) => "sent", Err(e) => e }"#,
        &dir.path,
        setup,
    )
    .await;
    let out = script_result(&events);
    assert!(
        out.contains("127.0.0.1") && !out.contains("embedder"),
        "{out}"
    );
    assert!(seen.lock().unwrap().is_empty());
}
