//! [`AgentRegistry`] — the shared table of launched sub-agents, keyed by their
//! handle (a child `SessionId`, minted by `agent`). Records each
//! child's completion so a later `poll` (#605, formerly `agent_poll`, ADR-0026/
//! ADR-0161) can collect the answer.
//!
//! An entry follows its child across compactions (ADR-0234): the handle stays
//! the key the parent was given, while `session` tracks the live session that
//! now answers for it, and `parent` follows the spawning session to its own
//! compaction successor. Both are folded eagerly from lifecycle events and
//! re-derived from the engine's lossless directory ([`AgentRegistry::heal`])
//! before any read that hands out ownership.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use entanglement_core::SessionId;
use tokio::sync::watch;

mod lifecycle;
mod resumed;

/// Live status of a launched sub-agent, surfaced through [`AgentRegistry`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentStatus {
    /// The child is still running; no answer yet.
    Running,
    /// The child finished — carries its final answer and how long it ran
    /// (from the `Spawn` send to the child's `Done`).
    Complete { answer: String, elapsed: Duration },
}

/// A tracked child's session lifecycle, as observed by the tool executor's
/// engine-wide lifecycle fold (#609, ADR-0162 §4) — independent of
/// [`AgentStatus`], which tracks whether the *current* launch/send has an
/// answer yet, not whether the underlying session still exists. `agent_send`
/// consults this before ever queuing a `Prompt`: a closed or hibernated child
/// must refuse clearly rather than let the supervisor's lazy-`Prompt` path
/// silently respawn a *blank* session wearing the right id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildLifecycle {
    /// The child's session task is live (or has never been torn down).
    Live,
    /// Evicted from memory but resumable (`SessionHibernated`, ADR-0077) —
    /// the id is genuine but its context is gone from this process; sending
    /// it a fresh `Prompt` would lazily respawn it blank (ADR-0162 §4).
    Hibernated,
    /// Tombstoned (`SessionEnded`, always a `CloseSession` cascade) — the id
    /// is spent and can never run again (ADR-0028).
    Closed,
}

/// One tracked sub-agent: when it launched, which session spawned it, under
/// which profile, its last-known session lifecycle, and a watch handle to
/// observe its completion. The launch watcher owns the [`watch::Sender`];
/// every entry keeps a receiver so the last value survives the sender being
/// dropped, letting a late poll still read a completed answer.
#[derive(Clone)]
struct Entry {
    started: Instant,
    parent: SessionId,
    /// The live session answering for this handle: the handle itself until
    /// the child compacts, then its newest successor (ADR-0234).
    session: SessionId,
    /// The profile the child was launched under — "what launched it" in a
    /// #607 pending-operations listing.
    agent: String,
    status: watch::Receiver<AgentStatus>,
    lifecycle: ChildLifecycle,
    /// `lifecycle` was set by the finished-sub-agent policy (#1026) and
    /// holds until a real start: see [`AgentRegistry::heal`].
    retired: bool,
}

/// Result of [`AgentRegistry::begin_send`] — the outcome `agent_send` refuses
/// or proceeds on (#609, ADR-0162 §4).
pub enum SendOutcome {
    /// Accepted: the child is `poller`'s own and live. Carries the fresh
    /// watch sender to flip once the follow-up turn completes, the instant
    /// it started (mirrors [`AgentRegistry::register`]'s return), and the
    /// live session to prompt — the handle's newest compaction successor,
    /// or the handle itself (ADR-0234).
    Ok(watch::Sender<AgentStatus>, Instant, SessionId),
    /// No such handle was ever launched by `poller` — either it doesn't
    /// exist at all, or it belongs to a different session (#618's ownership
    /// scoping, generalized: the same message either way, so a stranger's
    /// guess can't confirm existence).
    Unknown,
    /// The child's session is tombstoned (`CloseSession` cascade, ADR-0028)
    /// — the id is spent and can never run again.
    Closed,
    /// The child's session is hibernated (ADR-0077) — evicted from memory
    /// but resumable. `agent_send` must not silently respawn it blank; the
    /// caller needs a head-driven resume (ADR-0112) first.
    Hibernated,
    /// The child's session is hibernated and the engine resumes it lazily
    /// on its next prompt (#1026): accepted like [`Self::Ok`], whose fields
    /// it carries, plus the status it replaced — what a failed resume
    /// restores, so the last answer stays pollable.
    Resume(watch::Sender<AgentStatus>, Instant, SessionId, AgentStatus),
}

