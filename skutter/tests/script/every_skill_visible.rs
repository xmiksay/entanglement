//! ADR-0229: every skill is model-visible. Through the real executor, the
//! model lists a project skill (and its `lib.rn` as the library named
//! after it, ADR-0271), loads it, and calls the library from a script.

use entanglement_core::Permission;
use skutter::skills::{libraries, load_registry};

use super::launch_harness::{fixture, run_calls, table, Launch, Setup};
use super::no_user;

#[tokio::test]
async fn a_skill_is_listed_loaded_and_scriptable() {
    let (_tmp, root) = fixture();
    let dir = root.join(".entanglement/skills/deploy");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: deploy\ndescription: ship it\n---\nDeploy steps.\n",
    )
    .unwrap();
    std::fs::write(dir.join("lib.rn"), r#"pub fn ship() { "shipped" }"#).unwrap();
    let mut setup = Setup::new(table(Permission::Allow, &[], &[], 0), Launch::RunAll);
    setup.skills = load_registry(&root, &no_user(&root)).unwrap();
    setup.libraries = libraries(&setup.skills);

    let seen = run_calls(
        &root,
        &[
            ("list_skills", "{}"),
            ("load_skill", r#"{"skill_name":"deploy"}"#),
            ("script", r#"{"script":"deploy::ship()"}"#),
        ],
        setup,
    )
    .await;

    assert_eq!(seen.outputs.len(), 3, "{:?}", seen.outputs);
    assert!(
        seen.outputs[0].contains("deploy — ship it") && seen.outputs[0].contains("deploy::ship()"),
        "{:?}",
        seen.outputs
    );
    assert!(
        seen.outputs[1].contains("skill_id: deploy"),
        "{:?}",
        seen.outputs
    );
    assert!(seen.outputs[2].contains("shipped"), "{:?}", seen.outputs);
}
