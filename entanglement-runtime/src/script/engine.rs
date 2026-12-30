//! One run, shared by the blocking and the background path (#1019): build
//! the run's context, compile, and drive the VM future on this task —
//! serving its binding calls one at a time between polls, under the
//! instruction budget and memory limit, until it ends, its wall clock runs
//! out, or its stop signal trips. Dropping the VM future is the only way a
//! run is cut short: no script code runs after it, so none can catch it.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use rune::alloc::limit;
use rune::runtime::{budget, Value, VmError};
use rune::{Hash, Vm};

use crate::script_ops::StopSignal;
use crate::tool_names::HTTP_TOOL;
use crate::tool_runner::{Dispatcher, Posture, ScriptCall};

use super::activity::NestedCalls;
use super::bridge::Bridge;
use super::context::{self, Capabilities, Printed};
use super::namespaces::McpView;
use super::service::Service;
use super::source::Compiled;
use super::{mcp_launch, namespaces, source, value, Launch, RunClock, ScriptLimits};

pub(super) struct RunSpec {
    pub script: String,
    /// Bound as `args` (ADR-0228).
    pub args: serde_json::Map<String, serde_json::Value>,
    pub timeout: Duration,
    /// A background run's kill; a foreground run is stopped by aborting
    /// its task instead.
    pub stop: StopSignal,
    /// A background run (#637): no session state transitions.
    pub detached: bool,
    /// How nested calls are cleared (ADR-0228); [`Posture::Test`] for an
    /// embedder's test run, which also reports no nested call.
    pub posture: Posture,
    /// A test run's print capture (#1042).
    pub printed: Option<Printed>,
}

/// How a run ended.
#[derive(Debug)]
pub(super) enum Ended {
    /// The script's value, rendered.
    Value(value::Rendered),
    /// It failed: a compile error, a runtime error, a budget/memory trip,
    /// or a top-level `Err`. `names` says whether the error is about an
    /// unknown name — the binding reference helps then. `code` is what a
    /// test run reports (#1042): `compile`, `runtime`, `limit`, or a
    /// top-level `Err`'s ([`value::render_return`]).
    Error {
        text: String,
        names: bool,
        code: String,
    },
    /// Its wall clock ran out.
    TimedOut(String),
    /// A `Stop` unwound a nested approval, or the stop signal tripped.
    Stopped,
}

/// Run `spec.script` to its end.
pub(super) async fn run_engine(
    dispatcher: &mut Dispatcher,
    launch: &Launch,
    request_id: &str,
    spec: RunSpec,
) -> Ended {
    let RunSpec {
        script,
        args,
        timeout,
        stop,
        detached,
        posture,
        printed,
    } = spec;
    let clock = Arc::new(RunClock::start(timeout));
    // Inside the budget, and only half of it: a server too slow to connect
    // must leave the script the time to run and report the `mcp_tools`
    // hint, not time out before its first statement.
    // One scan of the script (and the libraries it reaches) serves both.
    let refs = mcp_launch::references(&script, &launch.libraries);
    mcp_launch::connect_referenced(dispatcher, &refs.mcp, timeout / 2).await;
    let mcp = namespaces::mcp_entries(dispatcher);
    let host = host_entries(launch);
    let (bridge, mut rx) = Bridge::new();
    // Shared with the service, which moves it to a followed successor.
    let caller_session = Arc::new(std::sync::Mutex::new(dispatcher.session.clone()));
    let caller = super::embedder::Caller {
        session: caller_session.clone(),
        follow: dispatcher.successor_probe(detached),
        request_id: request_id.to_string(),
    };
    let caps = capabilities(dispatcher, launch, (&mcp, &host), bridge, caller, printed);
    let called = refs.called(&launch.libraries);
    let vm_run = match start(caps, args, &script, &called, launch.limits) {
        Ok(run) => run,
        Err(ended) => return ended,
    };
    let script_call = ScriptCall::new(detached, posture, clock.clone());
    let service = Service {
        report: NestedCalls::new(
            (posture != Posture::Test).then(|| dispatcher.holly.clone()),
            dispatcher.session.clone(),
            request_id,
        ),
        dispatcher,
        workdir: launch.workdir.as_ref(),
        script: &script_call,
        request_id,
        adopted: false,
        caller_session,
    };
    match drive(vm_run, &mut rx, service, &clock, &stop).await {
        Driven::Done(ended) => ended,
        Driven::TimedOut => Ended::TimedOut(format!(
            "script exceeded the {}s time limit",
            clock.budget().as_secs()
        )),
        Driven::Stopped => Ended::Stopped,
    }
}

