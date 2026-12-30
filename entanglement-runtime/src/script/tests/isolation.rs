//! #1019 round 2: one bad input — a script library, a colliding host function, a
//! print loop, a half-valid argument list — stays the problem of the script
//! that touches it.

use super::{binding, Harness};
use crate::host_ns::{ScriptArg, ScriptCommand};
use crate::script::namespaces::HostEntry;
use crate::script_library::Library;

/// #1020: a library that does not compile in this run (it names an MCP
/// server the run has not connected) is left out alone: an unrelated
/// script, and one that reaches it but calls a sound library, still run;
/// a script calling it gets the missing item, why the library was left
/// out, and the `mcp_tools` hint.
#[tokio::test]
async fn a_failing_library_is_dropped_alone() {
    let h = Harness {
        libraries: vec![
            Library::for_test("jira", "pub async fn issue() { mcp::jira::get(#{}).await }"),
            Library::for_test("num", "pub fn dbl(n) { n * 2 }"),
        ],
        mcp: crate::script::namespaces::McpView::for_test(&["jira"], &[]),
        ..Harness::default()
    };
    let h = &h;
    let ok = move |s: &'static str| async move { h.run(s, |_, _| Ok(String::new())).await.result };
    assert_eq!(ok("1 + 1").await.unwrap(), "2");
    // `jira` named in a string is not reached, so never compiled in.
    assert_eq!(
        ok(r#"let _ = "jira::x"; num::dbl(21)"#).await.unwrap(),
        "42"
    );
    let err = ok("jira::issue().await").await.unwrap_err();
    assert!(err.contains("Missing item"), "{err}");
    assert!(
        err.contains("script library `jira` does not compile in this run"),
        "{err}"
    );
}

/// #1020: a script's own root item wins its name — the same-named
/// library is left out, with a note when the script then fails — and a
/// library defining a function named like another library still runs.
#[tokio::test]
async fn a_script_item_or_a_function_named_like_a_library_never_clashes() {
    let h = Harness {
        libraries: vec![
            Library::for_test("deploy", r#"pub fn run() { "lib" }"#),
            Library::for_test("pages", r#"pub fn search() { "p" }"#),
            Library::for_test("search", r#"pub fn find() { pages::search() + "s" }"#),
        ],
        ..Harness::default()
    };
    let run = |s: &'static str| {
        let h = &h;
        async move { h.run(s, |_, _| Ok(String::new())).await.result }
    };
    let own = r#"mod deploy { pub fn run() { "mine" } } deploy::run()"#;
    assert_eq!(run(own).await.unwrap(), r#""mine""#);
    let err = run("fn deploy() { 1 } deploy::run()").await.unwrap_err();
    assert!(err.contains("Missing item"), "{err}");
    assert!(err.contains("the script defines its own `deploy`"), "{err}");
    let both = "[pages::search(), search::find()]";
    assert_eq!(run(both).await.unwrap(), r#"["p","ps"]"#);
}

/// #1020: a script's own syntax error is reported against the script —
/// never blamed on a library spliced after it.
#[tokio::test]
async fn a_script_syntax_error_blames_no_library() {
    let h = Harness {
        libraries: vec![Library::for_test("num", "pub fn dbl(n) { n * 2 }")],
        ..Harness::default()
    };
    let err = h
        .run("num::dbl(1);\nlet x = (1 +", |_, _| Ok(String::new()))
        .await
        .result
        .unwrap_err();
    assert!(!err.contains("script library"), "{err}");
    assert!(err.contains("script:2"), "the script's own line: {err}");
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
