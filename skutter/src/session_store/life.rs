//! What this process knows about one conversation's sessions across its
//! writer's close and reopen (#1106 review): which are live, which session
//! files it wrote, and which roots compacted into a successor not yet
//! started.
//!
//! It lives in the shared [`Conversations`](super::store::Conversations),
//! handed to the writer while one is open and taken back when it closes, so
//! a writer a late record reopens knows the conversation is idle (and closes
//! again), and a `Gap` after a reopen still fans out to every file this
//! process wrote.

use std::collections::HashSet;

use entanglement_core::{OutEvent, SessionId};
use entanglement_runtime::session_store::{LogPayload, LogRecord};

#[derive(Debug, Default)]
pub struct Life {
    /// Sessions started and not yet ended or hibernated.
    pub live: HashSet<SessionId>,
    /// Session files this process appended to — where a `Gap` fans out.
    pub touched: HashSet<SessionId>,
    /// Sessions that logged `Compacted` and whose successor has not started
    /// yet. The engine ends the source before its successor starts; closing
    /// in between would let another skutter take the lock and resume (branch)
    /// or delete the lineage mid-fork. Should the successor never start (the
    /// engine went away mid-fork) the writer stays open until the sink drops.
    pub compacting: HashSet<SessionId>,
}

impl Life {
    /// Fold one appended record.
    pub fn observe(&mut self, record: &LogRecord) {
        let LogPayload::Out(ev) = &record.payload else {
            return;
        };
        match ev {
            OutEvent::SessionStarted {
                session,
                predecessor,
                ..
            } => {
                self.live.insert(session.clone());
                if let Some(p) = predecessor {
                    self.compacting.remove(p);
                }
            }
            OutEvent::SessionEnded { session, .. }
            | OutEvent::SessionHibernated { session, .. } => {
                self.live.remove(session);
            }
            OutEvent::Compacted { session, .. } => {
                self.compacting.insert(session.clone());
            }
            _ => {}
        }
    }

    /// Nothing live writes here and no fork is under way: the writer closes.
    pub fn idle(&self) -> bool {
        self.live.is_empty() && self.compacting.is_empty()
    }
}
