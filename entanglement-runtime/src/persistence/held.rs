//! Inbound records of sessions whose root the tap does not know yet (a lazy
//! root's first prompt, a message queued behind a `SessionLoader`), held in
//! arrival order until that root resolves.

use std::collections::{HashMap, VecDeque};

use entanglement_core::SessionId;

use crate::session_store::LogRecord;

/// Most records held at once, across every session. Only messages for ids
/// nothing has started yet are held — under a slow loader, or addressed to
/// ids no session ever answers — so past this the oldest is dropped (with a
/// warning) rather than letting such ids grow the tap without bound.
pub(super) const HELD_CAP: usize = 1024;

#[derive(Default)]
pub(super) struct Held {
    by_session: HashMap<SessionId, VecDeque<LogRecord>>,
    /// One entry per held record, oldest first, naming its session.
    order: VecDeque<SessionId>,
}

impl Held {
    /// Whether `session` has records held: a later one must queue behind
    /// them, not overtake them.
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
            .push_back(record);
    }

    /// Take `session`'s held records, oldest first.
    pub(super) fn take(&mut self, session: &SessionId) -> Vec<LogRecord> {
        let Some(records) = self.by_session.remove(session) else {
            return Vec::new();
        };
        self.order.retain(|s| s != session);
        records.into()
    }

    /// Every session with records held.
    pub(super) fn sessions(&self) -> Vec<SessionId> {
        self.by_session.keys().cloned().collect()
    }

    /// Everything still held, per session, oldest first.
    pub(super) fn drain(self) -> impl Iterator<Item = (SessionId, VecDeque<LogRecord>)> {
        self.by_session.into_iter()
    }

    fn drop_oldest(&mut self) {
        let Some(session) = self.order.pop_front() else {
            return;
        };
        if let Some(queue) = self.by_session.get_mut(&session) {
            queue.pop_front();
            if queue.is_empty() {
                self.by_session.remove(&session);
            }
        }
        tracing::warn!(
            %session,
            "persistence: over {HELD_CAP} records held for sessions with no known root; \
             dropped the oldest"
        );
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
        let a: Vec<String> = held.take(&SessionId::new("a")).iter().map(text).collect();
        assert_eq!(a, ["1", "2"]);
        assert!(!held.holds(&SessionId::new("a")));
        assert!(held.take(&SessionId::new("a")).is_empty());
        assert_eq!(held.sessions(), [SessionId::new("b")]);
    }

    #[test]
    fn past_the_cap_the_oldest_record_is_dropped() {
        let mut held = Held::default();
        held.push(SessionId::new("old"), prompt("old", "first"));
        for i in 0..HELD_CAP {
            held.push(SessionId::new("noise"), prompt("noise", &i.to_string()));
        }
        assert!(!held.holds(&SessionId::new("old")), "the oldest went first");
        let noise = held.take(&SessionId::new("noise"));
        assert_eq!(noise.len(), HELD_CAP);
        assert_eq!(text(&noise[0]), "0");
    }
}
