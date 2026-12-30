//! Tool bindings, the `http` module and the generated namespaces.

use super::{binding, Harness};
use crate::host_ns::ScriptArg;
use crate::script::namespaces::{HostEntry, McpView};
use crate::script_library::Library;

const RUN_PARAMS: &[(&str, ScriptArg)] = &[
    ("command", ScriptArg::Str),
    ("n", ScriptArg::Int),
    ("quiet", ScriptArg::Bool),
    ("opts", ScriptArg::Map),
];

fn with(bindings: &[(&str, crate::host_ns::ScriptBinding)]) -> Harness {
    Harness {
        tool_bindings: bindings
            .iter()
            .map(|(tool, b)| (tool.to_string(), *b))
            .collect(),
        ..Harness::default()
    }
}

/// #933/#1019: positional args marshal under their keys, a `Map` merges in,
/// the budget key carries the run's remaining whole seconds, and the
/// binding resolves to `Ok(text)`.
#[tokio::test]
async fn a_tool_binding_marshals_positional_args_by_key() {
    let mut run = binding("host::run", RUN_PARAMS);
    run.budget_key = Some("timeout");
    let ran = with(&[("bash", run)])
        .run(
            r#"host::run("echo hi", 3, true, #{workdir: "/tmp", list: ["a", 1]}).await?"#,
            |_, _| Ok("ok".into()),
        )
        .await;
    assert_eq!(ran.result.unwrap(), r#""ok""#);
    let (tool, mut input, path) = ran.calls.into_iter().next().unwrap();
    assert_eq!((tool.as_str(), path), ("bash", None));
    let secs = input["timeout"].as_u64().unwrap();
    assert!((1..=5).contains(&secs), "{secs}");
    input.as_object_mut().unwrap().remove("timeout");
    assert_eq!(
        input,
        serde_json::json!({
            "command": "echo hi", "n": 3, "quiet": true,
            "workdir": "/tmp", "list": ["a", 1]
        })
    );
}

#[tokio::test]
async fn a_wrong_argument_type_and_a_failed_call_are_errs() {
    let h = with(&[("fetch", binding("docs::fetch", &[("path", ScriptArg::Str)]))]);
    let ran = h
        .run(
            r#"match docs::fetch(1).await { Ok(_) => "ran", Err(e) => [e.code, e.message] }"#,
            |_, _| Ok(String::new()),
        )
        .await;
    let out = ran.result.unwrap();
    assert!(out.starts_with(r#"["invalid","#), "{out}");
    assert!(out.contains("`path` must be a string"), "{out}");
    assert!(ran.calls.is_empty(), "a bad call never reaches the seam");
    let ran = h
        .run(
            r#"match docs::fetch("a").await { Ok(_) => "ran", Err(e) => [e.code, `${e}`] }"#,
            |_, _| Err("it broke".into()),
        )
        .await;
    assert_eq!(ran.result.unwrap(), r#"["tool_error","it broke"]"#);
    // Uncaught, the run's error is the message.
    let ran = h
        .run(r#"docs::fetch("a").await?"#, |_, _| Err("it broke".into()))
        .await;
    assert_eq!(ran.result.unwrap_err(), "it broke");
}

/// A map argument's key and a positional parameter never overwrite each
/// other, whichever comes first.
#[tokio::test]
async fn a_map_key_colliding_with_a_parameter_is_invalid_either_way() {
    let map_last = binding(
        "host::a",
        &[("command", ScriptArg::Str), ("opts", ScriptArg::Map)],
    );
    let map_first = binding(
        "host::b",
        &[("opts", ScriptArg::Map), ("command", ScriptArg::Str)],
    );
    let ran = with(&[("a", map_last), ("b", map_first)])
        .run(
            r#"let a = match host::a("ls", #{command: "rm"}).await { Ok(_) => "ran", Err(e) => e.message };
               let b = match host::b(#{command: "rm"}, "ls").await { Ok(_) => "ran", Err(e) => e.message };
               [a, b]"#,
            |_, _| Ok(String::new()),
        )
        .await;
    assert_eq!(
        ran.result.unwrap(),
        r#"["`host::a`: `command` is set twice","`host::b`: `command` is set twice"]"#
    );
    assert!(ran.calls.is_empty());
}

/// A `json` binding resolves to the parsed reply; a non-JSON reply is an Err.
#[tokio::test]
async fn a_json_binding_parses_its_reply() {
    let mut find = binding("host::find", &[("pattern", ScriptArg::Str)]);
    find.json = true;
    let h = with(&[("glob", find)]);
    let ran = h
        .run(r#"host::find("*").await?.files[0]"#, |_, _| {
            Ok(r#"{"files":["a"]}"#.into())
        })
        .await;
    assert_eq!(ran.result.unwrap(), r#""a""#);
    let ran = h
        .run(r#"host::find("*").await.is_err()"#, |_, _| Ok("no".into()))
        .await;
    assert_eq!(ran.result.unwrap(), "true");
}

/// #1019: the compat module shape — `fs::write(path, contents).await`.
#[tokio::test]
async fn a_compat_module_binding_is_called_at_its_path() {
    let write = binding(
        "fs::write",
        &[("path", ScriptArg::Str), ("content", ScriptArg::Str)],
    );
    let ran = with(&[("write", write)])
        .run(r#"fs::write("a.txt", "x").await?; 1"#, |_, _| {
            Ok("wrote".into())
        })
        .await;
    assert_eq!(ran.result.unwrap(), "1");
    assert_eq!(
        ran.calls[0].1,
        serde_json::json!({"path": "a.txt", "content": "x"})
    );
}

/// ADR-0227/#1019: the `http` module marshals into the `http` tool's input.
#[tokio::test]
async fn the_http_module_marshals_method_url_headers_and_body() {
    let h = Harness {
        http: true,
        ..Harness::default()
    };
    let ran = h
        .run(
            r#"let a = http::get("https://a.io/x").await?.text().await?;
               let c = http::Client::new();
               let b = c.post("https://a.io/y").header("X-A", "1").json(#{q: 1})
                   .send().await?.json().await?;
               [a, b]"#,
            |_, input| {
                Ok(if input["method"] == "GET" {
                    "body".into()
                } else {
                    r#"{"ok":true}"#.into()
                })
            },
        )
        .await;
    assert_eq!(ran.result.unwrap(), r#"["body",{"ok":true}]"#);
    assert!(ran.calls.iter().all(|(tool, _, _)| tool == "http"));
    let post = &ran.calls[1].1;
    assert_eq!(post["method"], "POST");
    assert_eq!(post["headers"]["X-A"], "1");
    assert_eq!(post["headers"]["Content-Type"], "application/json");
    assert_eq!(post["body"], r#"{"q":1}"#);
}

#[tokio::test]
async fn a_failed_request_is_an_err() {
    let h = Harness {
        http: true,
        ..Harness::default()
    };
    let ran = h
        .run(
            r#"match http::get("https://a.io").await { Ok(_) => "ok", Err(e) => e.message }"#,
            |_, _| Err("HTTP 404 from https://a.io/".into()),
        )
        .await;
    assert_eq!(ran.result.unwrap(), r#""HTTP 404 from https://a.io/""#);
}

fn mcp(entries: &[(&str, &str)]) -> McpView {
    let servers: Vec<&str> = entries.iter().map(|(s, _)| *s).collect();
    McpView::for_test_tools(&servers, entries)
}

#[tokio::test]
async fn mcp_tools_are_called_under_their_registered_name() {
    let h = Harness {
        mcp: mcp(&[("my-gh", "search.issues"), ("my-gh", "match")]),
        ..Harness::default()
    };
    let ran = h
        .run(
            r#"mcp::my_gh::search_issues(#{q: "x"}).await?; mcp::my_gh::match_(#{}).await?; 1"#,
            |_, _| Ok(String::new()),
        )
        .await;
    assert_eq!(ran.result.unwrap(), "1");
    let names: Vec<_> = ran
        .calls
        .iter()
        .map(|(t, i, p)| (t.as_str(), i.to_string(), p.clone().unwrap()))
        .collect();
    assert_eq!(
        names,
        [
            (
                entanglement_core::mcp_tool_name("my-gh", "search.issues").as_str(),
                r#"{"q":"x"}"#.to_string(),
                "mcp::my_gh::search_issues".to_string()
            ),
            (
                "mcp__my-gh__match",
                "{}".to_string(),
                "mcp::my_gh::match_".to_string()
            )
        ]
    );
}

#[tokio::test]
async fn a_host_namespace_wraps_its_call() {
    let h = Harness {
        host: vec![HostEntry {
            ns: "infra".into(),
            fn_name: "page-edit".into(),
            tool: "invoke".into(),
        }],
        ..Harness::default()
    };
    let ran = h
        .run(r#"infra::page_edit(#{id: 1}).await?"#, |_, _| {
            Ok("done".into())
        })
        .await;
    assert_eq!(ran.result.unwrap(), r#""done""#);
    assert_eq!(ran.calls[0].0, "invoke");
    assert_eq!(
        ran.calls[0].1,
        serde_json::json!({"tool": "page-edit", "args": {"id": 1}})
    );
    assert_eq!(ran.calls[0].2.as_deref(), Some("infra::page_edit"));
}

fn lib(name: &str, source: &str) -> Library {
    Library::for_test(name, source)
}

/// #1020: a library is the `<library>` module: its `pub fn`s compose the
/// bindings and each other; a private `fn` stays private. Only the binding
/// calls inside reach the seam — the library call itself is no call.
#[tokio::test]
async fn libraries_are_modules_composing_the_bindings() {
    let h = Harness {
        mcp: mcp(&[("gh", "find")]),
        libraries: vec![
            lib(
                "git_tools",
                "pub async fn search(q) { helper(q).await }\n\
                 async fn helper(q) { mcp::gh::find(#{q}).await }\n\
                 pub fn twice(n) { num::dbl(n) }\n\
                 pub fn again(n) { self::twice(n) }",
            ),
            lib("num", "pub fn dbl(n) { n * 2 }"),
        ],
        ..Harness::default()
    };
    let ran = h
        .run(
            r#"[git_tools::search("bug").await?, git_tools::twice(21), git_tools::again(1)]"#,
            |tool, input| Ok(format!("{tool} {input}")),
        )
        .await;
    assert_eq!(
        ran.result.unwrap(),
        r#"["mcp__gh__find {\"q\":\"bug\"}",42,2]"#
    );
    assert_eq!(ran.calls.len(), 1, "only the binding call is dispatched");
    assert_eq!(ran.calls[0].0, "mcp__gh__find");
    assert_eq!(ran.calls[0].2.as_deref(), Some("mcp::gh::find"));
    let err = h
        .run(r#"git_tools::helper(1)"#, |_, _| Ok(String::new()))
        .await
        .result
        .unwrap_err();
    assert!(err.contains("private"), "{err}");
}

/// #1020: two libraries' same-named functions never meet.
#[tokio::test]
async fn same_named_functions_of_two_libraries_stay_apart() {
    let h = Harness {
        libraries: vec![
            lib("a", r#"pub fn who() { "a" }"#),
            lib("b", r#"pub fn who() { "b" }"#),
        ],
        ..Harness::default()
    };
    let ran = h
        .run("[a::who(), b::who()]", |_, _| Ok(String::new()))
        .await;
    assert_eq!(ran.result.unwrap(), r#"["a","b"]"#);
}

/// #1020: the 0.8 `skill::<skill>::<fn>` namespace is gone — no alias.
#[tokio::test]
async fn the_old_skill_namespace_is_refused() {
    let h = Harness {
        libraries: vec![lib("git", "pub fn log(n) { n }")],
        ..Harness::default()
    };
    let err = h
        .run("skill::git::log(1)", |_, _| Ok(String::new()))
        .await
        .result
        .unwrap_err();
    assert!(err.contains("Missing item"), "{err}");
    assert!(
        err.contains("the `skill::<skill>::<fn>` namespace is gone (0.9)")
            && err.contains("`<library>::<fn>(...)`"),
        "the run's error carries the hint: {err}"
    );
    // The library itself, by its own name, is the way.
    let ran = h.run("git::log(1)", |_, _| Ok(String::new())).await;
    assert_eq!(ran.result.unwrap(), "1");
}

/// #1019: `process::Command` runs the command tool once, its words
/// shell-quoted into one graded command line.
#[tokio::test]
async fn process_command_runs_the_command_tool() {
    let h = Harness {
        command: Some((
            "bash".into(),
            crate::host_ns::ScriptCommand {
                command_key: "command",
                workdir_key: Some("workdir"),
                budget_key: None,
            },
        )),
        ..Harness::default()
    };
    let ran = h
        .run(
            r#"let c = process::Command::new("git");
               c.arg("log"); c.args(["-n", "1 2"]); c.current_dir("sub");
               let out = c.output().await?;
               [out.status.success(), out.status.code(), out.stdout, out.stderr]"#,
            |_, _| Ok("abc".into()),
        )
        .await;
    assert_eq!(ran.result.unwrap(), r#"[true,0,"abc",""]"#);
    assert_eq!(ran.calls[0].0, "bash");
    assert_eq!(
        ran.calls[0].1,
        serde_json::json!({"command": "git log -n '1 2'", "workdir": "sub"})
    );
}