/// One outstanding child launched by a session, as reported to a #607
/// pending-operations listing.
pub struct AgentOpInfo {
    pub session: SessionId,
    pub handle: String,
    /// The live session behind `handle` — differs from it once the child
    /// compacted (ADR-0234), and is what owns the child's own sub-agents.
    pub child_session: SessionId,
    pub agent: String,
    pub elapsed: Duration,
    pub status: AgentStatus,
}

/// Where the engine says a tracked child is now (ADR-0234): the live session
/// behind it and that session's spawn parent. Produced by the lookup
/// [`AgentRegistry::heal`] takes.
pub struct Placement {
    pub session: SessionId,
    pub parent: Option<SessionId>,
}

/// Shared table of launched sub-agents keyed by child `SessionId` (the handle
/// a `background: true` `agent` call returns). Cloned into every launch/poll task — the `Arc<Mutex>`
/// is only ever held briefly to insert or clone a receiver, never across an
/// `.await`, so pollers block on the watch channel, not the lock.
///
/// Scoped by spawning parent (#618): a handle is only ever handed back to the
/// session that launched it, so [`Self::view`] only resolves a lookup made by
/// that same parent — any other session's poll (even one that guesses or
/// otherwise learns the id) is treated as unknown, exactly like a poll for an
/// id that was never launched.
#[derive(Clone, Default)]
pub struct AgentRegistry {
    inner: Arc<Mutex<HashMap<SessionId, Entry>>>,
    /// Each sub-agent a resume's log revives, by the status of its last
    /// turn: what [`Self::track_resumed`] registers it with.
    resumed: Arc<Mutex<HashMap<SessionId, (Instant, AgentStatus)>>>,
}

impl AgentRegistry {
    /// Register a freshly-launched child as `Running`, owned by `parent` and
    /// launched under the `agent` profile. Returns the sender the launch
    /// watcher flips to `Complete`, plus the launch instant so it can report
    /// the same elapsed a poller would compute.
    pub fn register(
        &self,
        child: SessionId,
        parent: SessionId,
        agent: String,
    ) -> (watch::Sender<AgentStatus>, Instant) {
        let (tx, rx) = watch::channel(AgentStatus::Running);
        let started = Instant::now();
        self.lock().insert(
            child.clone(),
            Entry {
                started,
                parent,
                session: child,
                agent,
                status: rx,
                lifecycle: ChildLifecycle::Live,
                retired: false,
            },
        );
        (tx, started)
    }

    /// Track a sub-agent this registry never launched — one a resume rebuilt
    /// in a fresh process, announced by its `SessionStarted { parent }`
    /// (ADR-0234). `handle` is the id the parent knew it by: the head of the
    /// session's compaction lineage. It starts `Running` only when the
    /// resume's log shows its turn in flight, else with its last answer
    /// ([`Self::learn_resume`]) — an idle child must not keep its
    /// ancestors busy.
    /// Returns the sender a watcher flips on the child's next answer, or
    /// `None` when the session or handle is already tracked (a live launch,
    /// or a same-process hibernate/resume).
    pub fn track_resumed(
        &self,
        handle: SessionId,
        session: SessionId,
        parent: SessionId,
        agent: String,
    ) -> Option<watch::Sender<AgentStatus>> {
        let status = self.resumed_status(&session);
        let mut map = self.lock();
        if map.contains_key(&handle) || map.values().any(|e| e.session == session) {
            return None;
        }
        let (tx, rx) = watch::channel(status);
        map.insert(
            handle,
            Entry {
                started: Instant::now(),
                parent,
                session,
                agent,
                status: rx,
                lifecycle: ChildLifecycle::Live,
                retired: false,
            },
        );
        Some(tx)
    }

