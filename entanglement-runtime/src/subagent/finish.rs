//! What happens to a sub-agent once its parent collected its turn's answer
//! (#1026): kept live (the default), hibernated or closed.
//!
//! "Finished" is narrow on purpose. The wait must have ended on a turn's
//! `Done` that carried an answer — a parked child (a card or question
//! pending) has emitted none, and a wait that ended on a hibernate, an end
//! or a lagged watcher settles nothing. And the child's sub-tree must be
//! quiet: a hibernate or close cascades over its sub-agents and drops a
//! turn mid-stream, so a child with a running sub-agent, background script
//! or background job anywhere under it is kept — its root's `idle_ttl`
//! still evicts it later (#1097).

use std::sync::Arc;
use std::time::Duration;

use entanglement_core::{Holly, InMsg, OutEvent, SessionId};
use tokio::sync::{Mutex, MutexGuard};

use crate::agent_registry::{AgentRegistry, AgentStatus, ChildLifecycle};
use crate::jobs::{JobRegistry, JobStatus};
use crate::script_ops::ScriptRegistry;

/// What the runtime does with a sub-agent once its parent collected the
/// answer of its turn — the blocking `agent`/`agent_send` reply, or the
/// background watcher recording it for `poll`. Set with
/// [`EngineBuilder::finished_subagents`](crate::EngineBuilder::finished_subagents).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FinishedSubagent {
    /// Leave it live: it holds its context in memory until its root's
    /// `idle_ttl` sweep, a `CloseSession`, or the engine's shutdown (which
    /// ends it, #1093).
    #[default]
    Keep,
    /// Hibernate it (`SessionHibernated`): its memory is freed, its id stays
    /// resumable — by `agent_send`, which resumes it lazily, or by the
    /// embedder through its `SessionLoader`. Needs
    /// `UnknownSession::Resume`. The value to prefer when children should
    /// stay reachable.
    Hibernate,
    /// Close it (`SessionEnded`): the id is spent, `agent_send` refuses it;
    /// its collected answer stays readable through `poll`.
    Close,
}

/// How long [`Finisher::settle`] waits for a retired child's teardown to
/// broadcast — it always does; this only bounds a task that never retires.
const TEARDOWN_WAIT: Duration = Duration::from_secs(10);

/// The executor's side of [`FinishedSubagent`]: the policy, whether the
/// engine resumes a hibernated child on its next prompt, and the registries
/// that tell a quiet child from one with work still running under it.
#[derive(Clone)]
pub struct Finisher {
    policy: FinishedSubagent,
    resumes: bool,
    jobs: JobRegistry,
    scripts: ScriptRegistry,
    /// Orders a retire against a follow-up: [`Self::settle`] holds it until
    /// the child's teardown landed, `agent_send` while it reads the child's
    /// state and queues its prompt — so a prompt never overtakes a
    /// hibernate or close into the engine's inbox.
    gate: Arc<Mutex<()>>,
}

impl Finisher {
    /// `policy` over these registries — the executor's own, so a child's
    /// background jobs and scripts are seen. `agent_send` resumes a
    /// hibernated child only once [`Self::resuming`] says the engine can.
    pub fn new(policy: FinishedSubagent, jobs: JobRegistry, scripts: ScriptRegistry) -> Self {
        Self {
            policy,
            resumes: false,
            jobs,
            scripts,
            gate: Arc::default(),
        }
    }

    /// Today's behaviour: every finished child stays live.
    pub fn keep() -> Self {
        Self::new(
            FinishedSubagent::Keep,
            JobRegistry::new(),
            ScriptRegistry::new(),
        )
    }

    /// Whether the engine lazily resumes a hibernated id on its next prompt
    /// (`UnknownSession::Resume`) — what lets `agent_send` reach a
    /// hibernated child instead of refusing it.
    pub fn resuming(mut self, resumes: bool) -> Self {
        self.resumes = resumes;
        self
    }

    pub fn resumes_hibernated(&self) -> bool {
        self.resumes
    }

    /// Held by `agent_send` from reading a child's state to queueing its
    /// prompt; see [`Self::settle`].
    pub(crate) async fn order(&self) -> MutexGuard<'_, ()> {
        self.gate.lock().await
    }

    /// Apply the policy to `settled`, the live session whose turn's answer
    /// was just collected (the child, or its compaction successor). Call it
    /// after recording the answer and before replying it, so a follow-up
    /// `agent_send` already sees the child's new lifecycle.
    pub async fn settle(
        &self,
        holly: &Holly,
        registry: &AgentRegistry,
        settled: Option<&SessionId>,
    ) {
        let Some(session) = settled else { return };
        let (lifecycle, msg) = match self.policy {
            FinishedSubagent::Keep => return,
            FinishedSubagent::Hibernate => (
                ChildLifecycle::Hibernated,
                InMsg::HibernateSession {
                    session: session.clone(),
                },
            ),
            FinishedSubagent::Close => (
                ChildLifecycle::Closed,
                InMsg::CloseSession {
                    session: session.clone(),
                },
            ),
        };
        let _order = self.order().await;
        // The entry may still name the compacted-away id the successor
        // replaced (ADR-0234).
        registry.heal_from(holly);
        if self.busy_under(registry, session) {
            tracing::debug!(%session, "finished sub-agent kept: work still runs under it");
            return;
        }
        // Subscribed before the liveness check: an id the directory still
        // holds is torn down after it — by this message or a cascade.
        let mut events = holly.subscribe();
        // One lock with `begin_send`: a follow-up that already began wins.
        if holly.session_info(session).is_none() || !registry.retire(session, lifecycle) {
            return;
        }
        if holly.send(msg).await.is_err() {
            return;
        }
        // Held until the teardown lands: until then the engine's directory
        // still holds the child, and a follow-up would heal it back to live.
        let teardown = async {
            loop {
                match events.recv().await {
                    Ok(OutEvent::SessionHibernated { session: s, .. })
                    | Ok(OutEvent::SessionEnded { session: s, .. })
                        if &s == session =>
                    {
                        return
                    }
                    Ok(_) => {}
                    Err(_) => return,
                }
            }
        };
        if tokio::time::timeout(TEARDOWN_WAIT, teardown).await.is_err() {
            tracing::warn!(%session, "finished sub-agent's teardown never arrived");
        }
    }

    /// Whether anything still runs in `session`'s sub-tree: a background
    /// script or job of its own, or a sub-agent that is running or has
    /// such work under it.
    fn busy_under(&self, registry: &AgentRegistry, session: &SessionId) -> bool {
        self.scripts
            .snapshot_ops(Some(session))
            .iter()
            .any(|s| s.running)
            || self
                .jobs
                .snapshot(Some(session))
                .iter()
                .any(|j| matches!(j.status, JobStatus::Running))
            || registry.snapshot(Some(session)).iter().any(|child| {
                child.status == AgentStatus::Running
                    || self.busy_under(registry, &child.child_session)
            })
    }
}

#[cfg(test)]
mod tests;
