//! The persistence tap's routing state: which root each record goes to, and
//! what waits for a root to resolve. Driven one message/event at a time by
//! the subscriber loop in the parent module.

use std::collections::HashMap;

use entanglement_core::{InMsg, OutEvent, SessionId};

use super::gap_writer::GapWriter;
use super::held::Held;
use super::roots::{self, Roots};
use crate::session_store::{LogPayload, LogRecord};

#[derive(Default)]
pub(super) struct Tap {
    /// session id → its root session id.
    pub(super) roots: Roots,
    /// Records of a session whose root is not known yet.
    held: Held,
    /// child session id → its spawn-initiating prompt text, cached from
    /// `InMsg::Spawn` until the child's `SessionStarted` resolves its root
    /// (#421); consumed (removed) the moment it's synthesized into a record.
    pending_spawn_prompts: HashMap<SessionId, String>,
    /// new parent → (moved session, its history's root) adoption pointers
    /// waiting for that parent's `SessionStarted` to resolve the root they
    /// go into: core announces the move before the successor's own start.
    pending_adoptions: HashMap<SessionId, Vec<(SessionId, SessionId)>>,
}

impl Tap {
    pub(super) fn on_in(&mut self, writer: &mut GapWriter, msg: InMsg) {
        // A `Spawn`'s prompt is cached, not appended directly — `roots`
        // can't resolve the child until its `SessionStarted` arrives.
        if let InMsg::Spawn {
            session: child,
            prompt,
            ..
        } = &msg
        {
            // An empty prompt queues no turn (a fork #786,
            // `heads::start_fresh` #752): logging it would replay a blank
            // user message the live session never had, and shift
            // `/rewind`'s numbering.
            if !prompt.is_empty() {
                self.pending_spawn_prompts
                    .insert(child.clone(), prompt.clone());
            }
            return;
        }
        // Resume is not logged (recursion/bloat), only learned from: the
        // roots of the sessions it revives (#1025). A copy into a fresh id
        // revives none of the log's own sessions.
        if let InMsg::Resume { records, copy, .. } = &msg {
            if !*copy {
                roots::seed(&mut self.roots, records);
                self.flush_rooted(writer);
            }
            return;
        }
        // The supervisor-global ListSessions carries no durable state (#160).
        if matches!(msg, InMsg::ListSessions { .. }) {
            return;
        }
        let Some(session_id) = msg.session().cloned() else {
            return;
        };
        let record = LogRecord::new(session_id.clone(), LogPayload::In(msg));
        // Behind any record still held for it, never ahead.
        match self.roots.get(&session_id) {
            Some(root) if !self.held.holds(&session_id) => {
                writer.append(root, &record, "inbound message")
            }
            _ => self.held.push(session_id, record),
        }
    }

    /// Whether a write of `session`'s waits for a root to start: records
    /// held for its own root, its spawn prompt (until its start), or an
    /// adoption pointer into it or for it (until the adopting parent's).
    pub(super) fn defers(&self, session: &SessionId) -> bool {
        self.held.holds(session)
            || self.pending_spawn_prompts.contains_key(session)
            || self.pending_adoptions.iter().any(|(parent, moves)| {
                parent == session || moves.iter().any(|(moved, _)| moved == session)
            })
    }

    /// Write the held records of every session whose root is now known,
    /// each session's in arrival order.
    fn flush_rooted(&mut self, writer: &mut GapWriter) {
        for session in self.held.sessions() {
            if let Some(root) = self.roots.get(&session).cloned() {
                self.write_held(writer, &root, &session);
            }
        }
    }

    /// Write what was held for `session` into `root`: a `Gap` for any record
    /// dropped past the cap first — they were all older — then the rest in
    /// arrival order (#723: no loss goes unmarked).
    fn write_held(&mut self, writer: &mut GapWriter, root: &SessionId, session: &SessionId) {
        let queue = self.held.take(session);
        if queue.dropped > 0 {
            writer.gap(root, queue.dropped);
        }
        for record in queue.records {
            writer.append(root, &record, "held record");
        }
    }

