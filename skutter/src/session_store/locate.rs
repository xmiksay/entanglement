//! Which conversation a session's records belong to (#1106), decided at its
//! `SessionStarted` from the start's own `parent`/`predecessor`/`root`:
//!
//! 1. its file already exists in some conversation (a resume) → that one;
//! 2. a sub-agent → its parent's conversation, else the tap root's;
//! 3. a root with a predecessor (a compaction successor) → the predecessor's;
//! 4. a root without one (fresh, fork, copy) → a new conversation named
//!    after it;
//! 5. anything unresolved → a new conversation named after it, with a
//!    warning.
//!
//! Rows that arrive before their session's start and whose conversation is
//! not yet known are held here, capped like the tap's own hold.

use std::collections::{HashMap, VecDeque};

use anyhow::Result;
use entanglement_core::SessionId;
use entanglement_runtime::session_store::LogRecord;

use super::layout::Layout;

/// Most rows held at once across every session — the tap's `HELD_CAP`: past
/// it the oldest is dropped and counted.
pub const HELD_CAP: usize = 1024;

/// The facts of a `SessionStarted` the placement reads.
#[derive(Debug, Clone)]
pub struct Start<'a> {
    pub session: &'a SessionId,
    pub parent: Option<&'a SessionId>,
    pub predecessor: Option<&'a SessionId>,
    pub root: bool,
}

/// Where a started session goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    pub conv: SessionId,
    /// The conversation did not exist before this start.
    pub new: bool,
    /// Set for rule 5: the start named a session nothing knows.
    pub warning: Option<String>,
}

/// Rows held for one session, and how many older ones were dropped.
#[derive(Debug, Default)]
pub struct Held {
    pub records: VecDeque<LogRecord>,
    pub dropped: u64,
}

#[derive(Debug, Default)]
pub struct Locator {
    conv_of: HashMap<SessionId, SessionId>,
    held: HashMap<SessionId, Held>,
    /// One entry per held row, oldest first.
    order: VecDeque<SessionId>,
}

impl Locator {
    /// The conversation `session` is known to belong to in this process.
    pub fn known(&self, session: &SessionId) -> Option<&SessionId> {
        self.conv_of.get(session)
    }

    /// `session`'s conversation from memory, else from disk (its file in
    /// some conversation directory), caching a disk hit.
    pub fn resolve(&mut self, layout: &Layout, session: &SessionId) -> Result<Option<SessionId>> {
        if let Some(conv) = self.conv_of.get(session) {
            return Ok(Some(conv.clone()));
        }
        let found = find_on_disk(layout, session)?;
        if let Some(conv) = &found {
            self.conv_of.insert(session.clone(), conv.clone());
        }
        Ok(found)
    }

    /// Place a started session (rules 1–5) and remember it. `tap_root` is the
    /// tap's spawn-time root, only a fallback for a sub-agent whose parent
    /// nothing knows.
    pub fn place(
        &mut self,
        layout: &Layout,
        start: &Start<'_>,
        tap_root: &SessionId,
    ) -> Result<Placement> {
        let placement = self.decide(layout, start, tap_root)?;
        self.conv_of
            .insert(start.session.clone(), placement.conv.clone());
        Ok(placement)
    }

    fn decide(
        &mut self,
        layout: &Layout,
        start: &Start<'_>,
        tap_root: &SessionId,
    ) -> Result<Placement> {
        let existing = |conv: SessionId| Placement {
            conv,
            new: false,
            warning: None,
        };
        // Rule 1, and a session this process already placed.
        if let Some(conv) = self.resolve(layout, start.session)? {
            return Ok(existing(conv));
        }
        let linked = match (start.root, start.parent, start.predecessor) {
            (false, Some(parent), _) => match self.resolve(layout, parent)? {
                Some(conv) => Some(conv),
                None => self.resolve(layout, tap_root)?,
            },
            (true, _, Some(predecessor)) => self.resolve(layout, predecessor)?,
            (true, _, None) => {
                return Ok(Placement {
                    conv: start.session.clone(),
                    new: true,
                    warning: None,
                })
            }
            (false, None, _) => None,
        };
        Ok(match linked {
            Some(conv) => existing(conv),
            None => Placement {
                conv: start.session.clone(),
                new: true,
                warning: Some(format!(
                    "session {} started under {} that no conversation knows; \
                     it opens a conversation of its own",
                    start.session,
                    start.parent.or(start.predecessor).unwrap_or(tap_root)
                )),
            },
        })
    }

    /// Hold `record` of `session` until its start places it. Past
    /// [`HELD_CAP`] rows the oldest held row (of any session) is dropped and
    /// counted; its session is returned for the caller's warning.
    pub fn hold(&mut self, session: &SessionId, record: LogRecord) -> Option<SessionId> {
        let dropped = (self.order.len() >= HELD_CAP)
            .then(|| self.drop_oldest())
            .flatten();
        self.order.push_back(session.clone());
        self.held
            .entry(session.clone())
            .or_default()
            .records
            .push_back(record);
        dropped
    }

    /// Whether rows of `session` are held: a later row must queue behind
    /// them, not overtake them.
    pub fn holds(&self, session: &SessionId) -> bool {
        self.held.contains_key(session)
    }

    /// Take `session`'s held rows, oldest first, to write now that it is
    /// placed.
    pub fn take_held(&mut self, session: &SessionId) -> Held {
        let Some(held) = self.held.remove(session) else {
            return Held::default();
        };
        if !held.records.is_empty() {
            self.order.retain(|s| s != session);
        }
        held
    }

    /// Everything still held — at shutdown, rows whose session never
    /// started; the caller discards them with a warning.
    pub fn drain_held(&mut self) -> Vec<(SessionId, Held)> {
        self.order.clear();
        self.held.drain().collect()
    }

    fn drop_oldest(&mut self) -> Option<SessionId> {
        let session = self.order.pop_front()?;
        if let Some(held) = self.held.get_mut(&session) {
            held.records.pop_front();
            held.dropped = held.dropped.saturating_add(1);
        }
        // Count-only entries (every row dropped) are what ids that never
        // start leave behind; bound them like the tap does.
        if self.held.len() > 2 * HELD_CAP {
            self.held.retain(|_, h| !h.records.is_empty());
        }
        Some(session)
    }
}

/// The conversation whose directory holds `session`'s file: one stat per
/// conversation directory.
fn find_on_disk(layout: &Layout, session: &SessionId) -> Result<Option<SessionId>> {
    for conv in layout.conversations()? {
        if layout.session_file(&conv, session)?.is_file() {
            return Ok(Some(conv));
        }
    }
    Ok(None)
}

#[cfg(test)]
#[path = "locate_tests.rs"]
mod tests;
