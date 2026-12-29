//! One engine run, shared by the blocking and the background path: build
//! the sandboxed engine with its bindings and namespaces on the blocking
//! pool, and service its bridge through the dispatch seam on this task until
//! the engine finishes.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rhai::serde::to_dynamic;
use rhai::{Dynamic, Engine, EvalAltResult, Scope};
use tokio::sync::mpsc;

use crate::tool_names::HTTP_TOOL;
use crate::tool_runner::{Dispatcher, Posture, ScriptCall};

use super::{
    configure_engine, data, mcp_launch, namespaces, register_bindings, service, BindingCall, Launch,
};

pub(super) struct RunSpec {
    pub script: String,
    /// Bound as the constant map `args` (ADR-0228).
    pub args: serde_json::Map<String, serde_json::Value>,
    pub timeout: Duration,
    pub stop: Arc<AtomicBool>,
    /// Set when the deadline fires — the background path reports it.
    pub timed_out: Arc<AtomicBool>,
    /// A background run (#637): no session state transitions.
    pub detached: bool,
    /// How nested calls are cleared (ADR-0228).
    pub posture: Posture,
}

pub(super) type EvalResult = Result<Result<Dynamic, Box<EvalAltResult>>, tokio::task::JoinError>;

/// Run `spec.script` to completion. Returns the engine's result and whether a
/// `Stop` unwound a nested approval.
pub(super) async fn run_engine(
    dispatcher: &mut Dispatcher,
    launch: &Launch,
    request_id: &str,
    spec: RunSpec,
    on_print: impl Fn(&str) + Send + Sync + 'static,
) -> (EvalResult, bool) {
    let RunSpec {
        script,
        args,
        timeout,
        stop,
        timed_out,
        detached,
        posture,
    } = spec;
    let (tx, rx) = mpsc::unbounded_channel::<BindingCall>();
    let start = Instant::now();
    // Plain values for the blocking closure: the registry stays here.
    let tool_bindings = super::spec::tool_bindings(&dispatcher.tools);
    let http_enabled = dispatcher.tools.contains(HTTP_TOOL);
    // The gate the builder registered the `http` tool over (#1000).
    let string_cap = super::bindings::max_string_size(
        http_enabled.then(|| dispatcher.http_gate.longest_result()),
    );
    let skills = launch.skills.clone();
    // Inside the budget (`start` is already set), and only half of it: a
    // server too slow to connect must leave the script the time to run and
    // report the `mcp_tools` hint, not time out before its first statement.
    mcp_launch::connect_referenced(dispatcher, &script, &skills, timeout / 2).await;
    let mcp = Arc::new(namespaces::mcp_entries(&*dispatcher));
    let view = mcp.clone();
    let host_entries: Vec<namespaces::HostEntry> = launch
        .host_namespaces
        .iter()
        .flat_map(|(ns, tool, fns)| {
            fns.iter().map(move |f| namespaces::HostEntry {
                ns: ns.clone(),
                fn_name: f.name.clone(),
                tool: tool.clone(),
            })
        })
        .collect();
    let handle = tokio::task::spawn_blocking(move || {
        let mut engine = Engine::new_raw();
        configure_engine(
            &mut engine,
            timeout,
            start,
            on_print,
            stop,
            timed_out,
            string_cap,
        );
        register_bindings(
            &mut engine,
            tx.clone(),
            &tool_bindings,
            http_enabled,
            start,
            timeout,
        );
        namespaces::register(&mut engine, tx, &mcp, &skills, &host_entries);
        data::register_data_functions(&mut engine);
        // A constant, so `args = …`/`args.n = …` fails: the caller's input
        // is not the script's scratch space. Compiled *without* the scope:
        // given it, the optimizer inlines the constant and Rhai panics on
        // `args.n = …` ("cannot assign to expression") instead of refusing.
        let mut scope = Scope::new();
        scope.push_constant("args", to_dynamic(serde_json::Value::Object(args))?);
        let ast = engine.compile(&script)?;
        engine.eval_ast_with_scope::<Dynamic>(&mut scope, &ast)
    });
    let script_call = ScriptCall::new(detached, posture, start + timeout);
    let stopped = service::service_bindings(
        rx,
        dispatcher,
        launch.workdir.as_ref(),
        &script_call,
        request_id,
    )
    .await;
    let result = handle
        .await
        .map(|r| r.map_err(|e| mcp_launch::explain_missing(e, &view)));
    (result, stopped)
}
