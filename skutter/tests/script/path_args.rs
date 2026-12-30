//! ADR-0228: `script` runs a predefined script by `path` and binds `args` as
//! a fresh copy per run for both run kinds (#1019); `script` XOR `path` is validated before
//! the launch; the launch card shows the source read once. Plus the skill
//! side: a skill's `lib.rn` is the library named after it (ADR-0271).

use std::path::Path;
use std::sync::Arc;

use entanglement_core::Permission;
use entanglement_runtime::skills::LoadSkillTool;
use entanglement_runtime::Tool;
use skutter::skills::load_registry;

use super::launch_harness::{fixture, run, table, Launch, Setup, ADD};
use super::no_user;

fn allow(launch: Launch) -> Setup {
    Setup::new(table(Permission::Allow, &[], &[], 0), launch)
}

/// The card shows the very source the runtime read — the model never reads
/// the file — and the approved run evaluates it with its `args`.
#[tokio::test]
async fn a_path_run_cards_the_source_and_runs_it_with_args() {
    let (_tmp, root) = fixture();
    let ask = Setup::new(table(Permission::Ask, &[], &[], 0), Launch::AskPerCommand);
    let seen = run(&root, &[ADD], ask).await;
    assert_eq!(
        seen.launch_cards,
        vec!["// path: \"scripts/add.rn\"\n// args: {\"a\":40,\"b\":2}\nargs.a + args.b"]
    );
    assert!(seen.outputs[0].contains("42"), "{:?}", seen.outputs);
}

/// A non-trusted path outside the root keeps the escape-root warning — on
/// the same launch card, never a second prompt.
#[tokio::test]
async fn an_out_of_root_path_warns_on_the_one_launch_card() {
    let (_tmp, root) = fixture();
    let seen = run(
        &root,
        &[r#"{"path":"../evil.rn","args":{"a":40,"b":2}}"#],
        allow(Launch::AskPerCommand),
    )
    .await;
    let evil = root.parent().unwrap().join("evil.rn");
    assert_eq!(seen.launch_cards.len(), 1);
    assert!(
        seen.launch_cards[0].ends_with(&format!(
            "⚠ runs a script outside the project root: {}",
            evil.display()
        )),
        "{:?}",
        seen.launch_cards
    );
    assert!(seen.nested_cards.is_empty());
    assert!(seen.outputs[0].contains("42"), "{:?}", seen.outputs);
}

/// #1019: `args` is a fresh copy per run, for either kind — assigning to it
/// or to a field changes only the running script's copy.
#[tokio::test]
async fn args_are_a_fresh_copy_per_run_in_both_run_kinds() {
    let (_tmp, root) = fixture();
    std::fs::write(root.join("scripts/mutate.rn"), "args.a = 0; args.a").unwrap();
    let seen = run(
        &root,
        &[
            r#"{"script":"args.n * 2","args":{"n":21}}"#,
            ADD,
            r#"{"script":"args = #{}; args.len()","args":{"n":1}}"#,
            r#"{"path":"scripts/mutate.rn","args":{"a":5}}"#,
            r#"{"script":"args.len()"}"#,
            r#"{"script":"args.a","args":{"a":5}}"#,
        ],
        allow(Launch::AskPerCommand),
    )
    .await;
    assert!(seen.outputs[0].contains("42"), "{:?}", seen.outputs);
    assert!(seen.outputs[1].contains("42"), "{:?}", seen.outputs);
    assert!(seen.outputs[2].ends_with("=> 0"), "{:?}", seen.outputs);
    assert!(seen.outputs[3].ends_with("=> 0"), "{:?}", seen.outputs);
    assert!(
        seen.outputs[4].ends_with("=> 0"),
        "args is #{{}} when absent"
    );
    assert!(seen.outputs[5].ends_with("=> 5"), "{:?}", seen.outputs);
}

#[tokio::test]
async fn xor_and_type_violations_are_declined_before_the_launch() {
    let (_tmp, root) = fixture();
    let seen = run(
        &root,
        &[
            r#"{"script":"1","path":"scripts/add.rn"}"#,
            r#"{"args":{"a":1}}"#,
            r#"{"path":"scripts/add.rn","args":[1]}"#,
            r#"{"path":"scripts/add.rn","arguments":{"a":1}}"#,
        ],
        allow(Launch::RunAll),
    )
    .await;
    assert!(seen.launch_cards.is_empty(), "no card for a bad call");
    assert!(seen.outputs[0].contains("not both"), "{}", seen.outputs[0]);
    assert!(
        seen.outputs[1].contains("exactly one of"),
        "{}",
        seen.outputs[1]
    );
    assert!(seen.outputs[2].contains("`args` must be an object"));
    assert!(seen.outputs[3].contains("unknown key `arguments`"));
}

fn write_skill(dir: &Path, name: &str, front: &str) -> std::path::PathBuf {
    let skill = dir.join(name);
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: d\n{front}---\nBody of {name}.\n"),
    )
    .unwrap();
    skill
}

/// `load_skill` = body then the refs (the `lib.rn` among them, runnable by
/// `path`); a skill is a description only — its `lib.rn` is the library
/// `list_skills` lists, signatures with their doc comments (ADR-0271).
#[tokio::test]
async fn a_skill_lib_is_listed_as_its_library() {
    let tmp = tempfile::tempdir().unwrap();
    let skills = tmp.path().join(".entanglement/skills");
    let dir = write_skill(&skills, "git-tools", "");
    std::fs::write(
        dir.join("lib.rn"),
        "/// Files changed since `rev`.\n/// One path per entry.\npub fn changed(rev) { [] }\n\
         /** Count commits. */\npub fn count() { 0 }\nfn hidden() { 1 }",
    )
    .unwrap();
    let reg = load_registry(tmp.path(), &no_user(tmp.path())).unwrap();
    let libs = skutter::skills::libraries(&reg);
    assert_eq!(libs.len(), 1);
    let listed: Vec<String> = libs[0]
        .check()
        .unwrap()
        .into_iter()
        .map(|f| format!("{} — {}", f.signature, f.doc.replace('\n', " ")))
        .collect();
    assert_eq!(
        listed,
        [
            "git_tools::changed(rev) — Files changed since `rev`. One path per entry.",
            "git_tools::count() — Count commits."
        ]
    );
    let tool = LoadSkillTool::new(Arc::new(std::sync::RwLock::new(Arc::new(reg))));
    let out = tool.run(r#"{"skill_name":"git-tools"}"#).await.unwrap();
    assert!(
        out.contains("Body of git-tools.\n\navailable_refs"),
        "{out}"
    );
    assert!(out.contains(&dir.join("lib.rn").display().to_string()));
}
