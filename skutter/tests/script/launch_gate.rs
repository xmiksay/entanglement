//! ADR-0228's launch model: a `script.trusted` script runs with no card and
//! every nested call force-allowed (explicit denies still win); any other
//! script raises one card — Run all, Ask per command, Reject; unattended,
//! no card and nested `Ask`s collapse. Plus the workdir rewrite of `path`, a
//! background `path` run, the no-escape-policy refusal, and doc-style
//! comments that must not break a script.

use std::path::PathBuf;
use std::sync::Arc;

use entanglement_core::{CardReason, Permission};
use entanglement_runtime::http_gate::HttpGate;
use entanglement_runtime::script_trust::TrustedFolders;

use super::launch_harness::{fixture, run, table, Launch, Setup, ADD};

/// A script that writes inside the root (graded `Ask` below), reads a file
/// outside it (escape-root) and makes a credentialed `http()` call (the
/// per-host approval) — each result joined, a refusal caught as its text.
const EVERYTHING: &str = r#"let w = fs::write("made.txt", "x").await?;
let r = host::read("../out.txt").await?;
let h = match http::get("https://127.0.0.1:9/x").await { Ok(_) => "sent", Err(e) => e };
`${w}|${r}|${h}`"#;

fn credentialed() -> Arc<HttpGate> {
    Arc::new(HttpGate::new(
        serde_yaml::from_str("127.0.0.1: {headers: {X-Key: s3cret}}").unwrap(),
        |_| None,
    ))
}

fn ask(launch: Launch) -> Setup {
    let mut setup = Setup::new(table(Permission::Ask, &[], &[], 0), launch);
    setup.gate = credentialed();
    setup
}

/// `scripts/everything.rn` under a project whose `scripts/` is trusted.
fn trusted_fixture() -> (tempfile::TempDir, PathBuf, Setup) {
    let (tmp, root) = fixture();
    std::fs::write(root.join("scripts/everything.rn"), EVERYTHING).unwrap();
    let mut setup = ask(Launch::Reject);
    setup.trusted = vec![root.join("scripts")].into();
    (tmp, root, setup)
}

fn assert_everything_ran(root: &std::path::Path, out: &str) {
    assert!(
        root.join("made.txt").exists(),
        "the Ask-graded write ran: {out}"
    );
    assert!(out.contains("outside text"), "escape-root passed: {out}");
    assert!(
        !out.contains("authenticated"),
        "no per-host approval: {out}"
    );
    assert!(
        !out.contains("denied") && !out.contains("rejected"),
        "{out}"
    );
}