    pub(super) fn on_out(&mut self, writer: &mut GapWriter, ev: OutEvent) {
        // A session-less event — a query reply (SessionList, #160) or an
        // engine-global transition — is transient, never persisted. That
        // includes this tap's own `PersistenceDegraded`/`Recovered` (#767),
        // so an outage signal never feeds back into the failing sink.
        let Some(session_id) = ev.session().cloned() else {
            return;
        };
        // Live-only display data (a script's nested calls, ADR-0233) is
        // derived, not history: logging it would only grow the file with
        // records replay ignores.
        if ev.is_live_only() {
            return;
        }
        // An `Error`/`Done` of a session with no known root is held with its
        // messages, in order: it may be a refusal of an id nothing will ever
        // start (a refused or failed load, an unknown id) — logged, it would
        // start a stray root log — or a live lazy root's, whose
        // `SessionStarted` just has not come yet (a `SetWorkdir` refused
        // ahead of it). The start flushes it; `finish` drops what never
        // started.
        if matches!(ev, OutEvent::Error { .. } | OutEvent::Done { .. })
            && !self.roots.contains_key(&session_id)
        {
            let record = LogRecord::new(session_id.clone(), LogPayload::Out(ev));
            self.held.push(session_id, record);
            return;
        }
        // Pointers that waited for this session's root (below), written once
        // its own start is logged.
        let mut adopted_here = Vec::new();
        if let OutEvent::SessionStarted {
            session,
            parent,
            root,
            ..
        } = &ev
        {
            adopted_here = self.pending_adoptions.remove(session).unwrap_or_default();
            // A root already known — seen start, or seeded by a `Resume` —
            // stays: a resumed sub-agent re-announces the parent it was
            // moved under, whose root is not the one its history is in.
            let parents_root = || match (*root, parent) {
                (false, Some(p)) => self.roots.get(p).cloned(),
                _ => None,
            };
            let root_id = self
                .roots
                .get(session)
                .cloned()
                .or_else(parents_root)
                .unwrap_or_else(|| session.clone());
            self.roots.insert(session.clone(), root_id);
        }
        let root = self
            .roots
            .get(&session_id)
            .cloned()
            .unwrap_or_else(|| session_id.clone());
        self.write_held(writer, &root, &session_id);
        let moved_to = match &ev {
            OutEvent::ParentChanged { parent, .. } => Some(parent.clone()),
            _ => None,
        };
        let record = LogRecord::new(session_id.clone(), LogPayload::Out(ev));
        writer.append(&root, &record, "outbound event");
        // The move stays logged with the session's history (above); the
        // adopting root gets a pointer to it.
        if let Some(parent) = moved_to {
            match self.roots.get(&parent).cloned() {
                Some(dst) => adopt(writer, &dst, session_id.clone(), root.clone()),
                None => self
                    .pending_adoptions
                    .entry(parent)
                    .or_default()
                    .push((session_id.clone(), root.clone())),
            }
        }
        // The child's root is now resolvable — synthesize its
        // spawn-initiating prompt right after `SessionStarted` so it pairs
        // (via `pair_records`) with the child's own next event, not
        // `SessionStarted` itself (#421).
        if let Some(prompt) = self.pending_spawn_prompts.remove(&session_id) {
            let synthesized = InMsg::prompt(session_id.clone(), prompt);
            let record = LogRecord::new(session_id, LogPayload::In(synthesized));
            writer.append(&root, &record, "synthesized spawn prompt");
        }
        for (moved, from) in adopted_here {
            adopt(writer, &root, moved, from);
        }
    }

    /// Never resolved: no session of theirs started, so they have no root —
    /// written under their own id they would start a stray log a later
    /// loader may hand back as some session's. Dropped with a warning
    /// (#1094: a crash mid-load loses them just the same).
    pub(super) fn finish(self) {
        for (session, queue) in self.held.drain() {
            tracing::warn!(
                %session,
                held = queue.records.len(),
                dropped = queue.dropped,
                "persistence: dropping records of a session that never started"
            );
        }
    }
}

/// Write an adoption pointer for `moved` (whose history is in root `from`)
/// into root `dst` (ADR-0234) — nothing when both are the same file, where the
/// move is already beside the history.
fn adopt(writer: &mut GapWriter, dst: &SessionId, moved: SessionId, from: SessionId) {
    if dst != &from {
        writer.touch(&from);
        let record = LogRecord::new(moved, LogPayload::Adopted { from });
        writer.append(dst, &record, "adoption pointer");
    }
}

#[cfg(test)]
#[path = "tap_tests.rs"]
mod tests;
