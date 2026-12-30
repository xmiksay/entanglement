//! Which `SessionStarted`s a pending `InMsg::Resume` will cause, so the
//! lifecycle tracker can report `source: resume` for exactly those (#734).
//!
//! Core fans a `Resume` out only once it is admitted and its target replayed
//! (#1025), so every marked target starts; an `Error` is never a refusal
//! signal here — a refused duplicate's "already-live" `Error` or a resumed
//! session's stale-workdir `Error` names an id whose start is still coming
//! (#791). Tracked per `Resume`, not per id, so each start spends the oldest.

use std::collections::{HashMap, HashSet};

use entanglement_core::{InMsg, OutEvent, SessionId};

/// One `Resume` still waiting on its starts: every id it will re-announce
/// (the target included) that has not started yet.
#[derive(Debug)]
struct Pending {
    ids: HashSet<SessionId>,
}

/// Backstop on pending resumes: a mark only clears on its start, the session
/// ending, or a lag, so a start core never emits (a cascade child core skips
/// silently, or whose replay failed — its `Error` reads like a stale-workdir
/// one, so it is not told apart) could otherwise pin an entry forever.
const MAX_PENDING: usize = 64;

/// Pending resumes in arrival order.
#[derive(Debug, Default)]
pub(super) struct ResumeMarks(Vec<Pending>);

impl ResumeMarks {
    /// Note a `Resume` frame (anything else is ignored).
    ///
    /// Mirrors core's cascade rule (`supervisor/resume.rs`): only the target
    /// and the sessions of *its* spawn sub-tree still live as of the log's
    /// end — a `SessionStarted` with no later `SessionEnded`/
    /// `SessionHibernated` — are re-announced, so only those are marked.
    /// Marking the rest (the root's other branches, when a non-root target
    /// replays the root's whole log) would leak them until they end.
    ///
    /// A child already `is_live` is skipped too: core's cascade skips a live
    /// id without any event, so its mark would never clear. Core also skips
    /// a child whose hibernated task is still tearing down (ADR-0244 §4),
    /// which this side can't see: such a child reads not-live here, gets a
    /// mark, and the mark stays until its session ends or `MAX_PENDING`
    /// pushes it out. Accepted: bounded, and a stale mark only labels a later
    /// start of that id `source: resume`.
    pub(super) fn observe(&mut self, msg: &InMsg, is_live: impl Fn(&SessionId) -> bool) {
        let InMsg::Resume {
            session, records, ..
        } = msg
        else {
            return;
        };
        let mut live: Vec<&SessionId> = Vec::new();
        let mut parents: HashMap<&SessionId, &SessionId> = HashMap::new();
        for (_, ev) in records.iter() {
            match ev {
                OutEvent::SessionStarted {
                    session, parent, ..
                } => {
                    live.push(session);
                    if let Some(p) = parent {
                        parents.insert(session, p);
                    }
                }
                OutEvent::SessionEnded { session, .. }
                | OutEvent::SessionHibernated { session, .. } => live.retain(|s| *s != session),
                _ => {}
            }
        }
        let mut ids: HashSet<SessionId> = live
            .into_iter()
            .filter(|id| descends_from(id, session, &parents) && !is_live(id))
            .cloned()
            .collect();
        ids.insert(session.clone());
        if self.0.len() >= MAX_PENDING {
            tracing::warn!("lifecycle hook tracker: too many pending resumes, dropping the oldest");
            self.0.remove(0);
        }
        self.0.push(Pending { ids });
    }

    /// `session` started: was it a resume? Spends the *oldest* pending mark —
    /// core handles `Resume`s in order, so that is the one this start answers.
    pub(super) fn take(&mut self, session: &SessionId) -> bool {
        let Some(i) = self.0.iter().position(|r| r.ids.contains(session)) else {
            return false;
        };
        self.remove_id(i, session);
        true
    }

    /// `session` left memory: no pending resume can still start it.
    pub(super) fn forget(&mut self, session: &SessionId) {
        for r in &mut self.0 {
            r.ids.remove(session);
        }
        self.0.retain(|r| !r.ids.is_empty());
    }

    /// Every id some pending resume still marks.
    #[cfg(test)]
    pub(super) fn marked(&self) -> HashSet<&str> {
        self.0
            .iter()
            .flat_map(|r| r.ids.iter().map(|s| s.0.as_str()))
            .collect()
    }

    fn remove_id(&mut self, i: usize, session: &SessionId) {
        self.0[i].ids.remove(session);
        if self.0[i].ids.is_empty() {
            self.0.remove(i);
        }
    }
}

/// Whether `id` is `ancestor` or in its spawn sub-tree, per the log's parent
/// links. Bounded by the link count, so a malformed cyclic log can't spin.
fn descends_from(
    id: &SessionId,
    ancestor: &SessionId,
    parents: &HashMap<&SessionId, &SessionId>,
) -> bool {
    let mut cur = id;
    for _ in 0..=parents.len() {
        if cur == ancestor {
            return true;
        }
        match parents.get(cur) {
            Some(p) => cur = p,
            None => return false,
        }
    }
    false
}
