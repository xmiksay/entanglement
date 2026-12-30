//! How a tracked child's session lifecycle is folded: from the engine's
//! lifecycle broadcast, from its lossless directory, and from the
//! finished-sub-agent policy (#1026).

use entanglement_core::{Holly, SessionId};

use super::{AgentRegistry, AgentStatus, ChildLifecycle, Placement};

impl AgentRegistry {
    /// Record `child`'s session as hibernated (#609, ADR-0162 §4) — folded
    /// from an engine-wide `OutEvent::SessionHibernated` by the tool executor
    /// regardless of which session emitted it. A no-op for an id this
    /// registry never tracked (not every hibernating session is a launched
    /// sub-agent).
    pub fn mark_hibernated(&self, child: &SessionId) {
        self.set_lifecycle(child, ChildLifecycle::Hibernated);
    }

    /// Record `child`'s session as closed/tombstoned (#609, ADR-0162 §4) —
    /// folded from an engine-wide `OutEvent::SessionEnded`, which only ever
    /// fires on a `CloseSession` cascade (ADR-0028). Terminal for that
    /// session: only a compaction successor taking over the handle
    /// ([`Self::follow_successor`], [`Self::heal`]) makes the entry live again.
    pub fn mark_closed(&self, child: &SessionId) {
        self.set_lifecycle(child, ChildLifecycle::Closed);
    }

    /// Record `child`'s session as live again (#609, ADR-0162 §4) — folded
    /// from an engine-wide `OutEvent::SessionStarted`, which a head-driven
    /// resume (ADR-0112) re-emits for a previously-hibernated id. A no-op for
    /// a fresh registration (already `Live`) or an untracked id.
    /// A real start also ends a policy retire's hold (#1026).
    pub fn mark_live(&self, child: &SessionId) {
        for e in self.lock().values_mut().filter(|e| &e.session == child) {
            e.lifecycle = ChildLifecycle::Live;
            e.retired = false;
        }
    }

    /// Lifecycle events name the live session, not the handle, so they match
    /// on `session`: once a child compacted, its retired id's `SessionEnded`
    /// no longer touches the entry (ADR-0234).
    fn set_lifecycle(&self, session: &SessionId, lifecycle: ChildLifecycle) {
        for e in self.lock().values_mut().filter(|e| &e.session == session) {
            e.lifecycle = lifecycle;
        }
    }

    /// Eager fold of a compaction successor's `SessionStarted` (ADR-0234):
    /// every handle answered by `source` is now answered by `successor`,
    /// live again even if `source`'s `SessionEnded` was folded first (the two
    /// come from different tasks, so their broadcast order is not fixed).
    pub fn follow_successor(&self, source: &SessionId, successor: &SessionId) {
        for e in self.lock().values_mut().filter(|e| &e.session == source) {
            e.session = successor.clone();
            e.lifecycle = ChildLifecycle::Live;
            e.retired = false;
        }
    }

    /// Eager fold of an `OutEvent::ParentChanged` (ADR-0234): the child
    /// whose live session is `session` now belongs to `parent`.
    pub fn reparent(&self, session: &SessionId, parent: &SessionId) {
        for e in self.lock().values_mut().filter(|e| &e.session == session) {
            e.parent = parent.clone();
        }
    }

    /// The handle the parent knows the sub-agent whose live session is
    /// `session` by — the key `agent_send` orders its follow-ups under.
    pub fn handle_of(&self, session: &SessionId) -> Option<SessionId> {
        self.lock()
            .iter()
            .find(|(_, e)| &e.session == session)
            .map(|(handle, _)| handle.clone())
    }

    /// The agent profile the sub-agent whose live session is `session` was
    /// launched (or resumed) under. Recorded at spawn, not from the lossy
    /// broadcast, so agent narrowing (#936) can still bind an ancestor whose
    /// `SessionStarted` this process never folded.
    pub fn agent_of(&self, session: &SessionId) -> Option<String> {
        self.lock()
            .values()
            .find(|e| &e.session == session)
            .map(|e| e.agent.clone())
    }

    /// Re-derive every entry's live session, parent and liveness from
    /// `locate` — the lossless counterpart to the eager folds above, which
    /// read a lossy broadcast (the ADR-0231 pattern, extended by ADR-0234).
    /// An entry `locate` cannot place (closed, hibernated) is left as is,
    /// so an already-closed child stays closed and keeps its owner. A child
    /// the finished-sub-agent policy retired keeps its mark while the
    /// engine still holds it (#1026): its teardown is already queued ahead
    /// of anything sent now, so reviving it would aim a follow-up at a
    /// session about to go. Once the directory no longer holds it, the
    /// teardown landed and the mark has done its job: a later revival the
    /// directory shows (a head's resume) heals it live again.
    pub fn heal(&self, locate: impl Fn(&SessionId) -> Option<Placement>) {
        for e in self.lock().values_mut() {
            let Some(place) = locate(&e.session) else {
                e.retired = false;
                continue;
            };
            e.session = place.session;
            if let Some(parent) = place.parent {
                e.parent = parent;
            }
            if !e.retired {
                e.lifecycle = ChildLifecycle::Live;
            }
        }
    }

    /// [`Self::heal`] from the engine's own directory: follow the successor
    /// chain, then read the live session's parent.
    pub fn heal_from(&self, holly: &Holly) {
        self.heal(|s| {
            let current = holly.successor_of(s).unwrap_or_else(|| s.clone());
            let info = holly.session_info(&current)?;
            Some(Placement {
                session: current,
                parent: info.parent,
            })
        });
    }

    /// Mark the sub-agent whose live session is `session` hibernated or
    /// closed by the finished-sub-agent policy (#1026), unless a follow-up
    /// already began on it (its status is `Running` again). `false` then, or
    /// for an untracked session. One lock with [`Self::begin_send`], so a
    /// send and a retire never cross.
    pub fn retire(&self, session: &SessionId, lifecycle: ChildLifecycle) -> bool {
        let mut map = self.lock();
        let Some(entry) = map.values_mut().find(|e| &e.session == session) else {
            return false;
        };
        if *entry.status.borrow() == AgentStatus::Running {
            return false;
        }
        entry.lifecycle = lifecycle;
        entry.retired = true;
        true
    }

    /// Undo [`Self::retire`] when its teardown could not be queued.
    pub fn unretire(&self, session: &SessionId) {
        for e in self.lock().values_mut().filter(|e| &e.session == session) {
            if e.retired {
                e.lifecycle = ChildLifecycle::Live;
                e.retired = false;
            }
        }
    }
}
