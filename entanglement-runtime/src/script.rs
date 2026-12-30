//! `script` — embedded, sandboxed script engine (ADR-0046; Rune since #1019,
//! amending ADR-0227 (one binding path, namespaces, `http`), ADR-0228 (`path`/`args`) and #933 (no file or process
//! binding of its own)).
//!
//! A runtime-owned tool that runs a [Rune](https://rune-rs.github.io) script
//! in one call — inline `script` source, or a predefined `.rn` file named by
//! `path` (read by the runtime; a trusted folder's scripts run with no launch
//! card, any other script is shown once on a Run all / Ask per command /
//! Reject card — [`gate`]) — with an optional `args` object bound as `args`.
//! A fresh context has **no** filesystem, network, process or env access:
//! Rune's std plus the pure `rune-modules` (`time`, `rand`, `base64`) and
//! our guarded `json`, `toml` and `yaml`. Every capability is a module registered here:
//! the `http` module, per-run generated `mcp::<server>::<tool>` and host
//! `<ns>::<fn>` namespaces, the session's script libraries as
//! `<library>::<fn>` ([`crate::script_library`], ADR-0271), and each
//! registered tool's [`crate::host_ns::ScriptBinding`]s at their module
//! paths (a head's `fs`/`process`/`host` tools). Every binding is an async
//! function the script `.await`s, and every call climbs the **same dispatch
//! seam** as a model-issued call ([`crate::tool_runner`]'s `Dispatcher`).
//! Nested `script`, the `mcp` envelope and every runtime-owned tool are
//! unreachable from a script.
//!
//! The VM runs on the executor's task as one future ([`engine`]); its
//! binding calls are served, one at a time, by the same task between polls
//! — so calls are serialized and core never sees a nested call (heads see
//! each through a live-only `NestedCall`, [`activity`], ADR-0233).
//!
//! Bounds per run: an instruction budget and a memory limit
//! ([`ScriptLimits`]), and a wall-clock `timeout` that pauses while a nested
//! call's card waits on a human ([`clock`]). A `Stop` (or a background
//! `kill`) drops the future: no script code can catch it. A script is one
//! file: no module loading, no `eval`.

use std::path::PathBuf;
use std::time::Duration;

use crate::script_library::Library;
use crate::script_ops::StopSignal;
use crate::seam;
use crate::tool_runner::Dispatcher;

// Live per-call reports of a run's nested calls (#821, ADR-0233).
mod activity;
// The detached `background: true` path (#637, ADR-0185).
mod background;
// Each registered tool's `ScriptBinding`s as async module functions.
mod bindings;
// The session's embedder binding sets as async module functions (#1021).
mod embedder;
// What a launch's tool bindings and host namespaces already claim.
mod claims;
// Binding calls from the VM to the dispatch seam.
mod bridge;
// The run's pausable wall clock.
mod clock;
// The per-run Rune context: std, safe modules, bindings, namespaces.
mod context;
// One run: compile, drive the VM, serve its calls.
mod engine;
// The script's own launch: trusted folders, the card, the unattended posture.
mod gate;
// The `http` module over the `http` tool (ADR-0227).
mod http_module;
// The validated input: `script` XOR `path`, `args` (ADR-0228).
mod input;
// The launch's connect of the MCP servers a script names (#941).
mod mcp_launch;
// The per-run `mcp::…`/host namespaces.
mod namespaces;
// Return-value/error composition into the tool output.
mod output;
// Path roots and root items, read off Rune's lexer and parser (ADR-0271).
pub(crate) mod paths;
// The `process` module over a host's command tool.
mod process_module;
// Serving one binding call through the seam.
mod service;
// Assembling and compiling the run's source.
mod source;
// The model-facing tool spec and its binding reference.
mod spec;
// Script values <-> JSON.
mod value;
// A binding's `Err` value, `script::Error`.
mod failure;
// The `json`, `toml` and `yaml` modules.
mod formats;
// A source's size and nesting, checked before Rune parses it.
pub(crate) mod nesting;
// Foreground runs a hibernate or restart cut off.
mod interrupted;
// The scripting guide skill as data (#1022).
mod guide;
// Compiling a script or library without running it (#1042).
mod check;
// What a check reports (#1042).
mod diagnostic;
// An embedder's test run (#1042).
mod test_run;

