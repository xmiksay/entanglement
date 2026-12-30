//! #1019 round 2: one bad input — a skill lib, a colliding host function, a
//! print loop, a half-valid argument list — stays the problem of the script
//! that touches it.

use super::{binding, Harness};
use crate::host_ns::{CommandOutput, ScriptArg, ScriptCommand};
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
    let both = skill_source(&skills, "skill::jira skill::num");
    assert!(
        both.contains("mcp::jira") && both.contains("fn dbl"),
        "{both}"
    );
    assert!(!skill_source(&skills, "1 + 1").contains("mod skill"));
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

fn command(split_output: Option<fn(&str, Option<i32>) -> CommandOutput>) -> Harness {
    Harness {
        command: Some((
            "sh".into(),
            ScriptCommand {
                command_key: "command",
                workdir_key: None,
                budget_key: None,
                split_output,
            },
        )),
        ..Harness::default()
    }
}

/// The command tool's split hook gives `Output` its parts.
#[tokio::test]
async fn the_command_tools_split_fills_status_stdout_and_stderr() {
    fn split(text: &str, _: Option<i32>) -> CommandOutput {
        let (out, err) = text.split_once('|').unwrap_or((text, ""));
        CommandOutput {
            code: Some(7),
            stdout: out.into(),
            stderr: err.into(),
        }
    }
    let ran = command(Some(split))
        .run(
            r#"let o = process::Command::new("x").output().await?;
               [o.status.code(), o.status.success(), o.stdout, o.stderr]"#,
            |_, _| Ok("out|err".into()),
        )
        .await;
    assert_eq!(ran.result.unwrap(), r#"[7,false,"out","err"]"#);
}

/// `args` with one non-string word adds none of them: the command the
/// script still holds runs with only what it had.
#[tokio::test]
async fn a_bad_args_list_adds_nothing() {
    let ran = command(None)
        .run(
            r#"let c = process::Command::new("ls");
               let bad = c.args(["-l", 3]);
               c.output().await?;
               bad.is_err()"#,
            |_, _| Ok(String::new()),
        )
        .await;
    assert_eq!(ran.result.unwrap(), "true");
    assert_eq!(ran.calls[0].1, serde_json::json!({"command": "ls"}));
}

/// A blocking run's prints keep their tail under the background cap, led
/// by a note of what was dropped.
#[test]
fn foreground_prints_are_capped() {
    let mut prints = crate::script::Prints::default();
    let line = "x".repeat(1023) + "\n";
    for _ in 0..300 {
        prints.push(&line);
    }
    prints.push("last\n");
    let text = prints.text();
    assert!(
        text.starts_with("[") && text.contains("bytes of older print output dropped]\n"),
        "{}",
        &text[..80]
    );
    assert!(text.ends_with("last\n"));
    assert!(text.len() < 256 * 1024 + 64, "{}", text.len());
}
