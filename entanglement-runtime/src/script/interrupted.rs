//! A foreground script a hibernate or a process restart cut off (#1019):
//! its `script` call is still pending in the log, so a resume re-offers it
//! — and running it again from the start would repeat every side effect it
//! had already had. Such a call is answered with an error instead
//! ([`INTERRUPTED`]), so the log ends it like any call and replay matches.
//!
//! Two ways the executor learns a call was started:
//! - in process: the run was dropped because its session was hibernated
//!   (a card it waited on was unwound) — [`Interrupted::mark`];
//! - from the log a `Resume` replays (a restart, or an explicit resume
//!   after a hibernate): a pending `script` call with a nested card
//!   (`{id}:script:{tool}`) logged after it — [`Interrupted::learn`]. A
//!   nested card with no `ApprovalResolved` is ended `Stopped` then too.
//!
//! A call cut before any nested card (still on its launch card, or in an
//! allowed call when the process died) leaves no such mark in the log and
//! is re-offered as any parked `ToolExec` is (at-least-once). A session an
//! embedder resumes through a lazy `SessionLoader` is covered too: core fans
//! the loaded log out as a `Resume` once admitted, before the session
//! starts (#1025).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use entanglement_core::session::log_root;
use entanglement_core::{ApprovalOutcome, Holly, InMsg, OutEvent, SessionId};

use crate::tool_names::SCRIPT_TOOL;

/// The error result an interrupted `script` call gets.
pub(crate) const INTERRUPTED: &str = "script error: the script was interrupted — its session \
     was hibernated or the process restarted while it ran — and is not run again; side effects \
     from before the interruption (writes, commands) may already have happened, so check them \
     before running it again";

type Key = (SessionId, String);

/// The interrupted `script` calls, each with the nested cards still to end.
#[derive(Clone, Default)]
pub(crate) struct Interrupted {
    calls: Arc<Mutex<HashMap<Key, Vec<String>>>>,
}

impl Interrupted {
    /// A run of `request_id` dropped as its session went down.
    pub(crate) fn mark(&self, session: &SessionId, request_id: &str) {
        self.lock()
            .entry((session.clone(), request_id.to_string()))
            .or_default();
    }

    /// Every started, still-pending `script` call `records` show. A copy
    /// (`copy_into`, `Holly::resume_copy`) replays the log root's calls — the
    /// whole log's, for a bare one — as its own, so they are keyed under the
    /// copy's id (#1025).
    pub(crate) fn learn(
        &self,
        records: &[(Option<InMsg>, OutEvent)],
        copy_into: Option<&SessionId>,
    ) {
        let mut started = scan(records.iter().map(|(_, ev)| ev));
        if let Some(copy) = copy_into {
            let source = log_root(records);
            started = started
                .into_iter()
                .filter(|((s, _), _)| source.is_none_or(|root| root == s))
                .map(|((_, rid), cards)| ((copy.clone(), rid), cards))
                .collect();
        }
        let mut calls = self.lock();
        for (key, cards) in started {
            let known = calls.entry(key).or_default();
            for card in cards {
                if !known.contains(&card) {
                    known.push(card);
                }
            }
        }
    }

    /// Answer `request_id` if it was interrupted: end its dangling nested
    /// cards on the wire and return `true` — the caller replies
    /// [`INTERRUPTED`] instead of running it.
    pub(crate) fn take(&self, holly: &Holly, session: &SessionId, request_id: &str) -> bool {
        let key = (session.clone(), request_id.to_string());
        let Some(cards) = self.lock().remove(&key) else {
            return false;
        };
        for card in cards {
            holly.emit_for_session(session, |seq| OutEvent::ApprovalResolved {
                session: session.clone(),
                seq,
                request_id: card,
                outcome: ApprovalOutcome::Stopped,
            });
        }
        true
    }

    /// A closed session's calls are never re-offered.
    pub(crate) fn forget_session(&self, session: &SessionId) {
        self.lock().retain(|(s, _), _| s != session);
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<Key, Vec<String>>> {
        self.calls
            .lock()
            .expect("interrupted-scripts mutex poisoned")
    }
}

/// A pending `script` call while the log is folded: whether it started
/// (a nested card was logged), and its cards no `ApprovalResolved` ended.
#[derive(Default)]
struct Pending {
    started: bool,
    cards: Vec<String>,
}

/// The `script` calls `events` leave pending after one of them started,
/// with their unresolved nested cards.
fn scan<'a>(events: impl Iterator<Item = &'a OutEvent>) -> HashMap<Key, Vec<String>> {
    let mut pending: HashMap<Key, Pending> = HashMap::new();
    for ev in events {
        match ev {
            // A re-offer logs the call again: what it already showed stays.
            OutEvent::ToolExec {
                session,
                request_id,
                tool,
                ..
            } if tool == SCRIPT_TOOL => {
                pending
                    .entry((session.clone(), request_id.clone()))
                    .or_default();
            }
            OutEvent::ToolOutput {
                session,
                request_id,
                ..
            } => {
                pending.remove(&(session.clone(), request_id.clone()));
            }
            OutEvent::ToolRequest {
                session,
                request_id,
                ..
            } => {
                let Some((call, _)) = request_id.split_once(":script:") else {
                    continue;
                };
                if let Some(p) = pending.get_mut(&(session.clone(), call.to_string())) {
                    p.started = true;
                    p.cards.push(request_id.clone());
                }
            }
            OutEvent::ApprovalResolved {
                session,
                request_id,
                ..
            } => {
                if let Some((call, _)) = request_id.split_once(":script:") {
                    if let Some(p) = pending.get_mut(&(session.clone(), call.to_string())) {
                        p.cards.retain(|c| c != request_id);
                    }
                }
            }
            // A cancelled turn drops its pending calls with no
            // `ToolOutput` — what core's own replay folds a `Done` as (a
            // resume's `Idle` is no such end).
            OutEvent::Status {
                session,
                state: entanglement_core::AgentState::Done,
            } => pending.retain(|(s, _), _| s != session),
            _ => {}
        }
    }
    pending
        .into_iter()
        .filter(|(_, p)| p.started)
        .map(|(key, p)| (key, p.cards))
        .collect()
}

#[cfg(test)]
#[path = "interrupted_tests.rs"]
mod tests;