    /// Drop a child that never actually launched (the `Spawn` send failed), so a
    /// stray handle can't linger as perpetually `Running`.
    pub fn forget(&self, child: &SessionId) {
        self.lock().remove(child);
    }

    /// Begin an `agent_send` call against `child`, as seen by `poller`
    /// (#609, ADR-0162): the same ownership scoping [`Self::view`] enforces,
    /// plus the lifecycle check ADR-0162 §4 requires, resolved in one lock
    /// acquisition so there is no gap between "is this live" and "mint the
    /// new watch channel" for a session ending concurrently to slip through.
    /// On [`SendOutcome::Ok`], mints a fresh `Running` watch channel for the
    /// follow-up turn (mirroring [`Self::register`]) and returns its sender —
    /// `poll` (and a later `agent_send`) observes this channel from now on,
    /// so the prior launch/send's answer, if already `Complete`, is
    /// superseded the moment a new send is accepted.
    /// `resume` accepts a hibernated child as [`SendOutcome::Resume`] — the
    /// engine resumes it on the prompt (#1026) — instead of refusing it.
    pub fn begin_send(&self, poller: &SessionId, child: &SessionId, resume: bool) -> SendOutcome {
        let mut map = self.lock();
        let Some(entry) = map.get_mut(child) else {
            return SendOutcome::Unknown;
        };
        if &entry.parent != poller {
            return SendOutcome::Unknown;
        }
        match entry.lifecycle {
            ChildLifecycle::Closed => SendOutcome::Closed,
            ChildLifecycle::Hibernated if !resume => SendOutcome::Hibernated,
            lifecycle => {
                let (tx, rx) = watch::channel(AgentStatus::Running);
                let started = Instant::now();
                entry.started = started;
                let prior = std::mem::replace(&mut entry.status, rx).borrow().clone();
                let target = entry.session.clone();
                // Its teardown is queued ahead of this prompt, which resumes
                // it: from here the directory tells its liveness again.
                entry.retired = false;
                match lifecycle {
                    ChildLifecycle::Live => SendOutcome::Ok(tx, started, target),
                    _ => SendOutcome::Resume(tx, started, target, prior),
                }
            }
        }
    }

    /// A poller's view of `child`, as seen by `poller`: its launch instant and
    /// a fresh receiver. `None` when no such handle was ever launched *by
    /// `poller`* — either it doesn't exist at all, or it belongs to a
    /// different session, both of which the caller must treat identically to
    /// avoid confirming another session's handle exists.
    pub fn view(
        &self,
        poller: &SessionId,
        child: &SessionId,
    ) -> Option<(Instant, watch::Receiver<AgentStatus>)> {
        self.lock()
            .get(child)
            .and_then(|e| (&e.parent == poller).then(|| (e.started, e.status.clone())))
    }

