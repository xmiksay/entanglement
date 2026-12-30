//! #1048 (ADR-0273): the built-in `research` and `plan` modes launch
//! scripts, inline and by `path`, graded on read alone — every nested call
//! is graded by the mode (a write is a catchable `Err(denied)`, an `Ask`
//! parks its card), and a trusted folder or **Run all** grants nothing.

use std::path::Path;
use std::sync::Arc;

use entanglement_runtime::mode::ModeTable;

use super::launch_harness::{fixture, run, run_calls, Launch, Setup};

/// Reads a file, then tries a write and reports the refusal's code.
const READ_THEN_WRITE: &str = r#"let src = host::read("scripts/add.rn").await?;
let w = match fs::write("no.txt", "x").await { Ok(_) => "ran", Err(e) => e.code };
`${w}:${src.len() > 0}`"#;

/// A read outside the project root: `skutter`'s escape-root check asks,
/// in every mode.
const OUTSIDE: &str = r#"let t = host::read("../out.txt").await?; `read:${t.len() > 0}`"#;

/// The built-in table in `mode`, answering cards per `launch`.
fn builtin(mode: &'static str, launch: Launch) -> Setup {
    let mut setup = Setup::new(
        Arc::new(ModeTable::builtin().expect("built-in modes")),
        launch,
    );
    setup.mode = Some(mode);
    setup
}

fn inline(script: &str) -> String {
    serde_json::json!({ "script": script }).to_string()
}

/// `scripts/<name>` holding `source`, as a `path` launch input.
fn file(root: &Path, name: &str, source: &str) -> String {
    std::fs::write(root.join("scripts").join(name), source).unwrap();
    serde_json::json!({ "path": format!("scripts/{name}") }).to_string()
}

#[tokio::test]
async fn research_and_plan_launch_scripts_and_deny_their_writes() {
    for mode in ["research", "plan"] {
        let (_tmp, root) = fixture();
        let path = file(&root, "rw.rn", READ_THEN_WRITE);
        let seen = run(
            &root,
            &[&inline(READ_THEN_WRITE), &path],
            builtin(mode, Launch::Reject),
        )
        .await;
        assert!(seen.launch_cards.is_empty(), "{mode}: {:?}", seen.cards);
        assert!(seen.nested_cards.is_empty(), "{mode}: {:?}", seen.cards);
        assert_eq!(seen.outputs.len(), 2, "{mode}: {:?}", seen.outputs);
        for out in &seen.outputs {
            assert!(out.contains("denied:true"), "{mode}: {out}");
        }
        assert!(!root.join("no.txt").exists(), "{mode}");
    }
}

/// A nested call graded `Ask` parks its own card mid-script and runs once
/// approved.
#[tokio::test]
async fn an_ask_inside_a_research_script_parks_its_card() {
    let (_tmp, root) = fixture();
    let seen = run(
        &root,
        &[&inline(OUTSIDE)],
        builtin("research", Launch::AskPerCommand),
    )
    .await;
    assert!(seen.launch_cards.is_empty(), "{:?}", seen.cards);
    assert_eq!(seen.nested_cards.len(), 1, "{:?}", seen.nested_cards);
    assert!(seen.nested_cards[0].starts_with("read (script)"));
    assert!(seen.outputs[0].contains("read:true"), "{:?}", seen.outputs);
}

/// A trusted folder grants nothing in `research`: its script is not
/// force-allowed — the `Ask` still cards, the write is still denied.
#[tokio::test]
async fn a_trusted_folder_grants_nothing_in_research() {
    let (_tmp, root) = fixture();
    let source = r#"host::read("../out.txt").await?;
match fs::write("no.txt", "x").await { Ok(_) => "ran", Err(e) => e.code }"#;
    let path = file(&root, "trusted.rn", source);
    let mut setup = builtin("research", Launch::RunAll);
    setup.trusted = vec![root.join("scripts")].into();
    let seen = run(&root, &[&path], setup).await;
    assert!(seen.launch_cards.is_empty(), "{:?}", seen.cards);
    assert_eq!(seen.nested_cards.len(), 1, "{:?}", seen.nested_cards);
    assert!(seen.outputs[0].contains("denied"), "{:?}", seen.outputs);
    assert!(!root.join("no.txt").exists());
}

/// A read-graded launch that still asks (a script outside the project
/// root) gets its card, but **Run all** on it is not honored: the nested
/// `Ask` still cards.
#[tokio::test]
async fn run_all_is_not_honored_on_a_read_graded_launch() {
    let (_tmp, root) = fixture();
    let outside = root.parent().unwrap().join("outside.rn");
    std::fs::write(&outside, OUTSIDE).unwrap();
    let seen = run(
        &root,
        &[r#"{"path":"../outside.rn"}"#],
        builtin("research", Launch::RunAll),
    )
    .await;
    assert_eq!(seen.launch_cards.len(), 1, "{:?}", seen.cards);
    assert_eq!(seen.nested_cards.len(), 1, "{:?}", seen.nested_cards);
    assert!(seen.outputs[0].contains("read:true"), "{:?}", seen.outputs);
}

/// `build` is unchanged: its launch still cards (`prompt: [script]`) and
/// **Run all** passes the nested `Ask` with no card.
#[tokio::test]
async fn build_still_cards_the_launch() {
    let (_tmp, root) = fixture();
    let seen = run(&root, &[&inline(OUTSIDE)], builtin("build", Launch::RunAll)).await;
    assert_eq!(seen.launch_cards.len(), 1, "{:?}", seen.cards);
    assert!(seen.nested_cards.is_empty(), "{:?}", seen.nested_cards);
    assert!(seen.outputs[0].contains("read:true"), "{:?}", seen.outputs);
}

/// ADR-0273: a script's `http` `GET` grades like the direct `web_fetch` —
/// in `research` both park a card (no no-card egress); approved, the GET
/// goes out (here refused by the SSRF guard, a tool error).
#[tokio::test]
async fn a_research_script_get_asks_like_web_fetch() {
    let (_tmp, root) = fixture();
    let get = inline(
        r#"match http::get("http://127.0.0.1:9/").await { Ok(_) => "ran", Err(e) => e.code }"#,
    );
    let fetch = serde_json::json!({"url": "http://127.0.0.1:9/"}).to_string();
    let seen = run_calls(
        &root,
        &[("script", &get), ("web_fetch", &fetch)],
        builtin("research", Launch::AskPerCommand),
    )
    .await;
    assert!(seen.launch_cards.is_empty(), "{:?}", seen.cards);
    assert_eq!(seen.nested_cards.len(), 2, "{:?}", seen.nested_cards);
    assert!(
        seen.nested_cards[0].starts_with("http (script)"),
        "{:?}",
        seen.nested_cards
    );
    assert!(
        seen.nested_cards[1].starts_with("web_fetch:"),
        "{:?}",
        seen.nested_cards
    );
    assert!(seen.outputs[0].contains("tool_error"), "{:?}", seen.outputs);
}