/// What a run (or a check, #1042) in `d`'s session reaches: the launch's
/// bindings, `mcp`/host namespaces, and the `http`/`process` modules when
/// a tool backs them.
pub(super) fn capabilities<'a>(
    d: &Dispatcher,
    launch: &'a Launch,
    (mcp, host): (&'a McpView, &'a [namespaces::HostEntry]),
    bridge: Bridge,
    caller: super::embedder::Caller,
    printed: Option<Printed>,
) -> Capabilities<'a> {
    Capabilities {
        bridge,
        tool_bindings: &launch.tool_bindings,
        http: d.tools.contains(HTTP_TOOL),
        command: super::spec::command_tool(&d.tools),
        mcp,
        host,
        embedder: &launch.bindings,
        caller,
        printed,
    }
}

/// Build a run's context over `caps`, compile `script` (plus `libs`, each
/// as its `mod`) and start its VM under `limits`: the future ends with
/// the run's value or error, rendered. `Err` is how a run that never
/// started ended. Its binding calls arrive on the receiver paired with
/// `caps.bridge`, for the caller to serve.
pub(super) fn start(
    caps: Capabilities<'_>,
    args: serde_json::Map<String, serde_json::Value>,
    script: &str,
    libs: &[crate::script_library::Library],
    limits: ScriptLimits,
) -> Result<impl Future<Output = Ended> + Send, Ended> {
    let ctx = match context::build(args, &caps) {
        Ok(ctx) => ctx,
        Err(e) => {
            return Err(error(
                "runtime",
                format!("the script context failed to build: {e}"),
            ))
        }
    };
    let mcp: &McpView = caps.mcp;
    let compiled = match source::compile(&ctx, script, libs) {
        Ok(c) => c,
        Err(e) => {
            let names = unknown_name(&e.text);
            return Err(Ended::Error {
                text: mcp_launch::explain_missing(e.text, mcp),
                names,
                code: "compile".to_string(),
            });
        }
    };
    // The VM holds the only senders once this returns: the receiver closes
    // as the run ends.
    drop(caps);
    let runtime = match ctx.runtime() {
        Ok(r) => Arc::new(r),
        Err(e) => {
            return Err(error(
                "runtime",
                format!("the script runtime failed to build: {e}"),
            ))
        }
    };
    let vm = Vm::new(runtime.clone(), compiled.unit.clone());
    let execution = match vm.send_execute(Hash::EMPTY, ()) {
        Ok(e) => e,
        Err(e) => return Err(error("runtime", e.to_string())),
    };
    // Whether the budget ran dry is read inside its own scope: Rune keeps
    // its error kinds crate-private, so this is how the run tells a budget
    // trip from any other error without matching message text.
    let vm_run = limit::with(
        limits.memory,
        budget::with(limits.instructions, async move {
            let result = execution.async_complete().await;
            (result, !budget::acquire().take())
        }),
    );
    // The value is rendered as the VM future ends: a script value is not
    // `Send`, so it must never live across this task's next await.
    let Compiled { unit, sources } = compiled;
    Ok(async move {
        let (result, exhausted) = vm_run.await;
        finish(
            result.into_result(),
            exhausted,
            &runtime,
            &unit,
            &sources,
            limits,
        )
    })
}

