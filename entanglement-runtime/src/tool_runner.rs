//! Runtime tool executor. Owns everything about a tool call that is *not* the
//! engine's business: the `Allow | Ask | Deny` permission decision (#59), the
//! approval UX round-trip, and the actual execution against the host-tool
//! [`ToolRegistry`] (#58, ADR-0006/0010).
//!
//! Core emits [`OutEvent::ToolExec`] for **every** host tool and parks on
//! [`InMsg::ToolResult`]; it no longer consults `PermissionProfile`. This task:
//!
//! 1. tracks each session's active [`Agent`] — folded from `SessionStarted`
//!    / `AgentChanged` (ADR-0020) but **self-healed** on every `ToolExec` from the
//!    agent name the event carries (#156), resolved against the
//!    [`AgentCatalog`] handed at startup. That fold is a *lossy* broadcast, so
//!    under burst a dropped lifecycle event would otherwise leave a restricted
//!    session unseen; the self-heal makes the gate authoritative. The grade
//!    itself comes from the session's permission **mode** (ADR-0207 stage 4),
//!    folded from `OutEvent::ModeChanged` the same lossy way — an unseen
//!    session's mode fails *closed* (`Deny`), never the pre-#156 allow-all
//!    fallback that inverted the security posture under overload;
//! 2. on `ToolExec`, resolves the permission for the tool:
//!    - `Deny` → replies `ToolResult("…denied…")` without running it;
//!    - `Allow` → runs it and replies `ToolResult`;
//!    - `Ask` → emits [`OutEvent::ToolRequest`] (the approval prompt) and awaits
//!      the head's `Approve`/`Reject`/`Stop`, then runs-or-refuses accordingly.
//!
//! Each request runs on its own detached task so a slow tool (or a pending
//! approval) can't stall anything else. Core dispatches a model turn's tool
//! calls as a **batch** (#270, ADR-0061): every `ToolExec` of the batch is
//! emitted up front and the turn parks until all results have returned, so
//! multiple executor tasks — and multiple pending approvals — per session are
//! normal. Decision delivery is lag-proof (#156): a parked approval registers a
//! oneshot in [`crate::pending::PendingDecisions`] keyed by `(session,
//! request_id)`, and a single light inbound router (`background.rs`) fans each
//! `Approve`/`Reject`/`AnswerQuestion` to its waiter — replacing the former
//! per-task `broadcast` subscription that could lag and silently drop a decision,
//! parking the request forever.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use entanglement_core::SessionId;

// The interception ladder (issue #451): `Intercept` classifies a `ToolExec`
// by tool name and `route_tool_exec` is the `match` that dispatches each
// route to its handler — split out so this file stays the executor shell
// (`LadderCtx` construction) while the ladder owns everything about which
// handler a tool name reaches.
mod ladder;
use ladder::LadderCtx;

// The executor shell's own seams (issue #712): the lifecycle-folding event
// loop, the background listeners it parks alongside it, the caller-supplied
// policy inputs and the `ToolExecutor` builder — re-exported at their
// pre-split paths.
mod background;
pub(crate) mod call_grader;
pub use call_grader::grade_in_scope;
mod builder;
mod inputs;
mod lifecycle;
// The engine handle's script checks and test runs (#1042).
mod probe;
pub use builder::{ToolExecutor, ToolExecutorBuilder};
pub use inputs::DiscoverySurface;
pub(crate) use probe::Probe;

use crate::cancel::{CancelAllOnDrop, CancelRegistry};
use crate::run_limits;

// The dispatch seam (issue #451, ADR-0227): `Dispatcher::run` grades and
// executes one call into an `Outcome`, `Dispatcher::dispatch` replies to core
// with it, and a script binding (`crate::script`) takes it back over the
// bridge; `resolve_effective` lives in `dispatch::grade`.
mod dispatch;
pub(crate) use dispatch::grade::resolve_effective;
pub(crate) use dispatch::{
    grade::grant_key, Call, Declined, Dispatcher, Outcome, Posture, ScriptCall, SuccessorProbe, Via,
};