    /// Snapshot launched children (#607, ADR-0161 §6) — the no-handle listing
    /// `poll`/`InMsg::ListOperations` answer with. `parent`, when set, scopes
    /// to that launcher only (the `poll` tool's own use, always scoped to the
    /// calling session); `None` spans every parent, mirroring
    /// [`crate::questions::OpenQuestions::snapshot`]'s filter convention.
    /// Unlike [`JobRegistry`][crate::jobs::JobRegistry], a completed
    /// entry is never evicted here, so it stays listed until the model polls
    /// it by handle — the model sees an unclaimed answer sitting there rather
    /// than losing track of it. Sorted by handle for a deterministic reply.
    pub fn snapshot(&self, parent: Option<&SessionId>) -> Vec<AgentOpInfo> {
        let mut list: Vec<AgentOpInfo> = self
            .lock()
            .iter()
            .filter(|(_, e)| parent.is_none_or(|p| p == &e.parent))
            .map(|(child, e)| AgentOpInfo {
                session: e.parent.clone(),
                handle: child.to_string(),
                child_session: e.session.clone(),
                agent: e.agent.clone(),
                elapsed: e.started.elapsed(),
                status: e.status.borrow().clone(),
            })
            .collect();
        list.sort_by(|a, b| a.handle.cmp(&b.handle));
        list
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, Entry>> {
        // Poisoning only happens if a holder panicked while mutating the map;
        // we never panic under the lock, so this is provably unreachable.
        self.inner.lock().expect("agent registry mutex poisoned")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn view_none_for_unknown_handle() {
        let reg = AgentRegistry::default();
        assert!(reg
            .view(&SessionId::new("parent"), &SessionId::new("nope"))
            .is_none());
    }

    #[tokio::test]
    async fn complete_is_readable_after_sender_dropped() {
        // A poll that arrives *after* the child finished (and the launch task
        // dropped its sender) must still read the completed answer.
        let reg = AgentRegistry::default();
        let parent = SessionId::new("p1");
        let child = SessionId::new("c1");
        let (tx, _started) = reg.register(child.clone(), parent.clone(), "build".to_string());
        tx.send(AgentStatus::Complete {
            answer: "done".to_string(),
            elapsed: Duration::from_millis(3),
        })
        .unwrap();
        drop(tx);

        let (_started, mut rx) = reg.view(&parent, &child).expect("entry present");
        rx.changed().await.ok();
        let status = rx.borrow().clone();
        assert_eq!(
            status,
            AgentStatus::Complete {
                answer: "done".to_string(),
                elapsed: Duration::from_millis(3),
            }
        );
    }

    #[tokio::test]
    async fn forget_removes_a_failed_launch() {
        let reg = AgentRegistry::default();
        let parent = SessionId::new("p3");
        let child = SessionId::new("c3");
        reg.register(child.clone(), parent.clone(), "build".to_string());
        reg.forget(&child);
        assert!(reg.view(&parent, &child).is_none());
    }

    #[tokio::test]
    async fn view_refuses_a_poll_from_a_non_owning_session() {
        // #618: the handle is only ever handed back to the session that
        // launched it — a different session that happens to know (or guess)
        // the agent_id must be treated exactly like an unknown handle.
        let reg = AgentRegistry::default();
        let parent = SessionId::new("owner");
        let stranger = SessionId::new("stranger");
        let child = SessionId::new("c4");
        reg.register(child.clone(), parent.clone(), "build".to_string());

        assert!(reg.view(&stranger, &child).is_none());
        assert!(reg.view(&parent, &child).is_some());
    }

    #[tokio::test]
    async fn snapshot_lists_only_the_parent_s_own_children() {
        let reg = AgentRegistry::default();
        let parent = SessionId::new("p5");
        let stranger = SessionId::new("stranger5");
        let child = SessionId::new("c5");
        reg.register(child.clone(), parent.clone(), "reviewer".to_string());

        let mine = reg.snapshot(Some(&parent));
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].session, parent);
        assert_eq!(mine[0].handle, child.to_string());
        assert_eq!(mine[0].agent, "reviewer");
        assert_eq!(mine[0].status, AgentStatus::Running);

        assert!(reg.snapshot(Some(&stranger)).is_empty());
        assert_eq!(reg.snapshot(None).len(), 1);
    }

    #[tokio::test]
    async fn snapshot_still_lists_a_completed_child() {
        // Unlike a job, a completed agent entry isn't evicted — it stays
        // listed until the model polls it by handle (#607).
        let reg = AgentRegistry::default();
        let parent = SessionId::new("p6");
        let child = SessionId::new("c6");
        let (tx, _started) = reg.register(child.clone(), parent.clone(), "build".to_string());
        tx.send(AgentStatus::Complete {
            answer: "done".to_string(),
            elapsed: Duration::from_millis(3),
        })
        .unwrap();

        let mine = reg.snapshot(Some(&parent));
        assert_eq!(mine.len(), 1);
        assert_eq!(
            mine[0].status,
            AgentStatus::Complete {
                answer: "done".to_string(),
                elapsed: Duration::from_millis(3),
            }
        );
    }

