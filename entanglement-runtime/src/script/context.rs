//! The Rune context one run compiles against (#1019): Rune's std with its
//! `std::io` print functions (`print`/`println`/`dbg`) discarding their
//! text — a run's result is its value or its error, never what it printed;
//! only an embedder's test run captures it ([`Printed`], #1042) —
//! the pure `rune-modules` (`time`, `rand`, `base64`),
//! our guarded `json`/`toml`/`yaml` ([`super::formats`]), the hidden `args`
//! source, and — per run —
//! every capability module ([`build`]). Nothing here touches the
//! filesystem, the network, a process or the environment: those exist only
//! as seam-routed bindings.

use std::sync::{Arc, Mutex, PoisonError};

use rune::runtime::{InstAddress, Memory, Output, VmResult};
use rune::{vm_try, Context, ContextError, Module};

use super::bridge::Bridge;
use super::embedder::{Bound, Caller};
use super::namespaces::{HostEntry, McpView};
use crate::host_ns::{ScriptBinding, ScriptCommand};

/// The hidden function the run's source prefix reads `args` from.
pub(super) const ARGS_FN: &str = "__script_args";

/// The library's own top-level modules: a tool binding may not claim one,
/// so a script's `json::…` or `mcp::…` always means the library's.
pub(crate) const LIBRARY_MODULES: &[&str] = &[
    "std", "json", "toml", "time", "rand", "base64", "yaml", "http", "process", "mcp", "skill",
    "script",
];

/// The most a test run's print output keeps; the rest is cut.
pub(crate) const MAX_PRINTED: usize = 64 * 1024;

/// A test run's captured `print`/`println`/`dbg` output (#1042), bounded
/// by [`MAX_PRINTED`]. Cheap to clone; every clone is the same buffer.
#[derive(Clone, Default)]
pub(super) struct Printed(Arc<Mutex<(String, bool)>>);

impl Printed {
    fn push(&self, text: &str) {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // Once cut, nothing more: a later short print must not read as if it
        // followed the kept prefix.
        if held.1 {
            return;
        }
        let room = MAX_PRINTED.saturating_sub(held.0.len());
        if text.len() <= room {
            held.0.push_str(text);
            return;
        }
        let mut cut = room;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        held.0.push_str(&text[..cut]);
        held.1 = true;
    }

    /// The output so far, and whether some was cut.
    pub(super) fn take(&self) -> (String, bool) {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// Std + the safe modules, no `args` — the test oracle's context.
#[cfg(test)]
pub(super) fn base() -> Result<Context, ContextError> {
    base_with_args(serde_json::Map::new(), None)
}

/// [`base`] with the run's `args` object behind [`ARGS_FN`]; its print
/// output goes to `printed`, else nowhere.
pub(super) fn base_with_args(
    args: serde_json::Map<String, serde_json::Value>,
    printed: Option<Printed>,
) -> Result<Context, ContextError> {
    // `false`: no stdio — `print`/`println`/`dbg` come from `io` below.
    let mut ctx = Context::with_config(false)?;
    ctx.install(io(printed)?)?;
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

/// `std::io`'s print functions: a script may keep its `println!` and
/// `dbg!` lines — they go to `printed`, else nowhere.
fn io(printed: Option<Printed>) -> Result<Module, ContextError> {
    let mut module = Module::with_crate_item("std", ["io"])?;
    let p = printed.clone();
    module
        .function("print", move |m: &str| {
            if let Some(p) = &p {
                p.push(m);
            }
        })
        .build()?;
    let p = printed.clone();
    module
        .function("println", move |m: &str| {
            if let Some(p) = &p {
                p.push(m);
                p.push("\n");
            }
        })
        .build()?;
    module
        .raw_function(
            "dbg",
            move |stack: &mut dyn Memory, addr: InstAddress, args: usize, out: Output| {
                if let Some(p) = &printed {
                    for value in vm_try!(stack.slice_at(addr, args)) {
                        p.push(&super::value::printable(value));
                        p.push("\n");
                    }
                }
                vm_try!(out.store(stack, ()));
                VmResult::Ok(())
            },
        )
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
    /// The session's embedder bindings (#1021), and who calls them.
    pub embedder: &'a [Bound],
    pub caller: Caller,
    /// A test run's print capture (#1042); `None` discards.
    pub printed: Option<Printed>,
}

/// The whole context of one run.
pub(super) fn build(
    args: serde_json::Map<String, serde_json::Value>,
    caps: &Capabilities<'_>,
) -> Result<Context, ContextError> {
    let mut ctx = base_with_args(args, caps.printed.clone())?;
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
    for module in super::embedder::modules(&caps.bridge, &caps.caller, caps.embedder)? {
        ctx.install(module)?;
    }
    // A host function never takes a path a binding claims.
    let claimed = caps
        .tool_bindings
        .iter()
        .map(|(_, b)| b.path.to_string())
        .chain(caps.embedder.iter().map(|b| b.path.clone()))
        .collect();
    for module in super::namespaces::modules(&caps.bridge, caps.mcp, caps.host, claimed)? {
        ctx.install(module)?;
    }
    Ok(ctx)
}
