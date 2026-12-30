//! Serving the engine handle's script checks and test runs (#1042): built
//! here, on the loop, from the very launch a `script` call in the session
//! would get ([`graded::launch`]) under the session's policy snapshot as it
//! stands — read once, never re-resolved (ADR-0270) — then run on their
//! own task.

use std::future::Future;

use entanglement_core::SessionId;
use tokio::sync::oneshot;
use tokio::task::JoinSet;

use crate::cancel::{CancelRegistry, TaskCanceller};
use crate::subagent::SpawnGuard;
use crate::tool_runner::{Dispatcher, Probe};

use super::{graded, LadderCtx};

const SCRIPT_OFF: &str = "the script tool is off in this engine";

/// The probes in flight. Every one is aborted when its caller drops the
/// engine handle's future, and all at once when the executor loop ends —
/// the set drops with it. A test run against a live session is also
/// cancelled by that session's `Stop`, and by its end, hibernation or
/// compaction ([`Self::release`]).
#[derive(Default)]
pub(in crate::tool_runner) struct ProbeTasks {
    set: JoinSet<()>,
    by_session: CancelRegistry,
}

impl ProbeTasks {
    /// `session` ended, hibernated or was compacted away: its test runs go.
    pub(in crate::tool_runner) fn release(&self, session: &SessionId) {
        self.by_session.cancel_session(session);
    }

    /// Run `work` on its own task, answering `reply` — unless the caller
    /// stops waiting first, which drops the run (a script's VM with it).
    /// With a live `session`, its `Stop` and release cancel it too.
    fn spawn<T: Send + 'static>(
        &mut self,
        ctx: &LadderCtx,
        session: Option<&SessionId>,
        mut reply: oneshot::Sender<anyhow::Result<T>>,
        work: impl Future<Output = T> + Send + 'static,
    ) {
        // Reap what finished, so the set stays bounded.
        while self.set.try_join_next().is_some() {}
        let handle = self.set.spawn(async move {
            tokio::select! {
                done = work => {
                    let _ = reply.send(Ok(done));
                }
                () = reply.closed() => {}
            }
        });
        // Only a live session registers: an id that is not live gets no
        // `Stop` and no end that would ever forget it.
        if let Some(session) = session.filter(|s| ctx.holly.is_live(s)) {
            ctx.cancels
                .register(session, TaskCanceller::task(handle.clone()));
            self.by_session
                .register(session, TaskCanceller::task(handle));
        }
    }
}

pub(in crate::tool_runner) fn serve(
    ctx: &LadderCtx,
    spawn_guard: &SpawnGuard,
    tasks: &mut ProbeTasks,
    probe: Probe,
) {
    match probe {
        Probe::Check {
            session,
            source,
            kind,
            reply,
        } => {
            if !ctx.script {
                let _ = reply.send(Err(anyhow::anyhow!(SCRIPT_OFF)));
                return;
            }
            let (dispatcher, launch, taken) = pinned_launch(ctx, spawn_guard, &session);
            tasks.spawn(ctx, None, reply, async move {
                crate::script::check_launch(&dispatcher, &launch, &taken, &source, &kind).await
            });
        }
        Probe::Test {
            session,
            test,
            reply,
        } => {
            if !ctx.script {
                let _ = reply.send(Err(anyhow::anyhow!(SCRIPT_OFF)));
                return;
            }
            let (dispatcher, launch, _) = pinned_launch(ctx, spawn_guard, &session);
            tasks.spawn(
                ctx,
                Some(&session),
                reply,
                crate::script::test_run(dispatcher, launch, test),
            );
        }
    }
}

/// [`graded::launch`] under the session's snapshot as it stands, its
/// dispatcher pinned to it so a nested MCP lookup reads that one too.
fn pinned_launch(
    ctx: &LadderCtx,
    spawn_guard: &SpawnGuard,
    session: &SessionId,
) -> (
    Dispatcher,
    crate::script::Launch,
    std::collections::BTreeSet<String>,
) {
    let policy = ctx.policies.peek(session);
    let (mut dispatcher, launch, taken) = graded::launch(ctx, spawn_guard, session, &policy);
    dispatcher.pinned = Some(policy);
    (dispatcher, launch, taken)
}