    /// #609: a fresh registration is `Live`, and `begin_send` accepts it —
    /// the common case `agent_send` takes for a running or idle child.
    #[tokio::test]
    async fn begin_send_accepts_a_live_owned_child() {
        let reg = AgentRegistry::default();
        let parent = SessionId::new("p7");
        let child = SessionId::new("c7");
        reg.register(child.clone(), parent.clone(), "build".to_string());

        assert!(matches!(
            reg.begin_send(&parent, &child, false),
            SendOutcome::Ok(..)
        ));
    }

    #[tokio::test]
    async fn begin_send_is_unknown_for_a_stranger_or_missing_handle() {
        let reg = AgentRegistry::default();
        let parent = SessionId::new("p8");
        let stranger = SessionId::new("stranger8");
        let child = SessionId::new("c8");
        reg.register(child.clone(), parent.clone(), "build".to_string());

        assert!(matches!(
            reg.begin_send(&stranger, &child, false),
            SendOutcome::Unknown
        ));
        assert!(matches!(
            reg.begin_send(&parent, &SessionId::new("nope"), false),
            SendOutcome::Unknown
        ));
    }

    #[tokio::test]
    async fn begin_send_refuses_a_closed_child() {
        let reg = AgentRegistry::default();
        let parent = SessionId::new("p9");
        let child = SessionId::new("c9");
        reg.register(child.clone(), parent.clone(), "build".to_string());
        reg.mark_closed(&child);

        assert!(matches!(
            reg.begin_send(&parent, &child, false),
            SendOutcome::Closed
        ));
    }

    #[tokio::test]
    async fn begin_send_refuses_a_hibernated_child() {
        let reg = AgentRegistry::default();
        let parent = SessionId::new("p10");
        let child = SessionId::new("c10");
        reg.register(child.clone(), parent.clone(), "build".to_string());
        reg.mark_hibernated(&child);

        assert!(matches!(
            reg.begin_send(&parent, &child, false),
            SendOutcome::Hibernated
        ));

        // A resumed child (`SessionStarted` re-fires) goes back to `Live`.
        reg.mark_live(&child);
        assert!(matches!(
            reg.begin_send(&parent, &child, false),
            SendOutcome::Ok(..)
        ));
    }

    /// #609: `begin_send`'s `Ok` mints a fresh channel, so a poll issued
    /// after a new send observes `Running` again even if the prior
    /// launch/send had already completed.
    #[tokio::test]
    async fn begin_send_resets_status_to_running() {
        let reg = AgentRegistry::default();
        let parent = SessionId::new("p12");
        let child = SessionId::new("c12");
        let (tx, _started) = reg.register(child.clone(), parent.clone(), "build".to_string());
        tx.send(AgentStatus::Complete {
            answer: "first answer".to_string(),
            elapsed: Duration::from_millis(1),
        })
        .unwrap();

        let SendOutcome::Ok(new_tx, _started, _) = reg.begin_send(&parent, &child, false) else {
            panic!("expected Ok");
        };
        let (_started, rx) = reg.view(&parent, &child).expect("entry present");
        assert_eq!(*rx.borrow(), AgentStatus::Running);

        new_tx
            .send(AgentStatus::Complete {
                answer: "second answer".to_string(),
                elapsed: Duration::from_millis(2),
            })
            .unwrap();
        let (_started, rx) = reg.view(&parent, &child).expect("entry present");
        assert_eq!(
            *rx.borrow(),
            AgentStatus::Complete {
                answer: "second answer".to_string(),
                elapsed: Duration::from_millis(2),
            }
        );
    }

