//! The guide's structure, and every worked example: each ```rune block of
//! the full guide (every section on, a sample binding set) runs through the
//! production compile and VM ([`Harness`]) against stub tools — a library
//! block is checked as a library and compiled into the runs instead.

use std::borrow::Cow;
use std::sync::Arc;

use serde_json::json;

use super::*;
use crate::binding_set::{BindingFn, BindingSet, BindingType};
use crate::host_ns::{ScriptBinding, ScriptCommand};
use crate::script::embedder::Bound;
use crate::script::namespaces::{HostEntry, McpView};
use crate::script::tests::Harness;
use crate::script_library::{Library, ScriptLibrary};
use crate::tools::Tool;

fn kb() -> BindingSet {
    BindingSet::new("kb", "the knowledge base").function(
        BindingFn::new("page_read", |_| async { Ok(json!({"title": "A"})) })
            .param("path", BindingType::String, "the page path")
            .returns(BindingType::Map)
            .doc("One page.")
            .example("let page = kb::page_read(\"/a\").await?;\npage.title"),
    )
}

fn full() -> ScriptGuide {
    ScriptGuide::new()
        .http(true)
        .process(true)
        .host_namespaces(true)
        .binding_sets(vec![kb().describe()])
}

/// Every ```rune block in `body`, indentation stripped (a binding-set
/// example sits in a list item).
pub(crate) fn rune_blocks(body: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut current: Option<(usize, Vec<String>)> = None;
    for line in body.lines() {
        let trimmed = line.trim_start();
        match &mut current {
            None if trimmed == "```rune" => {
                current = Some((line.len() - trimmed.len(), Vec::new()))
            }
            None => {}
            Some((_, lines)) if trimmed == "```" => {
                blocks.push(lines.join("\n"));
                current = None;
            }
            Some((indent, lines)) => {
                lines.push(line.get(*indent..).unwrap_or(trimmed).to_string());
            }
        }
    }
    assert!(current.is_none(), "an unclosed ```rune block");
    blocks
}

/// The library a block defines, from its `// library `name`` first line.
fn library_of(block: &str) -> Option<&str> {
    block
        .lines()
        .next()?
        .strip_prefix("// library `")?
        .strip_suffix('`')
}

fn harness(libraries: Vec<Library>) -> Harness {
    let set = Arc::new(kb());
    Harness {
        http: true,
        command: Some((
            "bash".into(),
            ScriptCommand {
                command_key: "command",
                workdir_key: Some("workdir"),
                budget_key: None,
            },
        )),
        mcp: McpView::for_test_tools(&["docs"], &[("docs", "search"), ("docs", "read")]),
        host: vec![HostEntry {
            ns: "infra".into(),
            fn_name: "deploy".into(),
            tool: "invoke".into(),
        }],
        embedder: set
            .functions()
            .iter()
            .map(|f| Bound {
                path: set.path_of(f),
                function: f.clone(),
            })
            .collect(),
        libraries,
        args: json!({"days": 7}).as_object().cloned().unwrap_or_default(),
        ..Harness::default()
    }
}

/// A stub answer per tool, shaped like the real one.
fn reply(tool: &str, _input: &serde_json::Value) -> Result<String, String> {
    Ok(match tool {
        "mcp__docs__search" => r#"[{"id": "p1"}]"#.into(),
        "mcp__docs__read" => "the page".into(),
        "http" => r#"{"hits": [1, 2]}"#.into(),
        "kb::page_read" => r#"{"title": "A"}"#.into(),
        _ => "abc".into(),
    })
}

#[tokio::test]
async fn every_worked_example_runs() {
    let blocks = rune_blocks(&full().body());
    let mut libraries = Vec::new();
    for block in &blocks {
        if let Some(name) = library_of(block) {
            ScriptLibrary::new(name, block.as_str())
                .check()
                .unwrap_or_else(|e| panic!("library `{name}` is refused: {e}\n{block}"));
            libraries.push(Library::for_test(name, block));
        }
    }
    assert!(!libraries.is_empty(), "the library example is gone");
    let h = harness(libraries);
    let mut ran = 0;
    for block in blocks.iter().filter(|b| library_of(b).is_none()) {
        let result = h.run(block, reply).await.result;
        assert!(result.is_ok(), "example fails: {result:?}\n{block}");
        ran += 1;
    }
    // Intro, calls, input, modules, http, process, mcp, the library call,
    // the binding-set example.
    assert_eq!(ran, 9, "an example went missing");
}

