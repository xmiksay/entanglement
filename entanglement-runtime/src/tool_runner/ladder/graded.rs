//! The permission-graded handlers of the interception ladder (issue #451):
//! `script` and the generic `Permission` route (plus `list_skills`' script
//! part, listed as a `script` launch binds).
//! Both build one [`Dispatcher`] from the executor's shared state: the
//! generic route dispatches its call through it, and `script` hands it to the
//! script so every binding climbs the same ladder (ADR-0227). The spawning
//! routes (`orchestration::spawn`/`agent_send`) borrow [`dispatcher`] for
//! the same ladder before they launch (ADR-0232).

use entanglement_core::{SessionId, ToolEnvelope};

use crate::cancel::TaskCanceller;
use crate::permission::ancestor_chain;
use crate::session_policy::PolicySnapshot;
use crate::subagent::SpawnGuard;
use crate::tool_runner::dispatch::{Call, Dispatcher};

use super::LadderCtx;

/// Snapshot everything a call needs before spawning, so it stays ordered
/// with the lifecycle events the loop already folded: the ancestor chain
/// (ADR-0024), the session's mode and its limits (ADR-0207
/// §8/§11), and the registry (#372 — a brief read lock, never held across an
/// `.await`) with the executor's own `load_skill` laid over it. An unseen
/// session's empty mode name never matches a grant, and its resolver grade
/// fails closed (#156). Shared with the spawning routes, which climb the
/// same ladder before launching (ADR-0232).
pub(super) fn dispatcher(
    ctx: &LadderCtx,
    spawn_guard: &SpawnGuard,
    session: &SessionId,
) -> Dispatcher {
    let chain = ancestor_chain(spawn_guard, session);
    let mode = crate::tool_runner::lock_modes(&ctx.perm_modes)
        .get(session)
        .cloned()
        .unwrap_or_default();
    // An unresolvable mode falls back to `Limits::default()` — wait forever,
    // never an unattended posture nobody configured.
    let limits = ctx
        .mode_table
        .get(&mode)
        .map(|m| m.limits)
        .unwrap_or_default();
    let mut tools = ctx
        .tools
        .read()
        .expect("tool registry lock poisoned")
        .clone();
    // With a skill resolver the executor serves `load_skill` itself, so it
    // loads the same per-session skills `list_skills` lists (ADR-0266). It
    // goes into this call's snapshot only: the shared registry may serve
    // other executors with other resolvers, so it is never written.
    if let Some(load_skill) = &ctx.served_load_skill {
        tools.register_arc(load_skill.clone());
    }
    Dispatcher {
        holly: ctx.holly.clone(),
        tools,
        active_skill: ctx.active_skill.clone(),
        resolver: ctx.resolver.clone(),
        chain,
        grants: ctx.grants.clone(),
        pending: ctx.pending.clone(),
        grading_root: ctx.grading_root.clone(),
        advertising: ctx.advertising.clone(),
        validation: ctx.validation.clone(),
        mcp_scopes: ctx.mcp_scopes.clone(),
        session: session.clone(),
        mode,
        perm_modes: ctx.perm_modes.clone(),
        mode_table: ctx.mode_table.clone(),
        request_mode: ctx.request_mode,
        mode_ladder: ctx.mode_ladder.clone(),
        limits,
        attendance: ctx.attendance.clone(),
        denials: ctx.denials.clone(),
        http_gate: ctx.http_gate.clone(),
        trust: ctx.trust.clone(),
        files_root: ctx.plan_root.clone(),
        seq_leases: Vec::new(),
        pinned: None,
    }
}

