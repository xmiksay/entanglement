//! Records of sessions whose root the tap does not know yet (a lazy root's
//! first prompt, a message queued behind a `SessionLoader`, an `Error`/`Done`
//! that beat its session's start), held in arrival order until that root
//! resolves.

use std::collections::{HashMap, VecDeque};

use entanglement_core::SessionId;

use crate::session_store::LogRecord;

/// Most records held at once, across every session. Only records of ids
/// nothing has started yet are held — under a slow loader, or addressed to
/// ids no session ever answers — so past this the oldest is dropped (with a
/// warning, and counted for its session's `Gap`) rather than letting such ids
/// grow the tap without bound.
pub(super) const HELD_CAP: usize = 1024;

/// One session's held records and how many of its older ones were dropped.
#[derive(Default)]
pub(super) struct Queue {
    pub(super) records: VecDeque<LogRecord>,
    /// Dropped past [`HELD_CAP`], all older than `records`: the tap writes a
    /// `Gap` for them ahead of `records` (#723).
    pub(super) dropped: u64,
}

#[derive(Default)]
pub(super) struct Held {
    /// A session whose every record was dropped keeps a count-only entry, so
    /// its `Gap` is still written once its root resolves.
    by_session: HashMap<SessionId, Queue>,
    /// One entry per held record, oldest first, naming its session.
    order: VecDeque<SessionId>,
}

impl Held {
    /// Whether `session` has records held (or dropped): a later one must
    /// queue behind them, not overtake them.
    pub(super) fn holds(&self, session: &SessionId) -> bool {
        self.by_session.contains_key(session)
    }

    pub(super) fn push(&mut self, session: SessionId, record: LogRecord) {
        if self.order.len() >= HELD_CAP {
            self.drop_oldest();
        }
        self.order.push_back(session.clone());
        self.by_session
            .entry(session)
            .or_default()
            .records
            .push_back(record);
    }

    /// Take `session`'s held records (oldest first) and its drop count.
    pub(super) fn take(&mut self, session: &SessionId) -> Queue {
        let Some(queue) = self.by_session.remove(session) else {
            return Queue::default();
        };
        if !queue.records.is_empty() {
            self.order.retain(|s| s != session);
        }
        queue
    }

    /// Every session with records held (or dropped).
    pub(super) fn sessions(&self) -> Vec<SessionId> {
        self.by_session.keys().cloned().collect()
    }

    /// Everything still held, per session.
    pub(super) fn drain(self) -> impl Iterator<Item = (SessionId, Queue)> {
        self.by_session.into_iter()
    }

    fn drop_oldest(&mut self) {
        let Some(session) = self.order.pop_front() else {
            return;
        };
        if let Some(queue) = self.by_session.get_mut(&session) {
            queue.records.pop_front();
            queue.dropped = queue.dropped.saturating_add(1);
        }
        tracing::warn!(
            %session,
            "persistence: over {HELD_CAP} records held for sessions with no known root; \
             dropped the oldest"
        );
        // Count-only entries are what an id spraying unanswered messages
        // leaves; at most `HELD_CAP` entries still hold records, so this
        // bounds the map at twice that.
        if self.by_session.len() > 2 * HELD_CAP {
            self.by_session.retain(|_, q| !q.records.is_empty());
            tracing::warn!(
                "persistence: forgot the drop counts of sessions with no record held \
                 and no known root"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_store::LogPayload;
    use entanglement_core::InMsg;

    fn prompt(session: &str, text: &str) -> LogRecord {
        let id = SessionId::new(session);
        LogRecord::new(id.clone(), LogPayload::In(InMsg::prompt(id, text)))
    }

    fn text(record: &LogRecord) -> String {
        match &record.payload {
            LogPayload::In(InMsg::Prompt { content, .. }) => {
                entanglement_core::content_text(content)
            }
            other => panic!("not a prompt: {other:?}"),
        }
    }

    #[test]
    fn records_come_back_in_arrival_order_per_session() {
        let mut held = Held::default();
        held.push(SessionId::new("a"), prompt("a", "1"));
        held.push(SessionId::new("b"), prompt("b", "x"));
        held.push(SessionId::new("a"), prompt("a", "2"));
        assert!(held.holds(&SessionId::new("a")));
        let a = held.take(&SessionId::new("a"));
        let a: Vec<String> = a.records.iter().map(text).collect();
        assert_eq!(a, ["1", "2"]);
        assert!(!held.holds(&SessionId::new("a")));
        assert!(held.take(&SessionId::new("a")).records.is_empty());
        assert_eq!(held.sessions(), [SessionId::new("b")]);
    }

    #[test]
    fn past_the_cap_the_oldest_record_is_dropped_and_counted() {
        let mut held = Held::default();
        held.push(SessionId::new("old"), prompt("old", "first"));
        for i in 0..=HELD_CAP {
            held.push(SessionId::new("noise"), prompt("noise", &i.to_string()));
        }
        // `old` lost its only record but keeps the count for its `Gap`.
        assert!(held.holds(&SessionId::new("old")));
        let old = held.take(&SessionId::new("old"));
        assert!(old.records.is_empty());
        assert_eq!(old.dropped, 1);
        let noise = held.take(&SessionId::new("noise"));
        assert_eq!(noise.records.len(), HELD_CAP);
        assert_eq!(noise.dropped, 1);
        assert_eq!(text(&noise.records[0]), "1");
    }
}
