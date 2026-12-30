//! What an embedder adds to a `script` run — the library's own engine binds
//! no file or process function (#933).
//!
//! - Host script namespaces (ADR-0249): an embedder registers a namespace
//!   (e.g. `infra`) bound to one of its tools (e.g. `invoke`), plus a
//!   per-session resolver listing the callable function names for that
//!   session. Each `script` run generates the async `<ns>::<fn>(#{...})`
//!   from the resolver, and a call dispatches to the bound tool with
//!   `{"tool": "<fn>", "args": {...}}`, graded per the tool's
//!   [`call_grading`][crate::tools::Tool::call_grading].
//! - Script bindings (#933, module paths since #1019): a registered tool
//!   that returns [`ScriptBinding`]s from
//!   [`Tool::script_bindings`][crate::tools::Tool::script_bindings] is
//!   callable as an async function at each binding's module path
//!   (`fs::read_to_string(path).await`), its positional arguments
//!   marshalled into the tool's JSON input.
//!
//! Either way a call climbs the same dispatch seam as a model-issued one.

use std::sync::Arc;

use entanglement_core::SessionId;

/// One function a session may call through a host namespace.
#[derive(Debug, Clone)]
pub struct HostFn {
    /// The function name the model and scripts see (e.g. `page_edit`).
    pub name: String,
    /// One-line description shown in `mcp_tools`-style listings.
    pub description: String,
}

/// Per-session function resolver: returns the functions `session` may call
/// through this namespace, or `None` to hide the namespace entirely.
pub type HostFnResolver = Arc<dyn Fn(&SessionId) -> Option<Vec<HostFn>> + Send + Sync>;

/// One host namespace: a name bound to a registered tool, with a per-session
/// resolver deciding which function names are callable.
///
/// Registration: [`ToolExecutorBuilder::host_namespace`]. The backing tool
/// must implement [`call_grading`][crate::tools::Tool::call_grading] so each
/// function call is graded as its target.
#[derive(Clone)]
pub struct HostNamespace {
    /// The namespace identifier (e.g. `infra`). Becomes the script module path
    /// `<ns>::<fn>`.
    pub name: String,
    /// The registered tool name calls are dispatched to (e.g. `invoke`).
    /// The tool's input receives `{"tool": "<fn>", "args": {...}}`.
    pub tool: String,
    /// Per-session function set.
    pub resolver: HostFnResolver,
}

impl std::fmt::Debug for HostNamespace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostNamespace")
            .field("name", &self.name)
            .field("tool", &self.tool)
            .finish()
    }
}

/// One async script function a registered tool binds itself as (#933,
/// #1019): `fs::write(path, content).await` runs the tool with
/// `{"path": path, "content": content}`, through the same dispatch seam as
/// a model-issued call. It resolves to `Ok(<the tool's text>)` (parsed JSON
/// with [`json`](Self::json)), or `Err(<why>)` when the call was refused or
/// the tool reported an error — a script handles it with `?` or `match`.
///
/// Rune has no overloading: one path is one parameter list. A tool with
/// optional parameters declares one binding per shape (different paths), or
/// takes a trailing [`ScriptArg::Map`] of the optional keys. A binding whose
/// path is not `<module>::…<fn>` of Rune identifiers, or that would land in
/// a library module (`http`, `json`, `yaml`, `mcp`, `skill`, …), is skipped
/// with a warning (neither bound nor listed in the spec).
#[derive(Debug, Clone, Copy)]
pub struct ScriptBinding {
    /// The function's module path, `::`-separated, at least one module
    /// segment: `fs::read_to_string`, `host::grep`.
    pub path: &'static str,
    /// Each parameter's input key and type, in call order.
    pub params: &'static [(&'static str, ScriptArg)],
    /// Parse the tool's reply as JSON into a script value instead of
    /// returning its text; a reply that is not JSON is an `Err`.
    pub json: bool,
    /// An input key set to the run's remaining wall-clock budget in whole
    /// seconds (at least 1), so a tool that bounds itself cannot outlive the
    /// script.
    pub budget_key: Option<&'static str>,
    /// The `script` spec's reference line(s) for this function: its
    /// signature and what it resolves to.
    pub doc: &'static str,
}

/// A script binding parameter's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptArg {
    Str,
    Int,
    Bool,
    /// An array, sent as an array of strings.
    StrList,
    /// An object whose keys are merged into the tool's input — the optional
    /// parameters (`#{workdir: "x"}`); a key the binding already set from a
    /// positional argument is refused.
    Map,
}

/// A command tool's `process` module (#1019): a registered tool that
/// returns one from [`Tool::script_command`][crate::tools::Tool::script_command]
/// backs the `rune-modules`-shaped `process::Command` builder —
/// `let c = process::Command::new("git"); c.arg("status");
/// c.output().await` runs the tool once with the program and its args
/// shell-quoted into one command line under [`command_key`](Self::command_key),
/// and resolves to `Ok(Output)` (`status.code()`/`status.success()`,
/// `stdout`, `stderr`) whatever the exit code, or `Err` when the call was
/// refused. How the tool's one text splits into those parts is the tool's
/// to say ([`split_output`](Self::split_output)).
#[derive(Debug, Clone, Copy)]
pub struct ScriptCommand {
    /// The input key the command line goes into (`command`).
    pub command_key: &'static str,
    /// The input key `current_dir(dir)` sets, if the tool takes one.
    pub workdir_key: Option<&'static str>,
    /// As [`ScriptBinding::budget_key`].
    pub budget_key: Option<&'static str>,
    /// Split the tool's text (and its structured exit code) into the
    /// command's parts. `None`: the whole text is `stdout`, `stderr` is
    /// empty, the code is the structured one.
    pub split_output: Option<fn(text: &str, exit_code: Option<i32>) -> CommandOutput>,
}

/// A command's output as a script's `process` module reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandOutput {
    /// The exit code; `None` when the command was killed or never exited.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}