/// Everything a script launched now in `session` under `policy` runs
/// with: its dispatcher, its launch, and the module roots its bindings and
/// host namespaces own (a library of such a name is left out) — shared by a
/// `script` call and the engine handle's checks and test runs (#1042),
/// which pass the one snapshot they read.
pub(super) fn launch(
    ctx: &LadderCtx,
    spawn_guard: &SpawnGuard,
    session: &SessionId,
    policy: &PolicySnapshot,
) -> (
    Dispatcher,
    crate::script::Launch,
    std::collections::BTreeSet<String>,
) {
    let mut dispatcher = dispatcher(ctx, spawn_guard, session);
    // One answer per launch to what the tool bindings and host namespaces
    // claim: the run installs them, the embedder bindings and the
    // libraries yield to them.
    let claims = crate::script::Claims::new(&dispatcher.tools, &ctx.host_namespaces, session);
    // The graded bindings go into this run's snapshot only: no model call
    // and no other session reaches them (ADR-0272).
    let sets = ctx.binding_sets(&policy.policy);
    let bindings = crate::script::bind(&mut dispatcher.tools, &sets, &claims);
    crate::binding_set::warn_inert_rules(&bindings, &ctx.mode_table, &ctx.agents);
    let taken = ctx.taken_roots(&claims);
    let libraries = ctx.script_libraries(&policy.policy, &taken);
    let crate::script::Claims {
        tool_bindings,
        host_namespaces,
        ..
    } = claims;
    let launch = crate::script::Launch {
        root: ctx.plan_root.clone(),
        libraries,
        workdir: ctx
            .workdirs
            .get(session)
            .map(|w| (ctx.plan_root.clone(), w)),
        scripts: ctx.scripts.clone(),
        tool_bindings,
        bindings,
        host_namespaces,
        limits: ctx.policies.limits_in(policy),
        interrupted: ctx.interrupted.clone(),
    };
    (dispatcher, launch, taken)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn script(
    ctx: &LadderCtx,
    spawn_guard: &SpawnGuard,
    session: SessionId,
    seq: u64,
    request_id: String,
    input: String,
) {
    // Turned off (#1029), the name is unadvertised and answered like a tool
    // the host does not have — never by a registered tool of the name, whose
    // grading would still follow the script rules. A fixed text: the
    // registry's closest-match hint could suggest a registered `script`.
    if !ctx.script {
        // A re-offered run a restart cut off still ends its dangling nested
        // cards (`ApprovalResolved`) and gets the interrupted answer.
        let reply = if ctx.interrupted.take(&ctx.holly, &session, &request_id) {
            crate::script::INTERRUPTED.to_string()
        } else {
            format!("unknown tool: `{}`", crate::tool_names::SCRIPT_TOOL)
        };
        let holly = ctx.holly.clone();
        tokio::spawn(async move {
            crate::seam::reply(&holly, session, request_id, reply, true).await;
        });
        return;
    }
    let policy = ctx.policies.snapshot(&session);
    let (dispatcher, launch, _) = launch(ctx, spawn_guard, &session, &policy);
    // A `background: true` script (#637, ADR-0185) survives a session `Stop`
    // like a background `bash` job: never registered with the canceller;
    // `poll`'s `kill: true` trips its own stop signal. A foreground one is an
    // async VM future, so the canceller's abort drops it (#1019).
    let background = crate::script::is_background(&input);
    let cancels = ctx.cancels.clone();
    let reg_session = session.clone();
    let handle = tokio::spawn(crate::exec_scope::with_exec_seq(seq, async move {
        // The launch decision (trusted folder, card, unattended —
        // ADR-0228) runs in the detached task: it may park on the card, and
        // a pluggable resolver may hit a DB.
        crate::script::run_script(dispatcher, launch, request_id, input).await;
    }));
    if !background {
        cancels.register(&reg_session, TaskCanceller::task(handle.abort_handle()));
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn permission(
    ctx: &LadderCtx,
    spawn_guard: &SpawnGuard,
    tool: String,
    // The call as the model emitted it when core unwrapped an `mcp`
    // envelope (ADR-0226) — for the duplicate-key re-scan.
    envelope: Option<ToolEnvelope>,
    session: SessionId,
    seq: u64,
    request_id: String,
    input: String,
) {
    let dispatcher = dispatcher(ctx, spawn_guard, &session);
    let call = Call {
        request_id,
        tool,
        input,
        envelope,
        script_path: None,
        budget_key: None,
    };
    // Registered so a `Stop` aborts the task mid-execution: dropping the
    // future drops an exec tool's child and fires its process-group SIGKILL
    // guard (#167/#168). The ToolExec seq rides the task so a file change
    // names its exact log record (ADR-0212).
    let handle = tokio::spawn(crate::exec_scope::with_exec_seq(
        seq,
        dispatcher.dispatch(call),
    ));
    ctx.cancels
        .register(&session, TaskCanceller::task(handle.abort_handle()));
}

/// The script part of `list_skills`: the bindings and libraries a launch in
/// `session` would install, listed exactly as it binds them.
pub(super) fn script_listing(ctx: &LadderCtx, session: &SessionId) -> String {
    // A clone, so no guard is held while the claims run embedder
    // host-namespace resolvers (one touching the registry would deadlock
    // against a queued writer) or a library check misses.
    let policy = ctx.policies.snapshot(session);
    let sets = ctx.binding_sets(&policy.policy);
    let tools = ctx
        .tools
        .read()
        .expect("tool registry lock poisoned")
        .clone();
    let claims = crate::script::Claims::new(&tools, &ctx.host_namespaces, session);
    let bound: std::collections::BTreeSet<String> = crate::script::bindable(&tools, &sets, &claims)
        .into_iter()
        .map(|b| b.path)
        .collect();
    let bindings = crate::binding_set::listing(&sets, |path| bound.contains(path));
    let libraries = crate::discover::libraries_list(
        &ctx.script_libraries(&policy.policy, &ctx.taken_roots(&claims)),
    );
    bindings + &libraries
}