    /// ADR-0234: once a child compacted, its handle answers from the
    /// successor — the retired id's `SessionEnded` no longer closes it, the
    /// parent still owns it, and a send targets the successor.
    #[tokio::test]
    async fn a_compacted_child_keeps_its_handle_and_answers_from_its_successor() {
        let reg = AgentRegistry::default();
        let (parent, child, succ) = (
            SessionId::new("p20"),
            SessionId::new("c20"),
            SessionId::new("c20-succ"),
        );
        reg.register(child.clone(), parent.clone(), "build".to_string());
        reg.follow_successor(&child, &succ);
        reg.mark_closed(&child);

        assert!(reg.view(&parent, &child).is_some());
        let SendOutcome::Ok(_, _, target) = reg.begin_send(&parent, &child, false) else {
            panic!("expected Ok");
        };
        assert_eq!(target, succ);
        assert_eq!(reg.snapshot(Some(&parent))[0].child_session, succ);
    }

    /// The two lifecycle events come from different tasks: an end folded
    /// before the successor's start is undone by the start.
    #[tokio::test]
    async fn a_successor_start_folded_after_the_end_revives_the_handle() {
        let reg = AgentRegistry::default();
        let (parent, child, succ) = (
            SessionId::new("p21"),
            SessionId::new("c21"),
            SessionId::new("c21-succ"),
        );
        reg.register(child.clone(), parent.clone(), "build".to_string());
        reg.mark_closed(&child);
        reg.follow_successor(&child, &succ);
        assert!(matches!(
            reg.begin_send(&parent, &child, false),
            SendOutcome::Ok(..)
        ));
    }

    /// ADR-0234: a re-parented child belongs to the new parent only.
    #[tokio::test]
    async fn reparent_moves_ownership_to_the_new_parent() {
        let reg = AgentRegistry::default();
        let (old, new, child) = (
            SessionId::new("old22"),
            SessionId::new("new22"),
            SessionId::new("c22"),
        );
        reg.register(child.clone(), old.clone(), "build".to_string());
        reg.reparent(&child, &new);
        assert!(reg.view(&old, &child).is_none());
        assert!(reg.view(&new, &child).is_some());
        assert_eq!(reg.snapshot(Some(&new)).len(), 1);
    }

    /// The lossless heal places every entry the engine can place, and leaves
    /// a closed one (which it cannot) closed and with its owner.
    #[tokio::test]
    async fn heal_follows_the_directory_and_leaves_a_closed_child_alone() {
        let reg = AgentRegistry::default();
        let (pred, succ) = (SessionId::new("pred23"), SessionId::new("succ23"));
        let (live, closed, compacted, compacted_succ) = (
            SessionId::new("live23"),
            SessionId::new("closed23"),
            SessionId::new("cmp23"),
            SessionId::new("cmp23-succ"),
        );
        for child in [&live, &closed, &compacted] {
            reg.register(child.clone(), pred.clone(), "build".to_string());
        }
        reg.mark_closed(&closed);
        reg.mark_closed(&compacted);

        reg.heal(|s| {
            let place = |session: &SessionId, parent: &SessionId| Placement {
                session: session.clone(),
                parent: Some(parent.clone()),
            };
            match s.0.as_str() {
                "live23" => Some(place(&live, &succ)),
                "cmp23" => Some(place(&compacted_succ, &succ)),
                _ => None,
            }
        });

        assert!(reg.view(&succ, &live).is_some());
        assert!(matches!(
            reg.begin_send(&succ, &compacted, false),
            SendOutcome::Ok(_, _, ref t) if t == &compacted_succ
        ));
        assert!(reg.view(&succ, &closed).is_none());
        assert!(matches!(
            reg.begin_send(&pred, &closed, false),
            SendOutcome::Closed
        ));
    }

