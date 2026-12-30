//! The executor's lifecycle-folding event loop (issue #712, split out of
//! `tool_runner.rs`): consumes the engine's outbox, folds session lifecycle
//! events into the executor's bookkeeping, and hands each `ToolExec` to the
//! interception ladder ([`super::ladder::route_tool_exec`]) — the loop only
//! routes, every handler runs on its own task.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use entanglement_core::{Agent, AgentState, Holly, InMsg, OutEvent, SessionId};
use tokio::sync::broadcast::{self, error::RecvError};

use super::ladder::{self, Intercept, LadderCtx};

// A closed or hibernated session's executor-side bookkeeping.
mod release;

/// Run the executor loop until the engine's outbox closes. `active` is the
/// shared per-session agent map this loop is the sole writer of.
pub(super) async fn run(
    mut sub: broadcast::Receiver<OutEvent>,
    mut resumes: broadcast::Receiver<InMsg>,
    mut probes: tokio::sync::mpsc::UnboundedReceiver<super::Probe>,
    ctx: &LadderCtx,
    active: &Mutex<HashMap<SessionId, Agent>>,
) {
    // Active agent per session. Folded from lifecycle events, but the fold
    // is a *lossy* broadcast — so it is authoritatively self-healed on every
    // `ToolExec` from the agent name that event carries (#156). See the
    // `ToolExec` arm below. Shared (`Arc<Mutex<..>>`, a param) with the
    // default `ModeResolver` (#311) so it reads the same folded view; this
    // loop is the sole writer, so the brief locks never contend.
    //
    // Per-session *in-flight* request_id dedupe (#274, ADR-0071): the set of
    // `ToolExec` request ids this executor has dispatched but not yet seen
    // resolved. Core arms a re-offer timer while a turn is parked and re-emits
    // the pending batch after a stretch of silence (its recovery for an offer
    // dropped under broadcast lag), so the *same* `ToolExec` can arrive twice
    // — once as the original, once as a re-offer while the first is still
    // running. Running it twice would double-execute a `bash`/`edit`/spawn, so
    // an id still in flight is skipped. An id is dropped again on the
    // `ToolOutput` core emits when the call resolves (its result was folded),
    // so a *later* round that legitimately reuses the same id — core matches
    // by id only within the current round's pending set — is not wrongly
    // skipped. This loop is single-threaded (it routes before spawning the
    // detached handler, and consumes `ToolExec`/`ToolOutput` in broadcast
    // order), so the check is race-free without a lock. Cleared per session on
    // `SessionEnded`.
    let mut in_flight: HashMap<SessionId, HashSet<String>> = HashMap::new();
    // Bounds the spawn tree (#76): tracks parent links from lifecycle events
    // and per-root running sub-agent counts. Lives in this single-threaded loop, so the
    // spawn decision below is race-free.
    let mut spawn_guard = crate::subagent::SpawnGuard::new();
    let mut resumes_open = true;
    let mut probes_open = true;
    // The engine handle's script checks and test runs (#1042): dropped
    // with this loop, which aborts every one still running.
    let mut probe_tasks = ladder::ProbeTasks::default();
    loop {
        // A `Resume` is fanned out once admitted and replayed but before
        // its sessions start, so its records are here before any `ToolExec`
        // it re-offers: biased,
        // they are always read first (#1019). Queued events come before a
        // probe, so a `SetMode` folded ahead of a test run applies to it.
        let event = tokio::select! {
            biased;
            msg = resumes.recv(), if resumes_open => {
                match msg {
                    Ok(InMsg::Resume { session, records, copy }) => {
                        ctx.interrupted.learn(&records, copy.then_some(&session));
                        ctx.policies.learn_resume(&session, &records, copy);
                        // Whether each revived sub-agent is idle (#1026).
                        ctx.registry.learn_resume(&records);
                    }
                    Ok(_) => {}
                    Err(RecvError::Lagged(n)) => {
                        tracing::warn!(skipped = n, "tool executor lagged on inbound; a resume may re-run an interrupted script");
                    }
                    Err(RecvError::Closed) => resumes_open = false,
                }
                continue;
            }
            event = sub.recv() => event,
            // Served here, where the session's ancestor chain is.
            probe = probes.recv(), if probes_open => {
                match probe {
                    Some(probe) => ladder::serve_probe(ctx, &spawn_guard, &mut probe_tasks, probe),
                    None => probes_open = false,
                }
                continue;
            }
        };
        // Before any arm below: a session's policy is resolved before its
        // first `ToolExec` can read it (#1045).
        if let Ok(ev) = &event {
            ctx.policies.fold(ev);
        }
        match event {
            Ok(OutEvent::SessionStarted {
                session,
                parent,
                predecessor,
                agent,
                ..
            }) => {
                spawn_guard.record_start(session.clone(), parent.clone());
                // A compaction successor takes over its retired
                // predecessor's background work (ADR-0231) and its scripts'
                // cards (ADR-0238); a `/fork` copy sets no `predecessor`.
                // This eager fold keeps a head's listings right; a lagged
                // drop is healed from the supervisor's directory. Both walk
                // the whole chain back (ADR-0242).
                if let Some(p) = &predecessor {
                    ctx.adopt_lineage(&session);
                    // A compacted sub-agent answers from its successor; a
                    // root's sub-agents keep its tree budget (ADR-0234).
                    ctx.registry.follow_successor(p, &session);
                    spawn_guard.inherit_budget(p, &session);
                }
                // A sub-agent a cold resume rebuilt (ADR-0234).
                if let Some(parent) = &parent {
                    crate::subagent::track_resumed(
                        &ctx.holly,
                        &ctx.registry,
                        &session,
                        parent,
                        &agent,
                        &ctx.finish,
                    );
                }
                // A head-driven resume (ADR-0112) re-emits `SessionStarted`
                // for a previously-hibernated child (#609, ADR-0162 §4) — a
                // no-op for any other session, since a fresh registration is
                // already `Live` and an untracked id has no entry to update.
                ctx.registry.mark_live(&session);
                let started_agent = ctx
                    .agents
                    .read()
                    .expect("agent-catalog lock poisoned")
                    .get(&agent)
                    .cloned();
                if let Some(p) = started_agent.clone() {
                    active
                        .lock()
                        .expect("active-agent mutex poisoned")
                        .insert(session.clone(), p);
                }
            }
            // A sub-agent moved under a compaction successor (ADR-0234);
            // `poll`/`agent_send` re-derive it if this is dropped.
            Ok(OutEvent::ParentChanged { session, parent }) => {
                ctx.registry.reparent(&session, &parent);
                spawn_guard.record_start(session, Some(parent));
            }
            Ok(OutEvent::AgentChanged { session, agent }) => {
                if let Some(p) = ctx
                    .agents
                    .read()
                    .expect("agent-catalog lock poisoned")
                    .get(&agent)
                    .cloned()
                {
                    active
                        .lock()
                        .expect("active-agent mutex poisoned")
                        .insert(session, p);
                }
            }
            // The session's permission mode changed (ADR-0207 stage 4):
            // fold the same way `active` folds `AgentChanged`, so
            // `ModeResolver` reads the current mode. Fires once at
            // session start (mirroring `AgentChanged`) and again on every
            // `InMsg::SetMode`. A running script re-reads it before each
            // nested call (ADR-0243).
            Ok(OutEvent::ModeChanged { session, mode }) => {
                super::lock_modes(&ctx.perm_modes).insert(session, mode);
            }
            // A hibernated session (#318) tore down just like an ended one, so
            // its executor-side bookkeeping is equally moot — release it. Its
            // persisted "always" grants survive; a resume rebuilds the rest.
            Ok(ev @ OutEvent::SessionEnded { .. })
            | Ok(ev @ OutEvent::SessionHibernated { .. }) => {
                let session = ev
                    .session()
                    .cloned()
                    .expect("SessionEnded/SessionHibernated always carry a session");
                ctx.release(&session, matches!(ev, OutEvent::SessionHibernated { .. }));
                // A compaction retires the predecessor here too.
                probe_tasks.release(&session);
                // Drop the re-offer dedupe set (#274): its request ids can
                // never recur once the session is gone.
                in_flight.remove(&session);
            }
            // A skill's "active" posture scopes one model turn (#400,
            // ADR-0106; posture-only since ADR-0194): clear it here so a
            // later turn can `load_skill` a different one (or none)
            // cleanly, and tell any listening head via
            // `OutEvent::SkillActive { skill_id: None, .. }`. The
            // repeat-denial tracker (ADR-0207 §11) shares this same
            // per-turn scope.
            Ok(OutEvent::Done { session, .. }) => {
                clear_active_skill(&ctx.holly, &ctx.active_skill, &session);
                ctx.denials.clear(&session);
            }
            // A `Stop` that lands while a batch is parked unwinds with no
            // `ToolResult`/`ToolOutput` for its still-running calls (#448):
            // core clears the parked turn state and emits a terminal
            // `Status` without ever resolving them, so the #274 dedupe set
            // above would otherwise leak their request ids for the rest of
            // the session's life. Core only ever sends `Idle` on session
            // start (before any `ToolExec`, so the set is already empty) or
            // — since ADR-0139 — `Done` on a `Stop` (never mid-turn), so
            // dropping the session's whole set is exactly "no call is in
            // flight any more", not an approximation. `Idle` is kept for
            // the genuine start case; both states fold to the same cleanup.
            Ok(OutEvent::Status {
                session,
                state: AgentState::Idle | AgentState::Done,
                ..
            }) => {
                in_flight.remove(&session);
            }
            // A resolved call (#274): core folded its result and emitted this
            // `ToolOutput`, so the id is no longer in flight — drop it from the
            // dedupe set. This frees the id for a later round to reuse (core
            // matches by id only within a round's pending set) while keeping an
            // *unresolved* in-flight call guarded against a double-run re-offer.
            Ok(OutEvent::ToolOutput {
                session,
                request_id,
                ..
            }) => {
                if let Some(set) = in_flight.get_mut(&session) {
                    set.remove(&request_id);
                }
            }
            // The parked `ToolExec` seq is deliberately ignored (#157): every
            // event the runtime authors around this call (an approval
            // `ToolRequest`/`UserQuestion`, a `Plan`/`TaskList` snapshot, a
            // `FileChange`) mints a fresh per-session seq via
            // `Holly::emit_for_session`, so `(session, seq)` stays unique.
            Ok(OutEvent::ToolExec {
                session,
                seq,
                request_id,
                tool,
                input,
                agent,
                envelope,
                workdir,
            }) => {
                // Idempotence for core's re-offer timer (#274, ADR-0071):
                // skip a request id whose call is still in flight. Core
                // re-offers a parked batch after silence to recover an offer
                // dropped under broadcast lag; a re-offer of a call this
                // executor is already running must not run a second time. The
                // first offer records the id; a re-offer while it is unresolved
                // is a no-op. The id is dropped on the resolving `ToolOutput`
                // below, so a later round reusing it still dispatches.
                if !in_flight
                    .entry(session.clone())
                    .or_default()
                    .insert(request_id.clone())
                {
                    tracing::debug!(
                        %request_id,
                        "skipping re-offered ToolExec (still in flight)"
                    );
                    continue;
                }
                // Authoritative self-heal (#156): the emitting session's
                // active agent rides on the `ToolExec` itself, so resolve it
                // from the registry and overwrite the folded entry *before*
                // any permission decision (spawn gating still reads
                // `active`). The lifecycle
                // fold above is a lossy broadcast — under burst a dropped
                // `SessionStarted`/`AgentChanged` would leave a restricted
                // session unseen and (pre-#156) fail *open*. This makes the
                // leaf's gate authoritative regardless of that drop; the
                // fail-closed `ModeResolver` default (an unseen session's
                // mode) covers only the residual unknown case.
                if let Some(p) = ctx
                    .agents
                    .read()
                    .expect("agent-catalog lock poisoned")
                    .get(&agent)
                    .cloned()
                {
                    active
                        .lock()
                        .expect("active-agent mutex poisoned")
                        .insert(session.clone(), p);
                }
                // The tool mask is retired (ADR-0207 §8, "the mask
                // machinery is deleted"): every tool advertised is
                // dispatchable, graded by the session's permission mode
                // instead of withheld by an agent allowlist. The
                // routes below are a `match` (mutually exclusive), so
                // adding one is a compiler-checked exhaustiveness change,
                // not an ordering hazard. Each handler runs on its own
                // task; the loop only routes.
                // Relative paths resolve against the call's workdir (#764):
                // rewritten root-relative before any route grades them.
                ctx.workdirs.observe(&session, workdir.as_deref());
                let wd = workdir.as_deref().map(std::path::Path::new);
                // The served `load_skill` outranks a registered one here as
                // at dispatch (ADR-0266), so the latter's path args never
                // rewrite a call it will not run.
                let owner = (ctx.served_load_skill.clone())
                    .filter(|t| t.name() == tool.as_str())
                    .or_else(|| {
                        ctx.tools
                            .read()
                            .expect("tool registry lock poisoned")
                            .get(&tool)
                    });
                let rewritten =
                    crate::path_grading::rewrite_with(owner, &ctx.plan_root, wd, &tool, &input);
                let input = rewritten.unwrap_or(input);
                let route = Intercept::classify(&tool);
                tracing::trace!(
                    %tool,
                    ?route,
                    bypasses_permission = route.bypasses_permission(),
                    "routing tool exec"
                );
                ladder::route_tool_exec(
                    ctx,
                    &mut spawn_guard,
                    route,
                    envelope,
                    session,
                    seq,
                    request_id,
                    tool,
                    input,
                )
                .await;
            }
            Ok(_) => {}
            // A lagging executor drops broadcast events; the affected turn
            // stays parked, but that's preferable to executing stale calls.
            Err(RecvError::Lagged(n)) => {
                tracing::warn!(skipped = n, "tool executor lagged; some ToolExec dropped");
            }
            Err(RecvError::Closed) => break,
        }
    }
}

/// Clear `session`'s skill-active posture (#400, ADR-0106) — the turn's
/// `Done`, the natural end of a skill's scope. A no-op (no wire event) when
/// no skill was active, matching [`activate_skill`]'s "only tell a head about
/// a real change" shape.
fn clear_active_skill(
    holly: &Holly,
    active_skill: &Arc<Mutex<HashSet<SessionId>>>,
    session: &SessionId,
) {
    if active_skill
        .lock()
        .expect("active-skill mutex poisoned")
        .remove(session)
    {
        holly.emit_for_session(session, |seq| OutEvent::SkillActive {
            session: session.clone(),
            seq,
            skill_id: None,
            allowed_tools: None,
        });
    }
}
