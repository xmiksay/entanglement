//! The model-facing `script` tool spec and its binding reference.
//!
//! Everything here is *what the model is told*; nothing here runs a script.
//! The spec description carries the **full signature list** ([`reference`]):
//! the tool surface is advertised cache-stably, so its content costs nothing
//! per turn and is the model's primary guidance. The signatures of the
//! host's bindings come from the registered tools themselves
//! ([`ScriptBinding::doc`], #933), so the list names exactly what a run
//! binds. The same reference is appended to an *unknown name* script error
//! ([`binding_hint`]), so a model that guesses wrong self-corrects from the
//! tool result instead of burning another turn.

use entanglement_core::ToolSpec;

use super::bindings::MAX_PARAMS;
use super::context::LIBRARY_MODULES;
use super::guide::GUIDE_SKILL;
use crate::host_ns::{ScriptBinding, ScriptCommand};
use crate::script_ident::is_ident;
use crate::tool_names::SCRIPT_TOOL;
use crate::tools::ToolRegistry;

/// The reference's opening: what Rune is and how every binding behaves.
const INTRO: &str = "Rune (https://rune-rs.github.io) is Rust-like but dynamic: let, fn, if/match/loops, vectors [..], objects #{..}, closures, template strings `x=${x}`. Statements run top to bottom; the value of the last expression is the result. A script is one file: no mod files, no use of crates, no eval.

Errors are values: every binding resolves to Ok(value) or Err(why) — handle it with ? (a top-level ? on an Err ends the script with that error) or match. Every binding is async: call it with .await. Each call passes the same checks as the equivalent direct tool call (permission mode, approval, and any check the host adds); a refusal is an Err. Calls run one at a time.

Built in, no IO: Rune's std, json::from_string/to_string, toml::from_string/to_string, yaml::from_string/to_string, time (Duration, sleep), rand, base64.

Host bindings:";

/// The `process` module's lines, when a command tool backs it.
const PROCESS: &str = "  let c = process::Command::new(program); c.arg(a); c.args([..]); c.current_dir(dir); c.output().await (or c.status().await, c.spawn()?.wait_with_output().await) -> Ok(Output) with .status.code() / .status.success(), .stdout and .stderr; runs once, graded on the shell-quoted command line; a non-zero exit is still Ok";

/// The `http` module's lines and the budget rule for every nested call.
const HTTP_AND_BUDGET: &str = r#"  http::get(url).await / http::Client::new().post(url).header(k, v).body(text).send().await (also .get/.put/.patch/.delete/.head, .json(value) for a JSON body) -> Ok(Response) whose .text().await / .json().await read the body; a non-2xx status is an Err; graded as `http(METHOD url)`; credentials for a host come from the user's config, never from the script (an Authorization/Cookie/Host header or user@ in the URL is refused)
  nested calls are clamped to the script's remaining time (a cut call is an Err: its outcome is unknown); a call that bounds itself or must not be cut runs to its end; time parked on an approval does not count."#;