#[tokio::test]
async fn a_trusted_script_runs_without_any_card() {
    let (_tmp, root, setup) = trusted_fixture();
    let seen = run(&root, &[r#"{"path":"scripts/everything.rn"}"#], setup).await;
    assert!(seen.launch_cards.is_empty() && seen.nested_cards.is_empty());
    assert_everything_ran(&root, &seen.outputs[0]);
}

/// Explicit denies still win inside a trusted script — a catchable error.
/// Scoped: a class `write` deny would read-grade the launch instead, which
/// trusts nothing (#1048, `read_only_modes`).
#[tokio::test]
async fn an_explicit_deny_inside_a_trusted_script_is_catchable() {
    let (_tmp, root, mut setup) = trusted_fixture();
    setup.table = table(Permission::Ask, &[], &["write(no.txt)"], 0);
    std::fs::write(
        root.join("scripts/deny.rn"),
        r#"match fs::write("no.txt", "x").await { Ok(_) => "ran", Err(e) => e }"#,
    )
    .unwrap();
    let seen = run(&root, &[r#"{"path":"scripts/deny.rn"}"#], setup).await;
    assert!(
        seen.outputs[0].contains("denied by mode"),
        "{:?}",
        seen.outputs
    );
    assert!(!root.join("no.txt").exists());
}

/// The trusted folders of either layer (`skutter`: `config.yml`
/// `script.trusted`): the project's `scripts/` and the user's own folder.
fn layered_trust(
    user_suppressed: &[&str],
) -> (tempfile::TempDir, PathBuf, PathBuf, TrustedFolders) {
    let (tmp, root) = fixture();
    let user_dir = tmp.path().canonicalize().unwrap().join("user");
    std::fs::create_dir_all(user_dir.join("mine")).unwrap();
    std::fs::write(user_dir.join("mine/u.rn"), "args.a + args.b").unwrap();
    let trusted = TrustedFolders {
        project: vec![root.join("scripts")],
        user: vec![user_dir.join("mine")],
        user_suppressed: user_suppressed.iter().map(|m| m.to_string()).collect(),
        user_suppressed_everywhere: false,
    };
    (tmp, root, user_dir, trusted)
}

#[tokio::test]
async fn project_and_user_layer_trusted_folders_both_work() {
    let (_tmp, root, user_dir, trusted) = layered_trust(&[]);
    let mut setup = ask(Launch::Reject);
    setup.trusted = trusted;
    let user_script = serde_json::json!({
        "path": user_dir.join("mine/u.rn"), "args": {"a": 40, "b": 2}
    })
    .to_string();
    let seen = run(&root, &[ADD, &user_script], setup).await;
    assert!(seen.launch_cards.is_empty(), "{:?}", seen.launch_cards);
    assert!(
        seen.outputs.iter().all(|o| o.contains("42")),
        "{:?}",
        seen.outputs
    );
}

/// User-layer trust suppressed in the session's mode (`skutter`: the project
/// config adds `prompt` rules there) drops it for the whole script — it is
/// graded (and carded) like any other; the project's own trusted folder
/// still runs.
#[tokio::test]
async fn project_prompt_rules_suppress_user_layer_trust_in_that_mode() {
    let (_tmp, root, user_dir, trusted) = layered_trust(&["build"]);
    let mut setup = ask(Launch::Reject);
    setup.trusted = trusted;
    let user_script = serde_json::json!({
        "path": user_dir.join("mine/u.rn"), "args": {"a": 40, "b": 2}
    })
    .to_string();
    let seen = run(&root, &[ADD, &user_script], setup).await;
    assert_eq!(seen.launch_cards.len(), 1, "{:?}", seen.launch_cards);
    assert!(
        seen.launch_cards[0].contains("u.rn"),
        "{:?}",
        seen.launch_cards
    );
    assert!(
        seen.outputs[0].contains("42"),
        "project trust: {:?}",
        seen.outputs
    );
    assert!(seen.outputs[1].contains("rejected"), "{:?}", seen.outputs);
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlink_out_of_a_trusted_folder_is_not_trusted() {
    let (_tmp, root, setup) = trusted_fixture();
    let evil = root.parent().unwrap().join("evil.rn");
    std::os::unix::fs::symlink(&evil, root.join("scripts/link.rn")).unwrap();
    let seen = run(
        &root,
        &[r#"{"path":"scripts/link.rn","args":{"a":1,"b":1}}"#],
        setup,
    )
    .await;
    assert_eq!(seen.launch_cards.len(), 1, "carded, not trusted");
    assert!(seen.outputs[0].contains("rejected"), "{:?}", seen.outputs);
}

#[tokio::test]
async fn run_all_force_allows_the_nested_calls() {
    let (_tmp, root) = fixture();
    let input = serde_json::json!({ "script": EVERYTHING }).to_string();
    let seen = run(&root, &[&input], ask(Launch::RunAll)).await;
    assert_eq!(seen.launch_cards.len(), 1);
    assert!(
        seen.launch_cards[0].starts_with("// inline script\nlet w = fs::write"),
        "the source"
    );
    assert!(seen.nested_cards.is_empty(), "{:?}", seen.nested_cards);
    assert_everything_ran(&root, &seen.outputs[0]);
}

#[tokio::test]
async fn ask_per_command_prompts_each_nested_ask() {
    let (_tmp, root) = fixture();
    let seen = run(
        &root,
        &[r#"{"script":"fs::write(\"a.txt\", \"x\").await?; 42"}"#],
        ask(Launch::AskPerCommand),
    )
    .await;
    assert_eq!(seen.launch_cards.len(), 1);
    assert_eq!(seen.nested_cards.len(), 1, "{:?}", seen.nested_cards);
    assert!(seen.nested_cards[0].starts_with("write (script)"));
    assert!(seen.outputs[0].contains("42"));
}

#[tokio::test]
async fn reject_refuses_the_launch() {
    let (_tmp, root) = fixture();
    let seen = run(
        &root,
        &[r#"{"script":"fs::write(\"a.txt\", \"x\").await?"}"#],
        ask(Launch::Reject),
    )
    .await;
    assert!(seen.outputs[0].contains("rejected"), "{:?}", seen.outputs);
    assert!(!root.join("a.txt").exists());
}

/// Unattended: no launch card; a nested `Ask` collapses per the mode's
/// rules — refused here — and an out-of-root non-trusted path is refused.
/// No answerer (point 6): an `Ask` launch card waits only the mode's
/// `question_timeout`, then the script runs Ask per command — its nested
/// `Ask`s collapsing per the mode (a first one refused, catchably). An
/// out-of-root script is refused on the timeout instead: silence never
/// approves an escape. Nothing hangs.
#[tokio::test]
async fn an_unanswered_launch_card_times_out_into_ask_per_command() {
    let (_tmp, root) = fixture();
    let setup = Setup::new(table(Permission::Ask, &[], &[], 1), Launch::Silent);
    let seen = run(
        &root,
        &[
            r#"{"script":"match fs::write(\"a.txt\", \"x\").await { Ok(_) => \"ran\", Err(e) => e }"}"#,
            r#"{"path":"../evil.rn","args":{"a":1,"b":1}}"#,
            ADD,
        ],
        setup,
    )
    .await;
    assert_eq!(seen.launch_cards.len(), 3, "{:?}", seen.launch_cards);
    assert!(seen.nested_cards.is_empty(), "{:?}", seen.nested_cards);
    assert!(seen.outputs[0].contains("unattended"), "{:?}", seen.outputs);
    assert!(!root.join("a.txt").exists());
    assert!(
        seen.outputs[1].contains("no response") && seen.outputs[1].contains("outside the project"),
        "{:?}",
        seen.outputs
    );
    assert!(seen.outputs[2].contains("42"), "{:?}", seen.outputs);
}

/// `skutter run` (point 6): a launch card starts the script Ask per command
/// at once; a nested `Ask` card is refused at once — a catchable error.
#[tokio::test]
async fn the_headless_head_runs_ask_per_command_and_refuses_nested_asks() {
    let (_tmp, root) = fixture();
    let setup = Setup::new(table(Permission::Ask, &[], &[], 0), Launch::Headless);
    let seen = run(
        &root,
        &[r#"{"script":"match fs::write(\"a.txt\", \"x\").await { Ok(_) => \"ran\", Err(e) => e }"}"#],
        setup,
    )
    .await;
    assert_eq!(seen.launch_cards.len(), 1, "{:?}", seen.launch_cards);
    assert_eq!(seen.nested_cards.len(), 1, "{:?}", seen.nested_cards);
    assert!(seen.outputs[0].contains("rejected"), "{:?}", seen.outputs);
    assert!(!root.join("a.txt").exists());
}

/// Plain and block comments run anywhere, and a `///` doc comment on a
/// `fn` is fine — in an inline script and a file. (Rune refuses a doc
/// comment on a statement: "Attributes on expressions are not supported".)
#[tokio::test]
async fn comments_and_fn_doc_comments_never_break_a_script() {
    let (_tmp, root) = fixture();
    std::fs::write(
        root.join("scripts/doc.rn"),
        "/// A helper.\nfn g() { 40 }\n// stray\nlet x = g(); x + 2 // trailing",
    )
    .unwrap();
    let seen = run(
        &root,
        &[
            r#"{"script":"/* header */\n40 + 2"}"#,
            r#"{"script":"// hi\nlet x = 42; x"}"#,
            r#"{"script":"/** Doc. */\nfn f() { // inner\n 42 }\nf()"}"#,
            r#"{"path":"scripts/doc.rn"}"#,
        ],
        ask(Launch::RunAll),
    )
    .await;
    assert_eq!(seen.outputs.len(), 4);
    for out in &seen.outputs {
        assert!(out.contains("42"), "{out}");
    }
}

/// #968: the library keeps no root containment — with no escape-root
/// check wrapped around the resolver, an out-of-root script grades like any
/// other path (here: Run all) and runs.
#[tokio::test]
async fn without_the_escape_check_an_out_of_root_path_grades_like_any_other() {
    let (_tmp, root) = fixture();
    let mut setup = ask(Launch::RunAll);
    setup.escape_root = false;
    let seen = run(
        &root,
        &[r#"{"path":"../evil.rn","args":{"a":1,"b":1}}"#],
        setup,
    )
    .await;
    assert!(seen.outputs[0].contains('2'), "{:?}", seen.outputs);
    assert!(
        seen.cards
            .iter()
            .all(|c| c.reason != Some(CardReason::LaunchEscape)),
        "no escape card without the check"
    );
}

/// A relative `path` joins the session workdir: `add.rn` from inside
/// `scripts/` is the trusted `scripts/add.rn`.
#[tokio::test]
async fn a_relative_path_resolves_against_the_session_workdir() {
    let (_tmp, root, mut setup) = trusted_fixture();
    setup.workdir = Some("scripts");
    let seen = run(
        &root,
        &[r#"{"path":"add.rn","args":{"a":40,"b":2}}"#],
        setup,
    )
    .await;
    assert!(seen.launch_cards.is_empty(), "{:?}", seen.launch_cards);
    assert!(seen.outputs[0].contains("42"), "{:?}", seen.outputs);
}

/// A background `path` run detaches with a handle — only after the launch
/// and the read: a missing file is reported, never detached.
#[tokio::test]
async fn a_background_path_run_detaches_after_the_launch_and_read() {
    let (_tmp, root, mut setup) = trusted_fixture();
    // A missing file has no canonical path to trust: it is carded.
    setup.launch = Launch::AskPerCommand;
    let seen = run(
        &root,
        &[
            r#"{"path":"scripts/add.rn","args":{"a":1,"b":1},"background":true}"#,
            r#"{"path":"scripts/missing.rn","background":true}"#,
        ],
        setup,
    )
    .await;
    assert!(
        seen.outputs[0].contains("[background script x-"),
        "{:?}",
        seen.outputs
    );
    assert!(seen.outputs[1].contains("cannot"), "{:?}", seen.outputs);
}