pub(crate) use check::check_launch;
pub use check::{check, ScriptCheckConfig};
pub(crate) use claims::Claims;
pub(crate) use clock::RunClock;
pub(crate) use context::LIBRARY_MODULES;
pub use diagnostic::{Diagnostic, Severity, SourceKind, Span};
pub(crate) use embedder::{bind, bindable, Bound};
pub use guide::{guide_skill, ScriptGuide, GUIDE_SKILL};
pub(crate) use interrupted::{Interrupted, INTERRUPTED};
pub use spec::script_spec;
pub(crate) use test_run::test_run;
pub use test_run::{ScriptFailure, ScriptTest, ScriptTestRun};

use gate::Verdict;
use output::format_output;

/// Default wall-clock budget for a script, in seconds, when the model omits
/// `timeout`. Clamped to [`MAX_TIMEOUT_SECS`].
const DEFAULT_TIMEOUT_SECS: u64 = 5;
/// Upper bound on a caller-supplied `timeout` (seconds).
const MAX_TIMEOUT_SECS: u64 = 30;
/// Default/max budget for a `background: true` script (#637, ADR-0185) —
/// the background-job regime (#617).
const BG_DEFAULT_TIMEOUT_SECS: u64 = 120;
const BG_MAX_TIMEOUT_SECS: u64 = 600;

/// A script run's sandbox bounds (#1019): the engine default is
/// `script_limits` on the executor or engine builder, a session's own comes
/// from its policy snapshot (#1045).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScriptLimits {
    /// VM instructions one run may execute — what ends a runaway loop.
    ///
    /// Also how long a CPU-bound stretch may hold its tokio worker: the run
    /// yields only at an `.await`, and the wall-clock `timeout` is checked
    /// only then. The default (10M) is a fraction of a second of work; a much
    /// larger budget lets one script stall a worker (and the timeout) for
    /// as long as its instructions take.
    pub instructions: usize,
    /// Bytes the run's script values may hold at once.
    pub memory: usize,
    /// A ceiling on the run's wall clock under the tool's own `timeout`
    /// clamp (max 30 s, 600 s in the background) — only ever lower, and
    /// never below its 1 s floor, so the advertised spec stays true. `None`
    /// keeps the clamp alone.
    pub wall_clock: Option<Duration>,
}

impl Default for ScriptLimits {
    /// 10M instructions, 64 MiB, no wall-clock ceiling.
    fn default() -> Self {
        Self {
            instructions: 10_000_000,
            memory: 64 * 1024 * 1024,
            wall_clock: None,
        }
    }
}

/// Whether a `script` call's input requests the detached path (#637) — read
/// by the executor to skip the session-Stop canceller registration: a
/// background script survives a session `Stop`, like a background job.
pub fn is_background(input: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(input)
        .ok()
        .and_then(|v| v.get("background").and_then(|b| b.as_bool()))
        .unwrap_or(false)
}

/// What a run needs beyond the [`Dispatcher`], snapshotted by the executor
/// at launch.
pub(crate) struct Launch {
    /// The project root a relative script `path` resolves under when the
    /// executor has none wired (its own root wins otherwise).
    pub root: PathBuf,
    /// The session's script libraries at launch (ADR-0271): the ones the
    /// script reaches are compiled in.
    pub libraries: Vec<Library>,
    /// `(project root, session workdir)` when the session works below the
    /// root (#764): a binding's relative path is rewritten onto it before it
    /// is graded, exactly as a direct call's is.
    pub workdir: Option<(PathBuf, PathBuf)>,
    pub scripts: crate::script_ops::ScriptRegistry,
    /// The registered tools' script bindings ([`Claims::tool_bindings`]).
    pub tool_bindings: Vec<(String, crate::host_ns::ScriptBinding)>,
    /// The session's embedder bindings (#1021, ADR-0272); the graded ones
    /// are laid over the dispatcher's registry ([`bind`]).
    pub bindings: Vec<Bound>,
    /// Host namespaces resolved for this session (ADR-0249): `(namespace,
    /// backing tool, function entries)`.
    pub host_namespaces: Vec<(String, String, Vec<crate::host_ns::HostFn>)>,
    pub limits: ScriptLimits,
    /// Calls a hibernate or restart cut off, answered instead of run.
    pub interrupted: Interrupted,
}

