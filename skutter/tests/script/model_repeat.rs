//! #1048 (ADR-0273, amending ADR-0247): unattended, only the model
//! escalates a refused call to a card — a script retrying it inside the
//! same run is refused again, while the model's direct repeat or a
//! relaunched script (a new run) parks it. The first refusal says so.

use entanglement_core::Permission;

use super::launch_harness::{fixture, run, run_calls, table, Launch, Setup};

/// Tries the write twice in one run, reporting each attempt.
const TWICE: &str = r#"let a = match fs::write("made.txt", "x").await { Ok(_) => "ran", Err(e) => e.message };
let b = match fs::write("made.txt", "x").await { Ok(_) => "ran", Err(e) => e.message };
`${a}|${b}`"#;

/// Tries the write once, reporting its code.
const ONCE: &str = r#"match fs::write("made.txt", "x").await { Ok(_) => "ran", Err(e) => `${e.code}: ${e.message}` }"#;

fn inline(script: &str) -> String {
    serde_json::json!({ "script": script }).to_string()
}

/// Unattended (`question_timeout`), launches allowed, a write asks.
fn unattended(launch: Launch, question_timeout: u64) -> Setup {
    Setup::new(
        table(Permission::Ask, &["script", "read"], &[], question_timeout),
        launch,
    )
}

#[tokio::test]
async fn a_retry_inside_the_run_does_not_escalate() {
    let (_tmp, root) = fixture();
    let seen = run(
        &root,
        &[&inline(TWICE)],
        unattended(Launch::AskPerCommand, 60),
    )
    .await;
    assert!(seen.nested_cards.is_empty(), "{:?}", seen.nested_cards);
    let out = &seen.outputs[0];
    assert!(!out.contains("ran"), "{out}");
    assert_eq!(out.matches("relaunching the script").count(), 2, "{out}");
    assert!(out.contains("will ask the user"), "{out}");
    assert!(!root.join("made.txt").exists());
}

#[tokio::test]
async fn relaunching_the_script_escalates() {
    let (_tmp, root) = fixture();
    let once = inline(ONCE);
    let seen = run(
        &root,
        &[&once, &once],
        unattended(Launch::AskPerCommand, 60),
    )
    .await;
    assert_eq!(seen.nested_cards.len(), 1, "{:?}", seen.nested_cards);
    assert!(
        seen.outputs[0].starts_with("=> \"denied"),
        "{:?}",
        seen.outputs
    );
    assert!(seen.outputs[1].contains("ran"), "{:?}", seen.outputs);
    assert!(root.join("made.txt").exists());
}

/// The model repeating directly what its script was refused escalates
/// too; a direct first refusal says the repeat asks the user.
#[tokio::test]
async fn a_direct_repeat_escalates() {
    let (_tmp, root) = fixture();
    let write = serde_json::json!({"path": "made.txt", "content": "x"}).to_string();
    let once = inline(ONCE);
    let seen = run_calls(
        &root,
        &[("script", &once), ("write", &write)],
        unattended(Launch::AskPerCommand, 60),
    )
    .await;
    assert_eq!(seen.nested_cards.len(), 1, "{:?}", seen.nested_cards);
    assert!(seen.nested_cards[0].starts_with("write:"));
    assert!(root.join("made.txt").exists(), "{:?}", seen.outputs);

    let (_tmp, root) = fixture();
    let seen = run_calls(
        &root,
        &[("write", &write), ("write", &write)],
        unattended(Launch::AskPerCommand, 60),
    )
    .await;
    assert!(
        seen.outputs[0].contains("repeating this call will ask the user"),
        "{:?}",
        seen.outputs
    );
    assert_eq!(seen.nested_cards.len(), 1, "{:?}", seen.nested_cards);
}

/// An escalated card nobody answers ends as a refusal the script handles.
#[tokio::test]
async fn an_unanswered_escalation_is_a_refusal_the_script_continues_past() {
    let (_tmp, root) = fixture();
    let once = inline(ONCE);
    let seen = run(&root, &[&once, &once], unattended(Launch::Silent, 1)).await;
    assert_eq!(seen.nested_cards.len(), 1, "{:?}", seen.nested_cards);
    assert!(
        seen.outputs[1].contains("denied: ") && seen.outputs[1].contains("no response within"),
        "{:?}",
        seen.outputs
    );
    assert!(!root.join("made.txt").exists());
}
