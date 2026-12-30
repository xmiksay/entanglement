//! #1019 round 2: one bad input — a skill lib, a colliding host function, a
//! print loop, a half-valid argument list — stays the problem of the script
//! that touches it.

use super::{binding, Harness};
use crate::host_ns::{ScriptArg, ScriptCommand};
use crate::script::namespaces::{skill_source, HostEntry};
use crate::skills::{lib_rn, SkillMeta, SkillRegistry};

fn skill(name: &str, source: &str) -> SkillMeta {
    SkillMeta {
        name: name.into(),
        description: "d".into(),
        root_dir: None,
        body: String::new(),
        lib: Some(lib_rn::compile(name, source).unwrap()),
    }
}

/// A lib naming an MCP server this run has not connected compiles in only
/// for a script that calls it: an unrelated script, and one calling a
/// sound lib, still run.
#[tokio::test]
async fn a_lib_naming_a_missing_server_breaks_only_its_callers() {
    let mut skills = SkillRegistry::default();
    skills.insert(skill(
        "jira",
        "pub async fn issue() { mcp::jira::get(#{}).await }",
    ));
    skills.insert(skill("num", "pub fn dbl(n) { n * 2 }"));
    // The lib really is broken in this run: compiled in, it fails.
    let called = |s: &str| crate::script::mcp_launch::references(s, &skills).skills;
    let both = skill_source(&skills, &called("skill::jira skill::num"));
    assert!(
        both.contains("mcp::jira") && both.contains("fn dbl"),
        "{both}"
    );
    assert!(!skill_source(&skills, &called("1 + 1")).contains("mod skill"));
    let h = Harness {
        skills,
        ..Harness::default()
    };
    let h = &h;
    let ok = move |s: &'static str| async move { h.run(s, |_, _| Ok(String::new())).await.result };
    assert_eq!(ok("1 + 1").await.unwrap(), "2");
    assert_eq!(ok("skill::num::dbl(21)").await.unwrap(), "42");
    let err = ok("skill::jira::issue().await").await.unwrap_err();
    assert!(err.contains("Missing item"), "{err}");
}

/// Two host functions meeting at one identifier, or one landing on a tool
/// binding's path, are skipped — the first claim wins — instead of
/// failing the context for every script.
#[tokio::test]
async fn a_colliding_host_function_is_skipped() {
    let entry = |ns: &str, f: &str, tool: &str| HostEntry {
        ns: ns.into(),
        fn_name: f.into(),
        tool: tool.into(),
    };
    let h = Harness {
        tool_bindings: vec![(
            "write".into(),
            binding("fs::write", &[("path", ScriptArg::Str)]),
        )],
        host: vec![
            entry("infra", "page-edit", "first"),
            entry("infra", "page_edit", "second"),
            entry("fs", "write", "shadow"),
            entry("fs", "other", "other"),
        ],
        ..Harness::default()
    };
    let ran = h
        .run(
            r#"[infra::page_edit(#{}).await?, fs::write("a").await?, fs::other(#{}).await?]"#,
            |tool, _| Ok(tool.to_string()),
        )
        .await;
    assert_eq!(ran.result.unwrap(), r#"["first","write","other"]"#);
}

fn command(streams: Option<(Option<i32>, &'static str, &'static str)>) -> Harness {
    Harness {
        command: Some((
            "sh".into(),
            ScriptCommand {
                command_key: "command",
                workdir_key: None,
                budget_key: None,
            },
        )),
        streams,
        ..Harness::default()
    }
}

/// The command tool's streams give `Output` its parts — never its text,
/// which a stream could imitate (`[stderr]` printed to stdout).
#[tokio::test]
async fn the_command_tools_streams_fill_status_stdout_and_stderr() {
    let ran = command(Some((Some(7), "out\n[stderr]\nx", "err")))
        .run(
            r#"let o = process::Command::new("x").output().await?;
               [o.status.code(), o.status.success(), o.stdout, o.stderr]"#,
            |_, _| Ok("[exit 7]\nout\n[stderr]\nx[stderr]\nerr".into()),
        )
        .await;
    assert_eq!(ran.result.unwrap(), r#"[7,false,"out\n[stderr]\nx","err"]"#);
}

/// `args` with one non-string word poisons the command: its `output`,
/// `status` and a spawned child's `wait*` are `Err(invalid)` and the
/// program never runs — `git clean -n <int>` must not run a bare `git`.
#[tokio::test]
async fn a_bad_args_list_poisons_the_command() {
    let ran = command(None)
        .run(
            r#"let a = process::Command::new("git");
               let bad = a.args(["clean", "-n", 3]);
               let status = match a.status().await { Ok(_) => "ran", Err(e) => e.code };
               let b = process::Command::new("git");
               b.args([1]);
               let output = match b.output().await { Ok(_) => "ran", Err(e) => e.code };
               let d = process::Command::new("git");
               d.args(["clean", 3]);
               let child = d.spawn()?;
               let waited = match child.wait_with_output().await {
                   Ok(_) => "ran",
                   Err(e) => e.message,
               };
               [bad.is_err(), status, output, waited]"#,
            |_, _| Ok(String::new()),
        )
        .await;
    let out = ran.result.unwrap();
    assert!(
        out.starts_with(r#"[true,"invalid","invalid","#) && out.contains("does not run"),
        "{out}"
    );
    assert!(ran.calls.is_empty(), "the program never runs");
}