/// Lock the executor's per-session mode map. It holds plain values, valid
/// whatever a panicking holder did, so a poisoned lock is read through.
pub(crate) fn lock_modes(
    perm_modes: &Mutex<HashMap<SessionId, String>>,
) -> std::sync::MutexGuard<'_, HashMap<SessionId, String>> {
    perm_modes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The executor body behind [`ToolExecutorBuilder::spawn`] (#724). The
/// per-seam semantics and defaults live on the builder's setters; this only
/// resolves the two defaults that depend on other fields (the mode table and
/// the resolver built over it) and starts the task.
///
/// `agents`/`skills`/`tools` are live handles (#329/#400/#372): every
/// dispatch takes a brief read lock and clones an owned snapshot *before*
/// spawning its detached task (never held across a tool's `.await`), so a
/// reload mid-flight is invisible to an in-progress dispatch.
fn spawn_executor(b: ToolExecutorBuilder) -> tokio::task::JoinHandle<()> {
    // Served iff advertised: off, or a ladder with nothing to widen into,
    // both refuse every call alike (ADR-0267).
    let request_mode = b.request_mode_spec().is_some();
    // `Engine::builder` refuses these; a bare executor builder cannot.
    let conflicts = b.script_conflicts();
    if !conflicts.is_empty() {
        tracing::warn!(
            settings = ?conflicts,
            "script tool is off: ignoring the script-only settings"
        );
    }
    let ToolExecutorBuilder {
        holly,
        tools,
        jobs,
        retained,
        scripts,
        agents,
        skills,
        base,
        active,
        perm_modes,
        resolver,
        grants,
        root,
        mode_table,
        plan_files,
        mcp_scopes,
        catalog,
        discovery,
        workdirs,
        http_gate,
        script_trusted,
        skill_dirs,
        attendance,
        host_namespaces,
        binding_sets,
        script_limits,
        script_libraries,
        session_policy,
        legacy_skills,
        policies,
        policy_key,
        default_backend,
        request_mode: _,
        script,
        mode_ladder,
        probes,
        finished,
        resumes_hibernated,
    } = b;
    // A bare executor serves no probe: a closed channel ends its arm.
    let probes = probes.unwrap_or_else(|| tokio::sync::mpsc::unbounded_channel().1);
    // Unset is the built-in ladder; an explicit empty one stays empty, so
    // nothing widens — core's own reading of an empty ladder.
    let mode_ladder =
        mode_ladder.unwrap_or_else(|| crate::mode::BUILTIN_LADDER.map(String::from).to_vec());
    let holly =
        holly.expect("invariant: `ToolExecutor::builder` binds a Holly, `spawn_on` the rest");
    let mode_table = mode_table.unwrap_or_else(|| {
        Arc::new(crate::mode::ModeTable::builtin().expect("built-in permission modes must parse"))
    });
    let resolver = resolver.unwrap_or_else(|| {
        Arc::new(crate::policy::ModeResolver::new(
            perm_modes.clone(),
            mode_table.clone(),
            tools.clone(),
            base,
            root.clone(),
        ))
    });
    // Answer + timing per launched sub-agent, keyed by its handle (#89).
    // Shared with the detached launch watchers and `poll` tasks (#605), and
    // with the narrowing, which reads the agent a sub-agent was spawned under.
    let registry = crate::agent_registry::AgentRegistry::default();
    let narrowing_agents = crate::policy::AgentSources {
        active: active.clone(),
        spawned: registry.clone(),
        catalog: agents.clone(),
    };
    // #936: an agent only narrows — whoever grades, its `disallowed_tools`
    // deny on top.
    let resolver: Arc<dyn crate::policy::PermissionResolver> = Arc::new(
        crate::policy::AgentNarrowing::new(resolver, narrowing_agents, tools.clone(), root.clone()),
    );
    let grants = grants.unwrap_or_else(|| Arc::new(crate::policy::InMemoryGrantStore::new()));
    // One gate for the tool that injects and the seam that forces approval.
    // The `http` tool is reachable from a script only (ADR-0227).
    if let Some(gate) = http_gate.as_ref().filter(|_| script) {
        match crate::http_tool::HttpTool::new(gate.clone()) {
            Ok(tool) => tools
                .write()
                .expect("tool registry lock poisoned")
                .register(tool),
            Err(e) => tracing::warn!("script http module unavailable: {e:#}"),
        }
    }
    let http_gate = http_gate.unwrap_or_default();
    // The one policy resolver (#1045): the embedder's, else the one the
    // per-part setters describe; every MCP read goes through its snapshots.
    // A policy that hands out MCP scopes needs a connection cache even when
    // the embedder wired none: one that shares no endpoint state across
    // processes and, fail safe, still keeps the built-in providers' API keys
    // out of every stdio server it spawns (#164).
    let mcp_scopes = mcp_scopes.or_else(|| {
        session_policy.as_ref()?;
        let http = entanglement_core::HttpClient::with_shared_state(
            entanglement_core::SharedStateLocation::Disabled,
            entanglement_core::RetryConfig::default(),
        );
        match http {
            Ok(http) => Some(crate::mcp::McpScopes::new(
                Arc::new(|_| None),
                http,
                entanglement_core::Catalog::builtin().key_envs(),
            )),
            Err(e) => {
                tracing::warn!("no MCP connection cache for the session policy: {e:#}");
                None
            }
        }
    });
    let policy_resolver = crate::script_library::sanitizing(session_policy.unwrap_or_else(|| {
        crate::session_policy::from_parts(legacy_skills, mcp_scopes.as_ref().map(|s| s.resolver()))
    }));
    policies.bind(crate::session_policy::store::Bound {
        holly: holly.clone(),
        resolver: policy_resolver,
        default_limits: script_limits.unwrap_or_default(),
        key: policy_key.unwrap_or_else(crate::session_policy::random_key),
        agents: agents.clone(),
        default_provider: default_backend.0,
        default_model: default_backend.1,
    });
    if let Some(scopes) = &mcp_scopes {
        scopes.attach(&policies);
    }
    let DiscoverySurface {
        advertising,
        validation,
    } = discovery;
    let sub = holly.subscribe();
    // Subscribe to the inbound fan-out *synchronously*, before this function
    // returns, so a `Stop` the caller sends right after spawning can't race
    // ahead of the router's subscription.
    let inbound = holly.subscribe_inbound();
    // The lifecycle loop's own view of the inbound fan-out, for `Resume`:
    // subscribed here for the same reason.
    let resumes = holly.subscribe_inbound();
    tokio::spawn(async move {
        // Background tasks this executor spawns that must not outlive it (#545):
        // the file-change listener and the decision router below each hold
        // resources (the router a `Holly` clone) that keep the engine's channels
        // open, so a bare detached `tokio::spawn` would block process shutdown
        // forever — nothing else ever aborts them. Parking them in this `JoinSet`
        // instead means they're aborted automatically when *this* task's future
        // drops, whether that's an explicit `.abort()` at shutdown or the loop
        // below breaking on the engine's outbox closing.
        let mut background: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
        // Which sessions currently have a loaded skill "active" (#400,
        // ADR-0106; posture-only since ADR-0194 — skills no longer mask
        // tools, this purely tracks whether to emit `OutEvent::SkillActive`'s
        // clearing notice). Set when a `load_skill` call resolves, cleared on
        // the turn's `Done` — a skill's scope is one conversational turn —
        // or when the session ends. Shared with
        // the dispatch seam's execute step (the detached per-call tasks),
        // which sets it after a successful `load_skill`; this loop is
        // the sole writer of the clear path.
        let active_skill: Arc<Mutex<HashSet<SessionId>>> = Arc::new(Mutex::new(HashSet::new()));
        // Per-session, per-turn repeat-denial tracker (ADR-0207 §11, stage
        // 5c): a collapsed-`Ask` denial's second identical `(tool, arg)`
        // this turn parks an approval instead of refusing silently again.
        // Scoped exactly like `active_skill` above — cleared on `Done` and
        // on session end/hibernate.
        let denials = Arc::new(run_limits::DenialTracker::new());
        // The project root `propose_plan` materializes/resolves plan files
        // against (#513): the builder's `root` when wired (every full head).
        // A lean embedder with none falls back to the process cwd.
        let plan_root: std::path::PathBuf = root.clone().unwrap_or_else(|| {
            // Canonical, like a wired root: a script `path` is graded
            // root-relative by stripping it (ADR-0228).
            let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
            cwd.canonicalize().unwrap_or(cwd)
        });
        // "Always allow" grants (#174), now a pluggable [`GrantStore`] trait
        // object (#311): the default holds them in memory, `skutter` in a
        // managed file, a multi-tenant embedder in its DB. Shared with the
        // per-request dispatch tasks, which record the wider scopes off an
        // `Approve`; the loop reads it (sync `is_granted`) to skip the prompt
        // for an already-granted call.
        // In-flight tool tasks per session (#167). A `Stop` on the inbound
        // fan-out aborts every task registered for that session, so a running
        // `bash` command or `script` run is actually cancelled — core
        // only clears the parked turn state, it never owns the execution.
        let cancels = CancelRegistry::default();
        // Aborts every session's in-flight dispatch/script task (#545) when this
        // executor's own task future drops — a `Stop` only cancels one session's
        // registered tasks; process shutdown must cancel all of them, since a
        // long-running `bash`, a parked approval, or a running
        // script each hold a `Holly` clone for as long as they run.
        let _cancel_all_on_drop = CancelAllOnDrop(cancels.clone());
        // Lag-proof decision delivery (#156): parked approvals await a oneshot
        // registered here, and the single inbound router below fans each head
        // decision to its waiter — closing the window where a per-task broadcast
        // park lagged and silently dropped an `Approve`/`Reject`/`Answer`.
        // Every card leaving it is announced to the heads (ADR-0240).
        let pending = crate::pending::PendingDecisions::announcing(holly.clone());
        // Open `ask_user` question content, keyed the same way as `pending`
        // (#515): `pending` alone can't answer `InMsg::ListQuestions`, since a
        // bare `oneshot::Sender` carries no question text. Shared with
        // `run_ask_user` (which owns insert/remove) and the router below
        // (which only reads it for a `ListQuestions` snapshot).
        let open_questions = crate::questions::OpenQuestions::default();
        let served_load_skill = skills.served_load_skill(script);
        let finish = crate::subagent::Finisher::new(finished, jobs.clone(), scripts.clone())
            .resuming(resumes_hibernated);
        // The ladder's long-lived shared state (issue #451), built once here
        // by moving the locals above: the lifecycle loop, the background
        // listeners and every ladder handler read them off this one struct.
        let ctx = LadderCtx {
            holly,
            registry,
            retained,
            jobs,
            scripts,
            pending,
            open_questions,
            resolver,
            agents,
            perm_modes,
            mode_table,
            plan_files,
            plan_root,
            cancels,
            tools,
            skills,
            served_load_skill,
            mcp_scopes,
            advertising,
            grading_root: root,
            grants,
            active_skill,
            validation,
            denials,
            attendance,
            catalog,
            workdirs,
            http_gate,
            trust: Arc::new(crate::script_trust::Trust::new(script_trusted, &skill_dirs)),
            host_namespaces,
            binding_sets,
            policies,
            libraries: crate::script_library::Libraries::new(script_libraries),
            interrupted: crate::script::Interrupted::default(),
            finish,
            request_mode,
            script,
            mode_ladder: mode_ladder.into(),
        };
        background::spawn_file_change_listener(&mut background, &ctx);
        background::spawn_decision_router(&mut background, inbound, &ctx);
        lifecycle::run(sub, resumes, probes, &ctx, &active).await;
    })
}