    /// ADR-0234: a sub-agent rebuilt by a cold resume becomes pollable by its
    /// parent, under the handle the parent knew; an already-tracked one is
    /// left alone.
    #[tokio::test]
    async fn a_resumed_sub_agent_is_tracked_once() {
        let reg = AgentRegistry::default();
        let (parent, handle, succ) = (
            SessionId::new("p24"),
            SessionId::new("c24"),
            SessionId::new("c24-succ"),
        );
        assert!(reg
            .track_resumed(
                handle.clone(),
                succ.clone(),
                parent.clone(),
                "general".into()
            )
            .is_some());
        assert!(matches!(
            reg.begin_send(&parent, &handle, false),
            SendOutcome::Ok(_, _, ref t) if t == &succ
        ));
        assert!(reg
            .track_resumed(succ.clone(), succ, parent, "general".into())
            .is_none());
    }

    /// #1026: a hibernated child is refused unless the engine resumes it,
    /// then accepted as `Resume` aimed at its live session.
    #[tokio::test]
    async fn begin_send_resumes_a_hibernated_child_only_when_asked() {
        let reg = AgentRegistry::default();
        let (parent, child) = (SessionId::new("p30"), SessionId::new("c30"));
        reg.register(child.clone(), parent.clone(), "build".to_string());
        reg.mark_hibernated(&child);
        assert!(matches!(
            reg.begin_send(&parent, &child, false),
            SendOutcome::Hibernated
        ));
        assert!(matches!(
            reg.begin_send(&parent, &child, true),
            SendOutcome::Resume(_, _, ref t, _) if t == &child
        ));
        reg.mark_closed(&child);
        assert!(matches!(
            reg.begin_send(&parent, &child, true),
            SendOutcome::Closed
        ));
    }

    /// #1026: a finished child retires; a running one (a follow-up began)
    /// and an untracked session do not.
    #[tokio::test]
    async fn retire_skips_a_child_a_follow_up_already_began_on() {
        let reg = AgentRegistry::default();
        let (parent, child) = (SessionId::new("p31"), SessionId::new("c31"));
        let (tx, _) = reg.register(child.clone(), parent.clone(), "build".to_string());
        assert!(!reg.retire(&child, ChildLifecycle::Closed), "still running");
        tx.send(AgentStatus::Complete {
            answer: "a".into(),
            elapsed: Duration::ZERO,
        })
        .unwrap();
        assert!(reg.retire(&child, ChildLifecycle::Hibernated));
        assert!(matches!(
            reg.begin_send(&parent, &child, false),
            SendOutcome::Hibernated
        ));
        // A follow-up began (resumed): the next retire waits for its answer.
        let SendOutcome::Resume(..) = reg.begin_send(&parent, &child, true) else {
            panic!("expected Resume");
        };
        assert!(!reg.retire(&child, ChildLifecycle::Closed));
        assert!(!reg.retire(&SessionId::new("stranger"), ChildLifecycle::Closed));
    }

    /// #1026: a retired child keeps its mark while the engine still holds
    /// it, so a follow-up takes the resume path; a real start, or an undone
    /// retire, makes it live again. A failed resume can restore the answer
    /// the send replaced.
    #[tokio::test]
    async fn a_retired_child_is_not_healed_back_to_live() {
        let reg = AgentRegistry::default();
        let (parent, child) = (SessionId::new("p32"), SessionId::new("c32"));
        let (tx, _) = reg.register(child.clone(), parent.clone(), "build".to_string());
        let answered = AgentStatus::Complete {
            answer: "a".into(),
            elapsed: Duration::ZERO,
        };
        tx.send(answered.clone()).unwrap();
        let here = |s: &SessionId| {
            Some(Placement {
                session: s.clone(),
                parent: None,
            })
        };
        assert!(reg.retire(&child, ChildLifecycle::Hibernated));
        reg.heal(here);
        let SendOutcome::Resume(_, _, _, prior) = reg.begin_send(&parent, &child, true) else {
            panic!("expected Resume");
        };
        assert_eq!(prior, answered, "the answer a failed resume restores");
        // The accepted send ended the hold: the directory rules again.
        reg.heal(here);
        assert!(matches!(
            reg.begin_send(&parent, &child, true),
            SendOutcome::Ok(..)
        ));

        let (parent, child) = (SessionId::new("p33"), SessionId::new("c33"));
        let (tx, _) = reg.register(child.clone(), parent.clone(), "build".to_string());
        tx.send(answered.clone()).unwrap();
        assert!(reg.retire(&child, ChildLifecycle::Closed));
        reg.unretire(&child);
        let SendOutcome::Ok(tx, ..) = reg.begin_send(&parent, &child, false) else {
            panic!("expected Ok");
        };
        tx.send(answered).unwrap();
        assert!(reg.retire(&child, ChildLifecycle::Hibernated));
        reg.mark_live(&child);
        reg.heal(|_| None);
        assert!(matches!(
            reg.begin_send(&parent, &child, false),
            SendOutcome::Ok(..)
        ));
    }

