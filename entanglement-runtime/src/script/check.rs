//! `check` (#1042): compile a script or a script library without running
//! it — its syntax, the modules and functions it names against what a run
//! would bind, and for a library the fn-only rule. Two ways in: the engine
//! handle's [`crate::Engine::check_script`], against the very launch a
//! `script` call in a session gets ([`check_launch`]), and the pure
//! [`check`], against a plain [`ScriptCheckConfig`].
//!
//! Compiling catches every path a source calls (`kb::search(…)`,
//! `mcp::gh::search(…)`, `json::nope()`); a method (`x.nope()`) resolves
//! only at run time, so no check can see it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use rune::{Context, ContextError, Module};

use crate::script_library::{check_name, parse, Library, ScriptLibrary};
use crate::tool_runner::Dispatcher;

use super::bridge::Bridge;
use super::diagnostic::{Diagnostic, SourceKind, Span};
use super::namespaces::{mcp_entries, McpView};
use super::{context, engine, mcp_launch, nesting, source, Launch};

/// The request id a check's bindings would see: none is ever called.
const CHECK_ID: &str = "script-check";

/// What a pure [`check`] compiles against, beyond Rune's std and the safe
/// modules (`json`, `toml`, `yaml`, `time`, `rand`, `base64`) every run has.
#[derive(Debug, Clone, Default)]
pub struct ScriptCheckConfig {
    /// Every other function a run binds, as its full path: a tool or
    /// embedder binding (`kb::search`), a host namespace function, an MCP
    /// tool (`mcp::gh::search_issues`). Only the path is checked.
    pub functions: Vec<String>,
    /// The script libraries a run has (the prelude plus the session's).
    pub libraries: Vec<ScriptLibrary>,
    /// Whether a run has the `http` module.
    pub http: bool,
    /// Whether a run has the `process` module.
    pub process: bool,
}

/// Check `source` as `kind` against `config`, compiling it without
/// running it. Empty when it would compile.
pub fn check(source: &str, kind: &SourceKind, config: &ScriptCheckConfig) -> Vec<Diagnostic> {
    let ctx = match pure_context(config) {
        Ok(ctx) => ctx,
        Err(e) => {
            return vec![Diagnostic::error(
                format!("the check configuration does not build: {e}"),
                None,
            )]
        }
    };
    let taken: BTreeSet<String> = config
        .functions
        .iter()
        .filter_map(|f| f.split("::").next())
        .map(String::from)
        .collect();
    // As a launch resolves them: a later library of a name replaces an
    // earlier one, name-sorted.
    let mut by_name: BTreeMap<&str, &ScriptLibrary> = BTreeMap::new();
    for lib in &config.libraries {
        by_name.insert(&lib.name, lib);
    }
    // The checked library's own name and source problems are its errors.
    let checked = |name: &str| matches!(kind, SourceKind::Library(n) if n == name);
    let mut found = Vec::new();
    let mut libs = Vec::new();
    for (name, lib) in by_name {
        let why = match check_name(name).and_then(|()| parse::parse(lib.source())) {
            Ok(_) if taken.contains(name) => {
                format!("a binding or host namespace owns `{name}::`")
            }
            Ok(parsed) => {
                libs.push(Library {
                    name: name.to_string(),
                    description: None,
                    parsed: Arc::new(parsed),
                });
                continue;
            }
            Err(why) => why,
        };
        if !checked(name) {
            found.push(Diagnostic::warning(format!(
                "script library `{name}` is left out of every run: {why}"
            )));
        }
    }
    found.extend(check_in(&ctx, source, kind, &libs, &taken, None));
    found
}

/// [`check`] against what a `script` call launched now in `d`'s session
/// would bind (`launch`, its libraries without a name in `taken`). Like a
/// launch, it first connects the session's MCP servers the source names —
/// within half a default run's time.
pub(crate) async fn check_launch(
    d: &Dispatcher,
    launch: &Launch,
    taken: &BTreeSet<String>,
    source: &str,
    kind: &SourceKind,
) -> Vec<Diagnostic> {
    let refs = mcp_launch::references(source, &launch.libraries);
    let budget = super::run_timeout(None, false, launch.limits) / 2;
    mcp_launch::connect_referenced(d, &refs.mcp, budget).await;
    let mcp = mcp_entries(d);
    let host = engine::host_entries(launch);
    // Never served: a check runs nothing.
    let (bridge, _calls) = Bridge::new();
    let caller = super::embedder::Caller {
        session: Arc::new(Mutex::new(d.session.clone())),
        follow: None,
        request_id: CHECK_ID.to_string(),
    };
    let caps = engine::capabilities(d, launch, (&mcp, &host), bridge, caller, None);
    match context::build(serde_json::Map::new(), &caps) {
        Ok(ctx) => check_in(&ctx, source, kind, &launch.libraries, taken, Some(&mcp)),
        Err(e) => vec![Diagnostic::error(
            format!("the script context failed to build: {e}"),
            None,
        )],
    }
}