/// Orchestrate one `script` call: validate the input, gate the launch
/// through the same gates as a direct call, then run the source with every
/// binding going through `dispatcher`. A `Stop` aborts the task running
/// this future — nothing here has to watch for it.
pub(crate) async fn run_script(
    mut dispatcher: Dispatcher,
    launch: Launch,
    request_id: String,
    input: String,
) {
    let holly = dispatcher.holly.clone();
    let session = dispatcher.session.clone();
    // A re-offer of a run a hibernate or restart cut off: it may have had
    // side effects, so it is answered, never run from the start again.
    if launch.interrupted.take(&holly, &session, &request_id) {
        let text = interrupted::INTERRUPTED.to_string();
        seam::reply(&holly, session, request_id, text, true).await;
        return;
    }
    let parsed = match input::parse(&input) {
        Ok(p) => p,
        Err(out) => {
            seam::reply(&holly, session, request_id, out, true).await;
            return;
        }
    };
    let timeout = run_timeout(parsed.timeout, parsed.background, launch.limits);
    // The launch gate runs inside the live turn even for a background
    // script (the turn is parked on this very ToolExec).
    let (script, posture) =
        match gate::gate(&dispatcher, &launch, &request_id, &input, &parsed).await {
            Verdict::Run { script, posture } => (script, posture),
            Verdict::Refuse(out) => {
                seam::reply(&holly, session, request_id, out, true).await;
                return;
            }
            Verdict::Stopped => return,
        };
    let label = match &parsed.source {
        input::Source::Path(path) => format!("script: {path}"),
        input::Source::Inline(_) => background::script_label(&script),
    };
    let run = engine::RunSpec {
        script,
        args: parsed.args,
        timeout,
        stop: StopSignal::new(),
        detached: parsed.background,
        posture,
        printed: None,
    };
    // The launch is the graded decision (ADR-0161 §3): a background script
    // detaches only after Allow/approval.
    if parsed.background {
        background::run_background(dispatcher, launch, request_id, label, run).await;
        return;
    }
    // A run has two outcomes, its value or its error: `print` output never
    // reaches the result (#1019); only an embedder's test run captures it
    // (#1042).
    let ended = engine::run_engine(&mut dispatcher, &launch, &request_id, run).await;
    // A `Stop` unwound a nested approval: the turn is being cancelled, so no
    // reply is owed. A hibernate unwinds it the same way, but leaves the
    // call pending for a resume to re-offer: marked, it is answered then.
    if matches!(ended, engine::Ended::Stopped) {
        if !holly.is_live(&session) {
            launch.interrupted.mark(&session, &request_id);
        }
        return;
    }
    let (output, is_error) = format_output(ended, &dispatcher.tools);
    seam::reply(&holly, session, request_id, output, is_error).await;
}

/// A run's wall clock: `requested` seconds (else the default) clamped to
/// the tool's range, under the session's `wall_clock` ceiling.
fn run_timeout(requested: Option<u64>, background: bool, limits: ScriptLimits) -> Duration {
    let timeout = Duration::from_secs(if background {
        requested
            .unwrap_or(BG_DEFAULT_TIMEOUT_SECS)
            .clamp(1, BG_MAX_TIMEOUT_SECS)
    } else {
        requested
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS)
    });
    limits
        .wall_clock
        // Never under the tool's own 1 s floor: the advertised spec
        // promises it.
        .map_or(timeout, |cap| timeout.min(cap.max(Duration::from_secs(1))))
}

/// Evaluate `source` in a bare sandboxed context (std + the safe modules,
/// no bindings) and return its value as JSON — the literal and converter
/// tests' oracle.
#[cfg(test)]
pub(crate) fn eval_for_test(source: &str) -> Result<serde_json::Value, String> {
    eval_with_modules_for_test(source, &[])
}

/// [`eval_for_test`] with extra native `modules` installed.
#[cfg(test)]
pub(crate) fn eval_with_modules_for_test(
    source: &str,
    modules: &[rune::Module],
) -> Result<serde_json::Value, String> {
    let mut ctx = context::base().map_err(|e| e.to_string())?;
    for module in modules {
        ctx.install(module).map_err(|e| e.to_string())?;
    }
    let compiled = source::compile(&ctx, source, &[]).map_err(|e| e.text)?;
    let runtime = std::sync::Arc::new(ctx.runtime().map_err(|e| e.to_string())?);
    let mut vm = rune::Vm::new(runtime, compiled.unit.clone());
    let value = vm
        .execute(rune::Hash::EMPTY, ())
        .map_err(|e| e.to_string())?
        .complete()
        .into_result()
        .map_err(|e| e.to_string())?;
    value::to_json(&value).map_err(String::from)
}

#[cfg(test)]
mod tests;