    /// #1026 review: once the directory lost a retired child its teardown
    /// landed — it reads hibernated until an out-of-band revival, which
    /// then heals it live.
    #[tokio::test]
    async fn a_landed_retire_heals_live_on_a_later_revival() {
        let reg = AgentRegistry::default();
        let (parent, child) = (SessionId::new("p36"), SessionId::new("c36"));
        let (tx, _) = reg.register(child.clone(), parent.clone(), "build".to_string());
        tx.send(AgentStatus::Complete {
            answer: "a".into(),
            elapsed: Duration::ZERO,
        })
        .unwrap();
        assert!(reg.retire(&child, ChildLifecycle::Hibernated));
        reg.heal(|_| None);
        assert!(matches!(
            reg.begin_send(&parent, &child, false),
            SendOutcome::Hibernated
        ));
        reg.heal(|s| {
            Some(Placement {
                session: s.clone(),
                parent: None,
            })
        });
        assert!(matches!(
            reg.begin_send(&parent, &child, false),
            SendOutcome::Ok(..)
        ));
    }

    /// The handle a live session answers for: itself, or the head a
    /// compaction successor took over (ADR-0234).
    #[tokio::test]
    async fn handle_of_maps_the_live_session_to_its_handle() {
        let reg = AgentRegistry::default();
        let (parent, child, succ) = (
            SessionId::new("p37"),
            SessionId::new("c37"),
            SessionId::new("c37-succ"),
        );
        reg.register(child.clone(), parent, "build".to_string());
        assert_eq!(reg.handle_of(&child), Some(child.clone()));
        reg.follow_successor(&child, &succ);
        assert_eq!(reg.handle_of(&succ), Some(child.clone()));
        assert_eq!(reg.handle_of(&child), None);
    }

    /// #1026: a sub-agent a cold resume revived idle is registered with its
    /// last answer, so it keeps no ancestor busy; one in flight still runs.
    #[tokio::test]
    async fn an_idle_resumed_child_is_tracked_complete() {
        let reg = AgentRegistry::default();
        let (parent, idle, busy) = (
            SessionId::new("p34"),
            SessionId::new("c34"),
            SessionId::new("c35"),
        );
        reg.resumed.lock().unwrap().insert(
            idle.clone(),
            (
                Instant::now(),
                AgentStatus::Complete {
                    answer: "last".into(),
                    elapsed: Duration::ZERO,
                },
            ),
        );
        reg.track_resumed(idle.clone(), idle.clone(), parent.clone(), "general".into())
            .expect("tracked");
        reg.track_resumed(busy.clone(), busy.clone(), parent.clone(), "general".into())
            .expect("tracked");
        let (_, rx) = reg.view(&parent, &idle).unwrap();
        assert!(matches!(&*rx.borrow(), AgentStatus::Complete { answer, .. } if answer == "last"));
        let (_, rx) = reg.view(&parent, &busy).unwrap();
        assert_eq!(*rx.borrow(), AgentStatus::Running, "unlearned: it waits");
    }
}
