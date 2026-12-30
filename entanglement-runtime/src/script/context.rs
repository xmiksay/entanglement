//! The Rune context one run compiles against (#1019): Rune's std with its
//! `std::io` print functions routed to the run's output instead of the
//! process's stdout, the pure `rune-modules` (`time`, `rand`, `base64`),
//! our guarded `json`/`toml`/`yaml` ([`super::formats`]), the hidden `args`
//! source, and — per run —
//! every capability module ([`build`]). Nothing here touches the
//! filesystem, the network, a process or the environment: those exist only
//! as seam-routed bindings.

use std::sync::Arc;

use rune::runtime::VmResult;
use rune::{Context, ContextError, Module};

use super::bridge::Bridge;
use super::namespaces::{HostEntry, McpView};
use crate::host_ns::{ScriptBinding, ScriptCommand};

/// Where a run's `print`/`println` text goes.
pub(super) type PrintSink = Arc<dyn Fn(&str) + Send + Sync>;

/// A sink that drops `print`/`println` text: a run's result is its value
/// or its error, never what it printed (#1019).
pub(super) fn discard_prints() -> PrintSink {
    Arc::new(|_: &str| {})
}

/// The hidden function the run's source prefix reads `args` from.
pub(super) const ARGS_FN: &str = "__script_args";

/// The library's own top-level modules: a tool binding may not claim one,
/// so a script's `json::…` or `mcp::…` always means the library's.
pub(crate) const LIBRARY_MODULES: &[&str] = &[
    "std", "json", "toml", "time", "rand", "base64", "yaml", "http", "process", "mcp", "skill",
    "script",
];

/// Std + the safe modules, no `args` — the test oracle's context.
#[cfg(test)]
pub(super) fn base(on_print: PrintSink) -> Result<Context, ContextError> {
    base_with_args(on_print, serde_json::Map::new())
}

/// [`base`] with the run's `args` object behind [`ARGS_FN`].
pub(super) fn base_with_args(
    on_print: PrintSink,
    args: serde_json::Map<String, serde_json::Value>,
) -> Result<Context, ContextError> {
    // `false`: no stdio — `print`/`println` come from `io` below.
    let mut ctx = Context::with_config(false)?;
    ctx.install(io(on_print)?)?;
    ctx.install(rune_modules::time::module(false)?)?;
    ctx.install(rune_modules::rand::module(false)?)?;
    ctx.install(rune_modules::base64::module(false)?)?;
    ctx.install(super::failure::module()?)?;
    for module in super::formats::modules()? {
        ctx.install(module)?;
    }
    let mut root = Module::new();
    let args = serde_json::Value::Object(args);
    // A fresh value per read: what the script does to it stays its own.
    root.function(ARGS_FN, move || match super::value::from_json(&args) {
        Ok(v) => VmResult::Ok(v),
        Err(e) => VmResult::panic(format!("args: {e}")),
    })
    .build()?;
    ctx.install(root)?;
    Ok(ctx)
}

/// `std::io`'s print functions, captured.
fn io(on_print: PrintSink) -> Result<Module, ContextError> {
    let mut module = Module::with_crate_item("std", ["io"])?;
    let sink = on_print.clone();
    module
        .function("print", move |text: &str| sink(text))
        .build()?;
    module
        .function("println", move |text: &str| {
            on_print(text);
            on_print("\n");
        })
        .build()?;
    Ok(module)
}

/// Everything a run may reach beyond [`base`].
pub(super) struct Capabilities<'a> {
    pub bridge: Bridge,
    pub tool_bindings: &'a [(String, ScriptBinding)],
    pub http: bool,
    /// The tool behind `process::Command`, if one declares itself.
    pub command: Option<(String, ScriptCommand)>,
    pub mcp: &'a McpView,
    pub host: &'a [HostEntry],
}

/// The whole context of one run.
pub(super) fn build(
    on_print: PrintSink,
    args: serde_json::Map<String, serde_json::Value>,
    caps: &Capabilities<'_>,
) -> Result<Context, ContextError> {
    let mut ctx = base_with_args(on_print, args)?;
    if caps.http {
        ctx.install(super::http_module::module(caps.bridge.clone())?)?;
    }
    if let Some((tool, shape)) = &caps.command {
        ctx.install(super::process_module::module(
            caps.bridge.clone(),
            tool.clone(),
            *shape,
        )?)?;
    }
    for module in super::bindings::modules(&caps.bridge, caps.tool_bindings)? {
        ctx.install(module)?;
    }
    for module in super::namespaces::modules(&caps.bridge, caps.mcp, caps.host, caps.tool_bindings)?
    {
        ctx.install(module)?;
    }
    Ok(ctx)
}
