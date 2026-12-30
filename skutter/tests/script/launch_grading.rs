//! ADR-0228: the `script` launch is graded like any tool — mode rules (on
//! `script` itself and on the script's canonical `path`), grants — and
//! `auto` (`default: allow`) runs a script with no card while its explicit
//! denies still win.

use std::path::Path;
use std::sync::Arc;

use entanglement_core::{ApprovalScope, Permission};
use entanglement_runtime::mode::ModeTable;

use super::launch_harness::{fixture, run, run_calls, table, Launch, Setup, ADD};

/// Writes `made.txt` — a nested call an `Ask` mode cards.
const WRITE: &str = r#"fs::write("made.txt", "x").await?; "wrote""#;

/// `scripts/w.rn` writes `args.f`; returns a `script` input per target file
/// (so a nested approval's grant never covers the next run's write).
fn write_script(root: &Path) -> impl Fn(&str) -> String {
    std::fs::write(
        root.join("scripts/w.rn"),
        r#"fs::write(args.f, "x").await?; "wrote""#,
    )
    .unwrap();
    |f: &str| serde_json::json!({"path": "scripts/w.rn", "args": {"f": f}}).to_string()
}

fn ask(launch: Launch) -> Setup {
    Setup::new(table(Permission::Ask, &[], &[], 0), launch)
}

fn inline(script: &str) -> String {
    serde_json::json!({ "script": script }).to_string()
}

/// An allow rule on `script` is an Allow: no card, and the script runs Ask
/// per command — its nested write still cards.
#[tokio::test]
async fn an_allow_rule_on_script_runs_without_a_card_asking_per_command() {
    let (_tmp, root) = fixture();
    let setup = Setup::new(table(Permission::Ask, &["script"], &[], 0), Launch::Reject);
    let seen = run(&root, &[&inline(WRITE)], setup).await;
    assert!(seen.launch_cards.is_empty(), "{:?}", seen.launch_cards);
    assert_eq!(seen.nested_cards.len(), 1, "{:?}", seen.nested_cards);
    assert!(root.join("made.txt").exists(), "{:?}", seen.outputs);
}

/// A wider approval grants the exact path: the next launch grades Allow —
/// no card — and still asks per command.
#[tokio::test]
async fn a_path_grant_lifts_the_next_launch_to_ask_per_command() {
    let (_tmp, root) = fixture();
    let input = write_script(&root);
    let mut setup = ask(Launch::AskPerCommand);
    setup.scope = ApprovalScope::Session;
    let seen = run(&root, &[&input("a.txt"), &input("b.txt")], setup).await;
    assert_eq!(seen.launch_cards.len(), 1, "{:?}", seen.launch_cards);
    assert_eq!(seen.nested_cards.len(), 2, "{:?}", seen.nested_cards);
}

/// **Run all** is per run: the grant it came with lifts the launch card, not
/// the force-allow — the second run asks per command.
#[tokio::test]
async fn run_all_is_never_part_of_a_grant() {
    let (_tmp, root) = fixture();
    let input = write_script(&root);
    let mut setup = ask(Launch::RunAll);
    setup.scope = ApprovalScope::Session;
    let seen = run(&root, &[&input("a.txt"), &input("b.txt")], setup).await;
    assert_eq!(seen.launch_cards.len(), 1, "{:?}", seen.launch_cards);
    assert_eq!(
        seen.nested_cards.len(),
        1,
        "only the granted run asks: {:?}",
        seen.nested_cards
    );
}

/// An inline script has no path to key a grant on: approval is once only.
#[tokio::test]
async fn an_inline_approval_is_once_only() {
    let (_tmp, root) = fixture();
    let mut setup = ask(Launch::AskPerCommand);
    setup.scope = ApprovalScope::Session;
    let script = inline("40 + 2");
    let seen = run(&root, &[&script, &script], setup).await;
    assert_eq!(seen.launch_cards.len(), 2, "{:?}", seen.launch_cards);
    assert!(seen.outputs.iter().all(|o| o.contains("42")));
}