/// Check `source` as `kind` in `ctx`, with `libs` as a run's libraries.
fn check_in(
    ctx: &Context,
    source: &str,
    kind: &SourceKind,
    libs: &[Library],
    taken: &BTreeSet<String>,
    mcp: Option<&McpView>,
) -> Vec<Diagnostic> {
    // Rune names a missing item from the unit's `{root}`; the author
    // wrote the path without it.
    let explain = |why: String| {
        match mcp {
            Some(mcp) => mcp_launch::explain_missing(why, mcp),
            None => why,
        }
        .replace("{root}::", "")
    };
    let name = match kind {
        SourceKind::Script => return check_script(ctx, source, libs, explain),
        SourceKind::Library(name) => name,
    };
    if let Err(why) = check_name(name) {
        return vec![Diagnostic::error(why, None)];
    }
    let parsed = match parse::parse_at(source) {
        Ok(parsed) => parsed,
        Err((why, at)) => return vec![Diagnostic::error(why, at.map(|r| Span::of(source, r)))],
    };
    let mut found = Vec::new();
    if taken.contains(name) {
        found.push(Diagnostic::warning(format!(
            "a binding or host namespace owns `{name}::` — this library is left out of every run"
        )));
    }
    let lib = Library {
        name: name.clone(),
        description: None,
        parsed: Arc::new(parsed),
    };
    let others: Vec<Library> = libs.iter().filter(|l| l.name != *name).cloned().collect();
    let reached = mcp_launch::references(source, &others).called(&others);
    if let Err(rejected) = source::compile_library(ctx, &lib, &reached) {
        for (at, why) in &rejected.own {
            let span = Span::of(source, at.clone());
            found.push(Diagnostic::error(explain(why.clone()), Some(span)));
        }
        for other in &rejected.others {
            found.push(Diagnostic::warning(format!(
                "script library `{other}`, which this one calls, does not compile:\n{}",
                rejected.text
            )));
        }
        if rejected.own.is_empty() && rejected.others.is_empty() {
            found.push(Diagnostic::error(rejected.text, None));
        }
    }
    found
}

fn check_script(
    ctx: &Context,
    source: &str,
    libs: &[Library],
    explain: impl Fn(String) -> String,
) -> Vec<Diagnostic> {
    if let Err(why) = nesting::check(source) {
        return vec![Diagnostic::error(why, None)];
    }
    let called = mcp_launch::references(source, libs).called(libs);
    let Err(rejected) = source::compile(ctx, source, &called) else {
        return Vec::new();
    };
    let mut found: Vec<Diagnostic> = rejected
        .faults
        .into_iter()
        .map(|(at, why)| Diagnostic::error(explain(why), Some(Span::of(source, at))))
        .collect();
    if found.is_empty() {
        // The rendered text already carries the library notes.
        return vec![Diagnostic::error(explain(rejected.text), None)];
    }
    found.extend(rejected.notes.into_iter().map(Diagnostic::warning));
    found
}

/// The pure check's context: the base, the `http`/`process` modules when
/// the config has them (their bridge never served), and a stub function at
/// each configured path — a compile resolves a path, never what is there.
fn pure_context(config: &ScriptCheckConfig) -> Result<Context, ContextError> {
    let mut ctx = context::base_with_args(serde_json::Map::new(), None)?;
    let (bridge, _calls) = Bridge::new();
    if config.http {
        ctx.install(super::http_module::module(bridge.clone())?)?;
    }
    if config.process {
        let shape = crate::host_ns::ScriptCommand {
            command_key: "command",
            workdir_key: Some("workdir"),
            budget_key: None,
        };
        ctx.install(super::process_module::module(
            bridge,
            "process".into(),
            shape,
        )?)?;
    }
    let mut modules: BTreeMap<Vec<&str>, BTreeSet<&str>> = BTreeMap::new();
    for path in &config.functions {
        let mut segments: Vec<&str> = path.split("::").collect();
        if let Some(name) = segments.pop().filter(|_| !segments.is_empty()) {
            modules.entry(segments).or_default().insert(name);
        }
    }
    for (item, names) in modules {
        let mut module = Module::with_crate_item(item[0], item[1..].iter().copied())?;
        for name in names {
            module.function(name, || ()).build()?;
        }
        ctx.install(module)?;
    }
    Ok(ctx)
}

#[cfg(test)]
mod tests;