#[tokio::test]
async fn the_examples_compute_what_their_prose_says() {
    let h = harness(Vec::new());
    let blocks = rune_blocks(&full().body());
    let find = |needle: &str| {
        blocks
            .iter()
            .find(|b| b.contains(needle))
            .unwrap_or_else(|| panic!("no example with `{needle}`"))
            .clone()
    };
    let total = h.run(&find("fn double"), reply).await.result;
    assert_eq!(total.unwrap(), r#""total=12""#);
    let n = h.run(&find("bad input"), reply).await.result;
    assert_eq!(n.unwrap(), "2");
    let since = h.run(&find("fn since"), reply).await.result;
    assert_eq!(since.unwrap(), r#""--since=7.days""#);
    let page = h.run(&find("mcp::docs::read"), reply).await;
    assert_eq!(page.result.unwrap(), r#""the page""#);
    assert_eq!(page.calls[1].1, json!({"id": "p1"}));
    let git = h.run(&find("git"), reply).await;
    assert_eq!(git.calls[0].1["command"], "git log --oneline -5");
}

#[test]
fn absent_capabilities_get_no_section() {
    let core = ScriptGuide::new().mcp(false).libraries(false).body();
    for absent in [
        "## `http`",
        "## `process`",
        "process::Command",
        "## `mcp::",
        "## Host namespaces",
        "## Host bindings",
        "## Script libraries",
    ] {
        assert!(!core.contains(absent), "{absent} without the capability");
    }
    for present in [
        ".await",
        "## `script` or `path`, and `args`",
        "## Launch grading and approvals",
        "## Built-in modules",
        "rune-modules",
        "## Background runs and `poll`",
        "## Output and limits",
    ] {
        assert!(core.contains(present), "{present} missing");
    }
    // The runtime binds no file or process tool: no configuration names one.
    for body in [core, full().body()] {
        for host_tool in ["fs::", "host::", "bash"] {
            assert!(!body.contains(host_tool), "names a host tool: {host_tool}");
        }
    }
}

#[test]
fn sections_keep_their_order_and_the_addendum_its_place() {
    let body = full().addendum("## This host\n\nhost text").body();
    let at = |heading: &str| {
        body.find(heading)
            .unwrap_or_else(|| panic!("{heading} missing"))
    };
    let order = [
        "# `script` guide",
        "## Calls",
        "## `script` or `path`",
        "## Launch grading",
        "## Built-in modules",
        "## `http`",
        "## `process`",
        "## `mcp::",
        "## Host namespaces",
        "## Host bindings",
        "### `kb` — the knowledge base",
        "## Script libraries",
        "## This host",
        "## Background runs",
        "## Output and limits",
    ];
    let positions: Vec<usize> = order.iter().map(|h| at(h)).collect();
    assert!(positions.windows(2).all(|w| w[0] < w[1]), "{positions:?}");
    assert!(body.contains("- `kb::page_read(path: string).await -> map` — One page."));
}

#[test]
fn the_skill_is_named_script_with_no_directory() {
    let skill = guide_skill(&ScriptGuide::new());
    assert_eq!(skill.name, GUIDE_SKILL);
    assert_eq!(skill.root_dir, None);
    assert!(!skill.description.contains("fs") && !skill.description.contains("Rune"));
    assert_eq!(skill.body, ScriptGuide::new().body());
    assert_eq!(ScriptGuide::default(), ScriptGuide::new());
}

/// A stub tool declaring `process::Command` and one module binding.
struct Shell;

#[async_trait::async_trait]
impl Tool for Shell {
    fn name(&self) -> Cow<'static, str> {
        "sh".into()
    }
    async fn run(&self, _input: &str) -> anyhow::Result<String> {
        Ok(String::new())
    }
    fn script_command(&self) -> Option<ScriptCommand> {
        Some(ScriptCommand {
            command_key: "command",
            workdir_key: None,
            budget_key: None,
        })
    }
    fn script_bindings(&self) -> &'static [ScriptBinding] {
        const RUN: &[ScriptBinding] = &[ScriptBinding {
            path: "sh::run",
            params: &[],
            json: false,
            budget_key: None,
            doc: "sh::run().await",
        }];
        RUN
    }
}

#[test]
fn for_tools_reads_what_the_registry_binds() {
    let empty = crate::tools::ToolRegistry::new();
    assert_eq!(ScriptGuide::for_tools(&empty), ScriptGuide::new());
    let mut tools = crate::tools::ToolRegistry::new();
    tools.register(Shell);
    let body = ScriptGuide::for_tools(&tools).body();
    assert!(body.contains("## `process`") && body.contains("## Host bindings"));
    assert!(!body.contains("## `http`"));
}

/// The calls section's rule: a variable passed to a bound function is
/// moved into the call — a second use fails, a `.clone()` keeps it.
#[tokio::test]
async fn an_argument_is_moved_into_the_call() {
    let h = Harness {
        tool_bindings: vec![(
            "t".into(),
            crate::script::tests::binding("t::f", &[("path", crate::host_ns::ScriptArg::Str)]),
        )],
        ..Harness::default()
    };
    let twice = h
        .run(r#"let p = "a"; t::f(p).await?; t::f(p).await?; 1"#, reply)
        .await;
    assert!(twice.result.is_err(), "{:?}", twice.result);
    let cloned = h
        .run(
            r#"let p = "a"; t::f(p.clone()).await?; t::f(p).await?; 1"#,
            reply,
        )
        .await;
    assert_eq!(cloned.result.unwrap(), "1");
}

/// The `process` section's shapes: `status()`/`wait()` resolve to an
/// `ExitStatus` alone, `output()`/`wait_with_output()` to an `Output`.
#[tokio::test]
async fn status_and_wait_give_an_exit_status_output_gives_an_output() {
    let h = harness(Vec::new());
    let statuses = h
        .run(
            r#"let s = process::Command::new("true").status().await?;
let w = process::Command::new("true").spawn()?.wait().await?;
[s.code().is_none(), s.success(), w.code().is_none(), w.success()]"#,
            reply,
        )
        .await;
    // The stub's command exits 0.
    assert_eq!(statuses.result.unwrap(), "[false,true,false,true]");
    let no_stdout = h
        .run(
            r#"process::Command::new("true").status().await?.stdout"#,
            reply,
        )
        .await;
    assert!(no_stdout.result.is_err(), "{:?}", no_stdout.result);
    let output = h
        .run(
            r#"let o = process::Command::new("true").spawn()?.wait_with_output().await?;
o.stdout"#,
            reply,
        )
        .await;
    assert_eq!(output.result.unwrap(), r#""abc""#);
}

/// #1048: the launch section says only the model's repeat escalates an
/// unattended refusal — a retry inside the run does not — and that a
/// read-only mode launches scripts, graded call by call.
#[test]
fn the_launch_section_says_only_the_model_escalates() {
    let launch = LAUNCH.split_whitespace().collect::<Vec<_>>().join(" ");
    for needle in [
        "retrying the exact same call inside the same script run fails the same way and asks nobody",
        "stays read-only for its whole run",
        "launch it again to act with the new mode's authority",
        "calling the tool directly, or launching the script again",
        "the script continues with that `Err`",
        "such as `research` or `plan`) you can still launch scripts",
        "a trusted folder or \"run all\" allows nothing extra there",
        "repeating it in this turn will ask the user",
        "is repeated only by launching the script again",
    ] {
        assert!(launch.contains(needle), "{needle}");
    }
    assert!(!launch.contains("a retry in the script, or the script run again"));
}
