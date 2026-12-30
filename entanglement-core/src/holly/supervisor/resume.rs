//! `Resume`: rebuild a session (and its still-live spawn sub-tree) from the
//! embedder's replayed log.

use tokio::sync::mpsc;

use super::ancestry::logged_parent;
use super::{unknown, Supervisor};
use crate::holly::routing::{emit_supervisor_error, resume_meta};
use crate::holly::SESSION_CMD_CAPACITY;
use crate::protocol::{InMsg, OutEvent, SessionId};
use crate::session::{log_starts, session_loop, Records, Session, SessionCmd, SessionStart};

/// How a `Resume` reached the supervisor: the embedder's explicit
/// `Holly::resume`, or its `SessionLoader` answering a message for the id.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Origin {
    Explicit,
    Loaded,
}

impl Supervisor {
    /// `Resume`: refuse a closed, live, compacted-away or ended id, or a log
    /// that is not its own, else replay `session_id` and cascade over its
    /// sub-tree.
    pub(super) async fn resume(
        &mut self,
        session_id: &SessionId,
        records: &[(Option<InMsg>, OutEvent)],
    ) {
        if let Some(reason) = self.resume_refusal(session_id, records, Origin::Explicit) {
            emit_supervisor_error(&self.events, &self.seqs, session_id, &reason);
            return;
        }
        self.revive(session_id, records);
    }

    /// Why `records` must not resume as `session_id`, if they must not.
    /// Learns the log's compaction lineages first, so a fresh process knows
    /// a compacted-away id from its log alone (ADR-0243).
    pub(super) fn resume_refusal(
        &self,
        session_id: &SessionId,
        records: &[(Option<InMsg>, OutEvent)],
        origin: Origin,
    ) -> Option<String> {
        // A retired id is single-use; refuse rather than resurrect (ADR-0028).
        if self.closed.contains(session_id) {
            return Some("cannot resume a closed session id (ids are single-use)".into());
        }
        // Resuming a live id would overwrite its sender and orphan the running
        // task (it sees its channel close mid-turn). Refuse, like `Spawn`.
        if self.sessions.contains_key(session_id) {
            return Some("cannot resume an already-live session id".into());
        }
        self.learn_lineages(records);
        // A compacted-away session is not resumable (ADR-0243): its lineage
        // goes on in its successor, and a second line would branch it.
        // `ForkSession` is the way to branch.
        if let Some(end) = self.session_meta.successor_of(session_id) {
            return Some(format!(
                "session `{}` compacted into `{end}`; resume `{end}` (fork `{end}` to branch)",
                session_id.0,
                end = end.0
            ));
        }
        // A sub-agent its log shows ended was closed — or ended with the
        // process — and a root's resume would not revive it either: ids are
        // single-use (ADR-0028). A root is left alone, as it always was.
        if ended_child(records, session_id) {
            return Some(unknown::ENDED_CHILD.into());
        }
        // A log that is not `session`'s own (#1025): a loader that keyed a
        // sub-agent's id to its own (empty) rows, or handed another root's
        // file. Replaying it would cache a blank session — or fold a foreign
        // one into this id — under a live id.
        if !self.is_its_log(session_id, records, origin) {
            return Some(unknown::NOT_ITS_LOG.into());
        }
        None
    }