/// `script(scripts/*)` matches on the script's canonical root-relative path:
/// a script elsewhere — or a link in `scripts/` pointing elsewhere — cards.
#[tokio::test]
async fn a_scoped_script_rule_grades_on_the_canonical_path() {
    let (_tmp, root) = fixture();
    let setup = || {
        Setup::new(
            table(Permission::Ask, &["script(scripts/*)"], &[], 0),
            Launch::AskPerCommand,
        )
    };
    let other = r#"{"path":"other.rn","args":{"a":1,"b":1}}"#;
    let seen = run(&root, &[ADD, other], setup()).await;
    assert_eq!(seen.launch_cards.len(), 1, "{:?}", seen.launch_cards);
    assert!(seen.launch_cards[0].contains("other.rn"));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.join("other.rn"), root.join("scripts/l.rn")).unwrap();
        let link = r#"{"path":"scripts/l.rn","args":{"a":1,"b":1}}"#;
        let seen = run(&root, &[link], setup()).await;
        assert_eq!(seen.launch_cards.len(), 1, "graded as other.rn");
    }
}

/// The built-in table in `auto`.
fn auto() -> Setup {
    let mut setup = Setup::new(
        Arc::new(ModeTable::builtin().expect("built-in modes")),
        Launch::Reject,
    );
    setup.mode = Some("auto");
    setup
}

/// `auto` lets everything run: no launch card, no nested card.
#[tokio::test]
async fn auto_runs_a_script_with_no_card_and_its_nested_calls_pass() {
    let (_tmp, root) = fixture();
    let seen = run(&root, &[&inline(WRITE)], auto()).await;
    assert!(seen.launch_cards.is_empty(), "{:?}", seen.launch_cards);
    assert!(seen.nested_cards.is_empty(), "{:?}", seen.nested_cards);
    assert!(root.join("made.txt").exists(), "{:?}", seen.outputs);
}

/// A `default: allow` mode's deny rule still wins inside a script (a
/// catchable error).
#[tokio::test]
async fn denies_still_win_where_everything_else_runs() {
    let (_tmp, root) = fixture();
    let try_write = r#"match fs::write("no.txt", "x").await { Ok(_) => "ran", Err(e) => e }"#;
    let allow_but_write = Setup::new(
        table(Permission::Allow, &[], &["write(no.txt)"], 60),
        Launch::Reject,
    );
    let seen = run(&root, &[&inline(try_write)], allow_but_write).await;
    assert!(seen.launch_cards.is_empty(), "{:?}", seen.launch_cards);
    assert!(
        seen.outputs[0].contains("denied by mode"),
        "{:?}",
        seen.outputs
    );
    assert!(!root.join("no.txt").exists());
}

/// The escape-root check still asks in `auto` (Run all / trust pass it) —
/// as any `Ask` there (#968): unattended, the first collapses to a refusal,
/// a retry inside the same run is refused again (#1048), and the model
/// relaunching the script parks a card.
#[tokio::test]
async fn auto_still_asks_before_a_script_reads_outside_the_root() {
    let (_tmp, root) = fixture();
    let script = r#"let r = match host::read("../out.txt").await { Ok(t) => t, Err(e) => e }; let s = host::read("../out.txt").await?; `${r}${s}`"#;
    let script = inline(script);
    let seen = run(&root, &[&script, &script], auto()).await;
    assert!(seen.launch_cards.is_empty(), "{:?}", seen.launch_cards);
    assert_eq!(seen.nested_cards.len(), 1, "{:?}", seen.nested_cards);
    let (first, second) = (&seen.outputs[0], &seen.outputs[1]);
    assert!(
        first.contains("unattended") && !first.contains("outside text"),
        "{first}"
    );
    assert!(second.contains("outside text"), "{second}");
}

/// The write floor applies in `auto` too: unattended, a write of a trusted
/// script collapses to a refusal first, and an identical repeat parks a card.
#[tokio::test]
async fn auto_floors_a_trusted_script_write() {
    let (_tmp, root) = fixture();
    let mut setup = auto();
    setup.trusted = vec![root.join("scripts")].into();
    let write = serde_json::json!({"path": "scripts/new.rn", "content": "1"}).to_string();
    let seen = run_calls(&root, &[("write", &write), ("write", &write)], setup).await;
    assert!(seen.outputs[0].contains("unattended"), "{:?}", seen.outputs);
    assert_eq!(seen.nested_cards.len(), 1, "{:?}", seen.nested_cards);
    assert!(root.join("scripts/new.rn").exists(), "{:?}", seen.outputs);
}
