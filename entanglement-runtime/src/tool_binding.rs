//! What a registered tool adds to a `script` run — the library's own
//! engine binds no file or process function (#933). A tool that returns
//! [`ScriptBinding`]s from
//! [`Tool::script_bindings`][crate::tools::Tool::script_bindings] is
//! callable as an async function at each binding's module path
//! (`fs::read_to_string(path).await`), its positional arguments marshalled
//! into the tool's JSON input; one that returns a [`ScriptCommand`] from
//! [`Tool::script_command`][crate::tools::Tool::script_command] backs
//! `process::Command`. A call climbs the same dispatch seam as a
//! model-issued one. An embedder's own typed functions are binding sets
//! ([`crate::binding_set`], ADR-0272).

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
/// refused. `stdout`/`stderr` are the tool's
/// [`ToolRun::streams`][crate::tools::ToolRun::streams] when it reports
/// them, else its whole text is `stdout`.
#[derive(Debug, Clone, Copy)]
pub struct ScriptCommand {
    /// The input key the command line goes into (`command`).
    pub command_key: &'static str,
    /// The input key `current_dir(dir)` sets, if the tool takes one.
    pub workdir_key: Option<&'static str>,
    /// As [`ScriptBinding::budget_key`].
    pub budget_key: Option<&'static str>,
}