    /// Replay an admitted `session_id` and cascade over its sub-tree.
    pub(super) fn revive(&mut self, session_id: &SessionId, records: &[(Option<InMsg>, OutEvent)]) {
        let Some(children) = self.spawn_resumed(session_id, records) else {
            // A failure already emitted an `Error`; leave the id unclaimed
            // rather than half-registering it (issue #105).
            return;
        };
        // Cascade (#415): a root's log carries its whole spawn sub-tree
        // (persistence folds every spawned child into the root file), so a
        // sub-agent still "live" as of where recording stopped — a
        // `SessionStarted` with no matching `SessionEnded`/`SessionHibernated`
        // — is re-materialized too, the same way `CloseSession`/
        // `HibernateSession` cascade over the sub-tree on teardown. Without
        // this, a resumed parent's `children` mirror lists ids with no task
        // behind them, and touching one hits the lazy-`Prompt` path's
        // known-child refusal (issue #639) instead of actually resuming.
        let mut queue: Vec<SessionId> = children;
        let mut cursor = 0;
        while cursor < queue.len() {
            let child = queue[cursor].clone();
            cursor += 1;
            if self.closed.contains(&child) || self.sessions.contains_key(&child) {
                continue;
            }
            // A child still unwinding from a hibernate stays hibernated: unless
            // its task panicked, its `SessionHibernated` is still to come, so
            // these records only lack it, and the complete log (or a fresh
            // process) would not revive it either. A panicked task writes no
            // `SessionHibernated`, so its complete log would revive it; that
            // edge is accepted (the watcher logs the panic). An explicit
            // `Resume` of it starts a task that waits for its old task's exit
            // (#892, ADR-0244 §4).
            if self.retiring.contains_key(&child) {
                continue;
            }
            if let Some(grandchildren) = self.spawn_resumed(&child, records) {
                queue.extend(grandchildren);
            }
        }
    }

    /// Whether `records` can be `session`'s log: it starts `session`; or
    /// `session` is no sub-agent this engine knows (a sub-agent's history
    /// only ever lives in its root's log, beside its `SessionStarted`) and
    /// the log starts nobody (a bare single-session log, which replay folds
    /// whole) — or, resumed explicitly, never names `session` at all: the
    /// documented copy of a log into a fresh id (`resumable_prefix`), which
    /// resumes as a copy of the log's root. A loader is asked for the id's
    /// own log, so one that starts only others is foreign.
    fn is_its_log(
        &self,
        session: &SessionId,
        records: &[(Option<InMsg>, OutEvent)],
        origin: Origin,
    ) -> bool {
        if log_starts(records, session) {
            return true;
        }
        if self.parent_links.get(session).is_some_and(Option::is_some) {
            return false;
        }
        let starts_any = records
            .iter()
            .any(|(_, ev)| matches!(ev, OutEvent::SessionStarted { .. }));
        !starts_any || (origin == Origin::Explicit && !names(records, session))
    }

    /// Re-learn the compaction lineages `records` hold, so a fresh process
    /// can still resolve a retired id to its successor and a successor back
    /// to the handle its parent knew (ADR-0234), and an ancestor walk maps a
    /// compacted ancestor to its successor (ADR-0246).
    pub(super) fn learn_lineages(&self, records: &[(Option<InMsg>, OutEvent)]) {
        for (_, ev) in records {
            if let OutEvent::SessionStarted {
                session,
                predecessor: Some(source),
                ..
            } = ev
            {
                self.session_meta.record_successor(source, session);
            }
        }
    }