/// How a VM run that ran to its end ended.
fn finish(
    result: Result<Value, VmError>,
    exhausted: bool,
    runtime: &Arc<rune::runtime::RuntimeContext>,
    unit: &Arc<rune::runtime::Unit>,
    sources: &rune::Sources,
    limits: ScriptLimits,
) -> Ended {
    // Rendering a value JSON cannot carry needs the run's VM environment.
    let debug = |v: &Value| Vm::new(runtime.clone(), unit.clone()).with(|| format!("{v:?}"));
    match result {
        Ok(value) => match value::render_return(value, debug) {
            Ok(rendered) => Ended::Value(rendered),
            Err((code, text)) => Ended::Error {
                text,
                names: false,
                code,
            },
        },
        Err(e) => {
            let (code, text) = vm_error_text(&e, exhausted, sources, limits);
            Ended::Error {
                names: unknown_name(&text),
                text,
                code: code.to_string(),
            }
        }
    }
}

enum Driven {
    Done(Ended),
    TimedOut,
    Stopped,
}

/// Poll the VM, serving its binding calls in between, until it ends, the
/// clock runs out, or `stop` trips. The clock is checked whenever the VM
/// yields — before each call too, since a script that keeps calling never
/// lets the deadline arm win (a CPU-bound stretch is bounded by the
/// instruction budget instead).
async fn drive(
    vm_run: impl Future<Output = Ended>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<super::bridge::BindingCall>,
    mut service: Service<'_>,
    clock: &RunClock,
    stop: &StopSignal,
) -> Driven {
    tokio::pin!(vm_run);
    loop {
        if clock.expired() {
            return Driven::TimedOut;
        }
        // `None` while parked; never parked between calls, so the fallback
        // is only a guard.
        let deadline = clock
            .deadline()
            .unwrap_or_else(|| tokio::time::Instant::now() + clock.budget());
        tokio::select! {
            biased;
            () = stop.tripped() => return Driven::Stopped,
            ended = &mut vm_run => return Driven::Done(ended),
            Some(call) = rx.recv() => {
                if clock.expired() {
                    return Driven::TimedOut;
                }
                // One call at a time: the next waits in the channel. A
                // stop drops the call with the run; a tracked write the
                // seam shields finishes and records on its own task.
                let served = tokio::select! {
                    biased;
                    () = stop.tripped() => false,
                    served = service.serve(call) => served,
                };
                if !served {
                    return Driven::Stopped;
                }
            }
            () = tokio::time::sleep_until(deadline) => {
                if clock.expired() {
                    return Driven::TimedOut;
                }
            }
        }
    }
}

fn error(code: &str, text: String) -> Ended {
    Ended::Error {
        text,
        names: false,
        code: code.to_string(),
    }
}

/// The run's host-namespace functions, one entry each.
pub(super) fn host_entries(launch: &Launch) -> Vec<namespaces::HostEntry> {
    launch
        .host_namespaces
        .iter()
        .flat_map(|(ns, tool, fns)| {
            fns.iter().map(move |f| namespaces::HostEntry {
                ns: ns.clone(),
                fn_name: f.name.clone(),
                tool: tool.clone(),
            })
        })
        .collect()
}

/// Whether a compile or runtime error is about a name the context lacks.
/// Text, not a kind: Rune 0.14 keeps its compile and VM error kinds
/// crate-private; these are its fixed renderings of those two kinds.
fn unknown_name(text: &str) -> bool {
    text.contains("Missing item") || text.contains("Missing function")
}

/// A runtime error as the script's author should read it, with its code
/// (`limit` or `runtime`): the sandbox
/// bounds by name, anything else with its source location. `exhausted`:
/// the instruction budget ran dry. The memory limit is known only by Rune's
/// fixed rendering of its allocation error (its error kinds are
/// crate-private).
fn vm_error_text(
    error: &VmError,
    exhausted: bool,
    sources: &rune::Sources,
    limits: ScriptLimits,
) -> (&'static str, String) {
    let plain = error.to_string();
    if exhausted {
        let text = format!(
            "script exceeded its instruction budget ({} instructions)",
            limits.instructions
        );
        ("limit", text)
    } else if plain.contains("Failed to allocate") || plain.contains("allocation failed") {
        let text = format!("script exceeded its memory limit ({} bytes)", limits.memory);
        ("limit", text)
    } else {
        ("runtime", source::render_vm_error(error, sources))
    }
}