/// Everything after the host bindings: namespaces, input, output.
const NAMESPACES_AND_REST: &str = r#"Generated namespaces:
  mcp::<server>::<tool>(#{arg: value, ...}).await -> Ok(the MCP tool's text result) (json::from_string it if JSON); pass #{} for no arguments. Names map to identifiers: other characters become _, a name starting with a digit gets a t_ prefix (2fa -> t_2fa), a keyword a _ suffix — mcp_tools shows each tool's script name. A server's functions exist only once it is connected: the launch connects the servers the script (and the libraries it calls) names; mcp_tools {"name": "<server>"} connects one the launch could not.
  <host>::<fn>(#{arg: value, ...}).await -> a host-registered namespace; each call dispatches to the backing tool with {"tool": "<fn>", "args": {...}} and is graded as the target function. Available functions depend on the session.
  <module>::<fn>(...).await -> a typed host binding of this session (e.g. kb::page_read(path)); list_skills lists the session's bindings with their signatures and docs.
  <library>::<fn>(...) -> a pub fn of a script library; list_skills lists the session's libraries and their functions (an async one needs .await).
  A nested script, the mcp envelope and the session tools (agent, ask_user, poll, list_*, load_skill, ...) cannot be called from a script.

Input:
  args -> the call's `args` object (#{} when none): read args.n or args["n"]. Functions defined in the script do not see it — pass values in.

Chain calls in ONE script — pass one call's result to the next instead of spending a round per call:
  let hits = json::from_string(mcp::docs::search(#{query: "retry policy"}).await?)?;
  let page = mcp::docs::read(#{id: hits[0].id}).await?;
  page

Result: the value of the last expression, as JSON, or the error (an uncaught Err, a limit) — nothing else: print/println output is not returned. A failed call is Err(e): e.code (denied, rejected, invalid, timeout, tool_error) and e.message."#;

/// Every registered tool's bindings a run binds and the reference lists,
/// path-sorted. A binding a script could not call by its path (not
/// `<module>::<fn>` of identifiers), one in a library module, one with more
/// than [`MAX_PARAMS`] parameters, or a second claim on a path is skipped
/// with a warning.
pub(crate) fn tool_bindings(tools: &ToolRegistry) -> Vec<(String, ScriptBinding)> {
    let mut out: Vec<(String, ScriptBinding)> = Vec::new();
    let mut names = tools.names();
    names.sort();
    for name in names {
        let Some(tool) = tools.get(&name) else {
            continue;
        };
        for binding in tool.script_bindings() {
            let why = unbindable(binding).or_else(|| {
                out.iter()
                    .any(|(_, b)| b.path == binding.path)
                    .then_some("path taken")
            });
            match why {
                // Every launch and listing reads the bindings: once is news.
                Some(why) => {
                    let key = format!("binding-skipped\0{name}\0{}\0{why}", binding.path);
                    if crate::log_once::first(&key) {
                        tracing::warn!(tool = %name, path = binding.path, "script binding skipped: {why}");
                    }
                }
                None => out.push((name.clone(), *binding)),
            }
        }
    }
    out.sort_by(|a, b| a.1.path.cmp(b.1.path));
    out
}

/// The tool backing `process::Command`: the name-first that declares a
/// [`ScriptCommand`].
pub(crate) fn command_tool(tools: &ToolRegistry) -> Option<(String, ScriptCommand)> {
    let mut names = tools.names();
    names.sort();
    names
        .into_iter()
        .find_map(|name| Some((name.clone(), tools.get(&name)?.script_command()?)))
}

/// Why `binding` cannot be bound, if it cannot.
fn unbindable(binding: &ScriptBinding) -> Option<&'static str> {
    let segments: Vec<&str> = binding.path.split("::").collect();
    if segments.len() < 2 || !segments.iter().all(|s| is_ident(s)) {
        Some("not a `<module>::<fn>` path of identifiers")
    } else if LIBRARY_MODULES.contains(&segments[0]) {
        Some("lands in a library module")
    } else if binding.params.len() > MAX_PARAMS {
        Some("too many parameters")
    } else {
        None
    }
}

/// Every function a `script` run over `tools` can call, signature-per-line.
/// Ground truth is the registration code — [`super::bindings::modules`]
/// binds exactly [`tool_bindings`], [`super::http_module`] the `http` lines.
pub(crate) fn reference(tools: &ToolRegistry) -> String {
    let mut out = INTRO.to_string();
    if command_tool(tools).is_some() {
        out.push('\n');
        out.push_str(PROCESS);
    }
    for (_, binding) in tool_bindings(tools) {
        for line in binding.doc.lines() {
            out.push_str("\n  ");
            out.push_str(line);
        }
    }
    format!("{out}\n{HTTP_AND_BUDGET}\n\n{NAMESPACES_AND_REST}")
}

/// The `script` tool schema advertised to the model (an executor route,
/// always advertised, ADR-0226), listing the bindings `tools` adds.
pub fn script_spec(tools: &ToolRegistry) -> ToolSpec {
    ToolSpec::with_schema(
        SCRIPT_TOOL,
        format!(
            "Run a Rune script (https://rune-rs.github.io) in a sandboxed \
             engine — multi-step logic (loops, branching, JSON/YAML parsing) \
             in one call instead of several separate tool calls or shelling \
             out to python/node. Prefer it whenever a task needs more than one \
             conditional or a transform over structured data; prefer a direct \
             tool call for a single simple operation.\n\n\
             Pass exactly one of `script` (inline source) or `path` (a predefined \
             .rn file — a project script, or one a skill ships; the runtime reads \
             it). The launch is permission-graded like any tool (on its `path`); \
             a script in a folder the user trusts runs without asking. When it \
             asks, the user runs it whole, has each command asked, or rejects \
             it. `args` is bound in the script as `args`, for either kind: \
             {{\"path\": \"scripts/report.rn\", \"args\": {{\"days\": 7}}}}.\n\n{}\n\n\
             If list_skills lists a `{GUIDE_SKILL}` skill, load it for worked examples \
             and detail.",
            reference(tools)
        ),
        serde_json::json!({
            "type": "object",
            "properties": {
                "script": {
                    "type": "string",
                    "description": "Inline Rune source. The value of its last expression \
                        is returned. Exactly one of script/path."
                },
                "path": {
                    "type": "string",
                    "description": "A .rn script file to run instead of inline source \
                        (project-relative or absolute). Exactly one of script/path."
                },
                "args": {
                    "type": "object",
                    "description": "Named values the script reads as `args` (args.name). \
                        Works with script and path."
                },
                "timeout": {
                    "type": "integer",
                    "description": "Wall-clock budget in seconds, not counting time parked \
                        on an approval (default 5, max 30; with background: true, default \
                        120, max 600)."
                },
                "background": {
                    "type": "boolean",
                    "description": "Run detached and return a handle immediately \
                        instead of the result — join with `poll`, which reports \
                        the final value or error; kill via poll stops it at once. \
                        Default false."
                }
            },
            "required": []
        }),
    )
}

/// The binding reference appended to a failed script's result when the
/// failure is an unknown name — the "guessed the wrong binding" case.
pub(super) fn binding_hint(tools: &ToolRegistry) -> String {
    format!("\n\nAvailable script functions:\n{}", reference(tools))
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::*;
    use crate::host_ns::ScriptArg;
    use crate::tools::Tool;

    /// A stub tool binding itself at `path` with one `path` parameter.
    struct Bound(&'static str, &'static [ScriptBinding]);

    #[async_trait::async_trait]
    impl Tool for Bound {
        fn name(&self) -> Cow<'static, str> {
            self.0.into()
        }
        async fn run(&self, _input: &str) -> anyhow::Result<String> {
            Ok(String::new())
        }
        fn script_bindings(&self) -> &'static [ScriptBinding] {
            self.1
        }
    }

    const fn one(path: &'static str, doc: &'static str) -> ScriptBinding {
        ScriptBinding {
            path,
            params: &[("path", ScriptArg::Str)],
            json: false,
            budget_key: None,
            doc,
        }
    }

    /// The spec description is the model's only always-present binding
    /// reference, so it must name the library's own modules.
    #[test]
    fn spec_description_lists_the_library_modules() {
        let desc = script_spec(&ToolRegistry::new()).description;
        for name in [
            "http::get(",
            "http::Client::new()",
            "json::from_string",
            "yaml::from_string",
            "toml::from_string",
            "mcp::<server>::<tool>(",
            "<library>::<fn>(",
        ] {
            assert!(
                desc.contains(name),
                "spec description never mentions `{name}`"
            );
        }
        assert!(
            desc.contains("print/println output is not returned"),
            "dropped print output undocumented"
        );
        assert!(desc.contains("e.code"), "the Err shape undocumented");
        assert!(
            desc.contains("last expression"),
            "return value undocumented"
        );
        assert!(desc.contains(".await"), "async bindings undocumented");
        // #1022: true whether or not the host registers the guide skill —
        // one fixed text, the same on every session's surface.
        assert!(
            desc.contains("If list_skills lists a `script` skill, load it"),
            "skill pointer lost"
        );
        // #826: without an explicit chained example GLM models call one tool
        // per round even inside a script (ADR-0227).
        assert!(
            desc.contains("Chain calls in ONE script"),
            "chained example lost"
        );
        assert!(desc.contains("exactly one of `script`"), "XOR undocumented");
        assert!(
            desc.contains("trusts runs without asking") && desc.contains("graded like any tool"),
            "trusted folders undocumented"
        );
        let schema = script_spec(&ToolRegistry::new()).schema;
        for key in ["script", "path", "args", "timeout", "background"] {
            assert!(schema["properties"][key].is_object(), "{key} missing");
        }
        assert_eq!(schema["required"], serde_json::json!([]));
    }

    /// #933: a registered tool's bindings join the host bindings,
    /// path-sorted; a tool without one adds nothing.
    #[test]
    fn registered_bindings_join_the_reference_sorted() {
        const PUT: &[ScriptBinding] = &[one("zz::put", "zz::put(path) -> stores it")];
        const GET: &[ScriptBinding] = &[one("aa::get", "aa::get(path) -> its text\nsecond line")];
        let mut tools = ToolRegistry::new();
        tools.register(Bound("put", PUT));
        tools.register(Bound("get", GET));
        let desc = script_spec(&tools).description;
        let (a, z) = (
            desc.find("  aa::get(path)").unwrap(),
            desc.find("  zz::put(path)").unwrap(),
        );
        assert!(a < z && z < desc.find("  http::get(").unwrap(), "{desc}");
        assert!(desc.contains("\n  second line\n"), "{desc}");
    }

    /// #1019: a binding no script could call by its path, one landing in a
    /// library module, a flat global function and a second claim on a path
    /// are dropped from both the run and the reference.
    #[test]
    fn an_uncallable_or_shadowing_binding_is_skipped() {
        const BAD: &[ScriptBinding] = &[
            one("fetch-doc::x", "bad name"),
            one("fetch_doc", "flat global"),
            one("http::get", "shadows http"),
            one("json::from_string", "shadows json"),
            one("fs::match", "kw-doc"),
            one("docs::fetch", "its text"),
        ];
        const DUP: &[ScriptBinding] = &[one("docs::fetch", "second claim")];
        let mut tools = ToolRegistry::new();
        tools.register(Bound("a", BAD));
        tools.register(Bound("b", DUP));
        let paths: Vec<_> = tool_bindings(&tools)
            .into_iter()
            .map(|(_, b)| b.path)
            .collect();
        assert_eq!(paths, ["docs::fetch"]);
        let desc = script_spec(&tools).description;
        for doc in [
            "bad name",
            "flat global",
            "shadows",
            "kw-doc",
            "second claim",
        ] {
            assert!(!desc.contains(doc), "{doc}: {desc}");
        }
    }

    #[test]
    fn the_hint_carries_the_reference() {
        const GET: &[ScriptBinding] = &[one("docs::fetch", "docs::fetch(path) -> text")];
        let mut tools = ToolRegistry::new();
        tools.register(Bound("fetch", GET));
        let hint = binding_hint(&tools);
        assert!(hint.contains("Available script functions"), "{hint}");
        assert!(hint.contains("docs::fetch(path)"), "{hint}");
    }
}