    /// Replay `target` from a shared log and register it exactly like a live
    /// `Spawn`/`Resume` would — `session_meta`, `parent_links` (when it has a
    /// parent), a spawned `session_loop` task, and the `sessions` map entry.
    /// Returns `target`'s live `children` (reconstructed by
    /// [`Session::replay`]) so a caller can keep cascading over the sub-tree
    /// (#415, see [`resume`][Self::resume]); `None` on a replay failure, after
    /// emitting a supervisor `Error` for `target`.
    ///
    /// `records` is the whole root log (children fold into their root's file,
    /// [ADR-0020](../../docs/adr/archive/0020-event-sourced-session-persistence.md)), and
    /// [`Session::replay`] scopes its fold to `target`'s own records regardless of
    /// which session in the tree `target` names (#275).
    fn spawn_resumed(
        &mut self,
        target: &SessionId,
        records: &[(Option<InMsg>, OutEvent)],
    ) -> Option<Vec<SessionId>> {
        // Replay *before* registering the session. A failed replay used to still
        // insert the sender while its task returned early, leaving a dead id that
        // showed in `ListSessions` and silently swallowed every routed `Prompt`
        // (issue #105). Register only on success; on failure surface an `Error`
        // and leave the id unclaimed.
        let mut initial_session = match Session::replay(records, &self.cfg, target) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("Failed to replay session {}: {}", target, e);
                emit_supervisor_error(
                    &self.events,
                    &self.seqs,
                    target,
                    &format!("failed to resume session: {e}"),
                );
                return None;
            }
        };
        let parent = initial_session.parent.clone();
        let mut meta = resume_meta(target, records);
        // The replayed parent folds `ParentChanged` (ADR-0234); the
        // `SessionStarted` `resume_meta` reads names the spawn-time one.
        meta.parent = parent.clone();
        self.session_meta.insert(meta);
        if let Some(p) = parent.as_ref() {
            self.parent_links.insert(target.clone(), Some(p.clone()));
        }
        // The mode it resumes in: its replayed one, unless its nearest
        // ancestor's current mode is stricter (ADR-0246) — an ancestor's
        // `SetMode` while it was hibernated reaches it here. The task applies
        // it at start, and its start-up `ModeChanged` logs the switch.
        let mode = self.resumed_mode(target, &initial_session.mode, parent.clone(), records);
        self.modes.insert(target.clone(), mode.clone());
        // While its old task still tears down, the log can lag the workdir
        // that task last ran in; the cache, written by every validated
        // `SetWorkdir`, is the newer word (ADR-0246).
        if self.retiring.contains_key(target) {
            if let Some(dir) = self.workdirs.get(target) {
                initial_session.workdir = Some(dir.clone());
            }
        }
        // Same for the workdir cache (#764), after re-validating the
        // replayed workdir: a resumed parent's new children inherit it.
        self.revalidate_resumed_workdir(target, &mut initial_session.workdir);
        let children = initial_session.children.clone();
        let (stx, srx) = mpsc::channel::<SessionCmd>(SESSION_CMD_CAPACITY);
        let ev = self.events.clone();
        let cfg2 = self.cfg.clone();
        let sid = target.clone();
        let profile = initial_session.agent.clone();
        let seqs2 = self.seqs.clone();
        let activity2 = self.activity.clone();
        let forks = self.fork_tx.clone();
        // Waits inside the task for an old task still tearing down (ADR-0244),
        // then re-folds these records with that task's teardown tail
        // (ADR-0246).
        let prior = self.retiring.remove(target);
        let kept: Option<Records> = prior.as_ref().map(|_| records.into());
        let task = tokio::spawn(async move {
            session_loop(
                sid,
                srx,
                ev,
                cfg2,
                SessionStart {
                    agent: profile,
                    initial_session: Some(initial_session),
                    parent,
                    // Resume reconstructs `predecessor`/`user`/model from
                    // the log (replay); pass `None` for them so none is
                    // overwritten (session.rs's resumed-takes-precedence
                    // rule).
                    predecessor: None,
                    user: None,
                    initial_mode: mode,
                    spawn_model: None,
                    inherited: None,
                    initial_workdir: None,
                    prior,
                    records: kept,
                },
                seqs2,
                activity2,
                forks,
            )
            .await
        });
        self.sessions.insert(target.clone(), stx);
        self.tasks.insert(target.clone(), task);
        Some(children)
    }
}

/// Whether `records` name `session` anywhere: an event or message of its
/// own, or a start, adoption or succession naming it.
fn names(records: &[(Option<InMsg>, OutEvent)], session: &SessionId) -> bool {
    records.iter().any(|(msg, ev)| {
        msg.as_ref().and_then(InMsg::session) == Some(session)
            || ev.session() == Some(session)
            || match ev {
                OutEvent::SessionStarted {
                    parent,
                    predecessor,
                    ..
                } => parent.as_ref() == Some(session) || predecessor.as_ref() == Some(session),
                OutEvent::ParentChanged { parent, .. } => parent == session,
                _ => false,
            }
    })
}

/// Whether `records` show `session` as a sub-agent whose last lifecycle
/// event is its `SessionEnded`.
fn ended_child(records: &[(Option<InMsg>, OutEvent)], session: &SessionId) -> bool {
    let mut ended = false;
    for (_, ev) in records {
        match ev {
            OutEvent::SessionStarted { session: s, .. }
            | OutEvent::SessionHibernated { session: s, .. }
                if s == session =>
            {
                ended = false
            }
            OutEvent::SessionEnded { session: s, .. } if s == session => ended = true,
            _ => {}
        }
    }
    ended && logged_parent(records, session).is_some()
}
