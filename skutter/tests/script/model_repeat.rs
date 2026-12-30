//! #1048 (ADR-0273, amending ADR-0247): unattended, only the model
//! escalates a refused call to a card — a script retrying it inside the
//! same run is refused again, while the model's direct repeat or a
//! relaunched script (a new run) parks it. The first refusal says so.

use std::sync::Arc;

use entanglement_core::Permission;
use entanglement_runtime::mode::ModeTable;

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
    assert!(out.contains("in this turn will ask the user"), "{out}");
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

/// A run's refusals key on the exact call, not its rule: in unattended
/// `auto`, relaunched after `rm -r build` was refused, a script making
/// `rm -r build; rm -r dist` escalates both — the second, under the same
/// `bash(rm -r*)` rule, retries nothing this run was refused.
#[tokio::test]
async fn a_relaunch_escalates_each_call_under_the_refused_rule() {
    let (_tmp, root) = fixture();
    for dir in ["build", "dist"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let rm = |dir: &str| {
        format!(r#"match host::bash("rm -r {dir}").await {{ Ok(_) => "ran", Err(e) => e.code }}"#)
    };
    let first = inline(&rm("build"));
    let both = inline(&format!(
        "let a = {}; let b = {}; `${{a}}|${{b}}`",
        rm("build"),
        rm("dist")
    ));
    let mut setup = Setup::new(
        Arc::new(ModeTable::builtin().expect("built-in modes")),
        Launch::AskPerCommand,
    );
    setup.mode = Some("auto");
    let seen = run(&root, &[&first, &both], setup).await;
    assert!(seen.outputs[0].contains("denied"), "{:?}", seen.outputs);
    assert_eq!(seen.nested_cards.len(), 2, "{:?}", seen.nested_cards);
    assert!(seen.outputs[1].contains("ran|ran"), "{:?}", seen.outputs);
    assert!(!root.join("build").exists() && !root.join("dist").exists());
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
        seen.outputs[0].contains("repeating this call in this turn will ask the user"),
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

/// A script's `read_raw` (`fs::read_to_string`) refused, the model's direct
/// `read` of the same path is the repeat: both grade as `read`.
#[tokio::test]
async fn a_direct_read_repeats_a_scripts_read_raw() {
    let (_tmp, root) = fixture();
    let script = inline(
        r#"match fs::read_to_string("scripts/add.rn").await { Ok(_) => "ran", Err(e) => e.code }"#,
    );
    let read = serde_json::json!({"path": "scripts/add.rn"}).to_string();
    let seen = run_calls(
        &root,
        &[("script", &script), ("read", &read)],
        // Reads ask too.
        Setup::new(
            table(Permission::Ask, &["script"], &[], 60),
            Launch::AskPerCommand,
        ),
    )
    .await;
    assert!(seen.outputs[0].contains("denied"), "{:?}", seen.outputs);
    assert_eq!(seen.nested_cards.len(), 1, "{:?}", seen.nested_cards);
    assert!(
        seen.nested_cards[0].starts_with("read:"),
        "{:?}",
        seen.nested_cards
    );
}

/// A script-only tool (`http`) has no direct repeat: its refusal offers
/// only relaunching the script.
#[tokio::test]
async fn a_script_only_refusal_promises_no_direct_repeat() {
    let (_tmp, root) = fixture();
    let script = inline(
        r#"match http::get("http://127.0.0.1:9/").await { Ok(_) => "ran", Err(e) => e.message }"#,
    );
    let seen = run(&root, &[&script], unattended(Launch::AskPerCommand, 60)).await;
    let out = &seen.outputs[0];
    assert!(out.contains("relaunching the script in this turn"), "{out}");
    assert!(!out.contains("the model repeating"), "{out}");
}
