//! #838, #1022: every worked example of skutter's addendum to the `script`
//! guide skill runs verbatim through the real `script` tool and host tools,
//! so a doc edit that reintroduces the `for f in host::glob(...)`
//! character-iteration bug (or any other non-running snippet) fails here
//! instead of silently misleading the model. The runtime's own sections run
//! in `entanglement-runtime` against stub tools.

use entanglement_core::{Permission, PermissionProfile, SessionId};

use super::{collect, one_profile, prompt, script_output, spawn_with_script_exec, TempDir};

/// Every ```rune block of the addendum, in order.
fn examples() -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = skutter::skills::SCRIPT_ADDENDUM;
    while let Some((_, after)) = rest.split_once("```rune\n") {
        let (body, tail) = after.split_once("```").expect("an unclosed ```rune block");
        out.push(body.to_string());
        rest = tail;
    }
    out
}

/// Run `script` in a project holding `lib.rs`, `tests.rs` and `old.rs`.
async fn run(tag: &str, script: &str) -> (String, TempDir) {
    let dir = TempDir::new(tag);
    std::fs::write(dir.path.join("lib.rs"), "fn a() {}\n").unwrap();
    std::fs::write(dir.path.join("tests.rs"), "fn t() {}\n").unwrap();
    std::fs::write(dir.path.join("old.rs"), "old_name(1); old_name(2);\n").unwrap();
    let holly = spawn_with_script_exec(
        script,
        &dir.path,
        one_profile("build", PermissionProfile::new(Permission::Allow)),
        true,
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "build").await;
    let out = script_output(&collect(sub, &sid).await)
        .unwrap_or_else(|| panic!("example {tag} no longer runs:\n{script}"));
    (out, dir)
}

#[tokio::test]
async fn every_addendum_example_runs() {
    let examples = examples();
    assert_eq!(examples.len(), 3, "an example went missing");

    let (kept, _dir) = run("guide-glob", &examples[0]).await;
    assert!(
        kept.contains("tests.rs") && !kept.contains("lib.rs"),
        "the glob example keeps only the test file: {kept}"
    );

    let (renamed, dir) = run("guide-edit", &examples[1]).await;
    assert!(renamed.contains("renamed"), "{renamed}");
    assert_eq!(
        std::fs::read_to_string(dir.path.join("old.rs")).unwrap(),
        "new_name(1); new_name(2);\n"
    );

    let (listed, _dir) = run("guide-process", &examples[2]).await;
    for file in ["lib.rs", "old.rs", "tests.rs"] {
        assert!(listed.contains(file), "{file}: {listed}");
    }
}
