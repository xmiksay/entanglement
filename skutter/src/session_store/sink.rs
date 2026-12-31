//! The store's write path (#1106): what the file sink does with each record
//! the persistence tap hands it — place its session in a conversation
//! ([`super::locate`]), hold it until its session starts if that is not
//! known yet, and append it through the conversation's [`ConvWriter`].
//!
//! The tap's `root` argument is only a fallback here: the tap routes a moved
//! sub-agent to the root it started under and a successor to itself, while a
//! conversation follows the session's own start. The tap's `Adopted` pointers
//! are dropped — a moved sub-agent's history and its move both live in its
//! own file, in the one conversation.
//!
//! A writer lives while its conversation has a live session or a compaction
//! waiting for its successor's start ([`super::life`]): any append that
//! leaves it with neither closes it (`closed` mark, `.dirty` removed, lock
//! released) — the one ending the last session, and a late record (a frame
//! for an ended session, a retried gap) that reopened it. The next record
//! reopens it — refused if the conversation was deleted or pruned
//! meanwhile, never re-created.

use anyhow::Result;
use entanglement_core::{OutEvent, SessionId};

use super::layout::Layout;
use super::locate::{Held, Start};
use super::store::Conversations;
use super::writer::ConvWriter;
use super::{LogPayload, LogRecord, SessionStore};

/// What one [`SessionStore::sink_append`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SinkWrite {
    /// The conversation written to; `None` when the record was held or
    /// dropped.
    pub conv: Option<SessionId>,
    /// This call opened (locked) the conversation's writer.
    pub opened: bool,
}

impl SessionStore {
    /// Append `record` the way the file sink does, then close the writer if
    /// this call opened it — so a caller that only seeds a log (a test, a
    /// tool) never keeps the conversation locked.
    pub fn append(&self, root: &SessionId, record: &LogRecord) -> Result<()> {
        let write = self.sink_append(root, record)?;
        if let (Some(conv), true) = (&write.conv, write.opened) {
            self.close_writers([conv]);
        }
        Ok(())
    }

    /// The file sink's append: see the module doc. A lock conflict (the
    /// conversation is open in another skutter) is an error like any write
    /// failure, so the tap's degraded path reports it.
    pub fn sink_append(&self, tap_root: &SessionId, record: &LogRecord) -> Result<SinkWrite> {
        if matches!(record.payload, LogPayload::Adopted { .. }) {
            return Ok(SinkWrite::default());
        }
        let layout = self.require_layout()?;
        let mut convs = self.conversations();
        match &record.payload {
            LogPayload::Gap { dropped } => gap(&mut convs, &layout, tap_root, record, *dropped),
            LogPayload::Out(OutEvent::SessionStarted {
                session,
                parent,
                predecessor,
                root,
                ..
            }) => {
                let start = Start {
                    session,
                    parent: parent.as_ref(),
                    predecessor: predecessor.as_ref(),
                    root: *root,
                };
                started(&mut convs, &layout, &start, tap_root, record)
            }
            _ => row(&mut convs, &layout, tap_root, record),
        }
    }

    /// Close this process's writers of `convs` (a clean close: `closed`
    /// high-water mark, `.dirty` removed). A conversation without an open
    /// writer is skipped.
    pub fn close_writers<'a>(&self, convs: impl IntoIterator<Item = &'a SessionId>) {
        let closed: Vec<_> = {
            let mut state = self.conversations();
            convs
                .into_iter()
                .filter_map(|c| state.take_writer(c))
                .collect()
        };
        // Dropped outside the guard: a close writes the journal.
        drop(closed);
    }

    /// Discard every row still held for a session that never started, with
    /// a warning — at sink shutdown.
    pub fn discard_held(&self) {
        let held = self.conversations().locator.drain_held();
        for (session, held) in held {
            tracing::warn!(
                %session,
                held = held.records.len(),
                dropped = held.dropped,
                "persistence: dropping records of a session that never started"
            );
        }
    }
}

/// The tap's `Gap` for `tap_root`: fanned out to every session file this
/// process wrote in the root's conversation.
fn gap(
    convs: &mut Conversations,
    layout: &Layout,
    tap_root: &SessionId,
    record: &LogRecord,
    dropped: u64,
) -> Result<SinkWrite> {
    let conv = match convs.locator.resolve(layout, &record.session)? {
        Some(conv) => conv,
        None => match convs.locator.resolve(layout, tap_root)? {
            Some(conv) => conv,
            None => {
                tracing::warn!(
                    session = %record.session,
                    "persistence: a gap of {dropped} record(s) for a session no conversation \
                     knows; nothing to mark"
                );
                return Ok(SinkWrite::default());
            }
        },
    };
    let (writer, opened) = convs.writer(layout, &conv, false)?;
    let written = writer.append_gap(&record.session, dropped);
    // Also after a failure: a tap retrying the gap after the last end must
    // not keep the conversation locked.
    convs.release_if_idle(&conv);
    written?;
    Ok(SinkWrite {
        conv: Some(conv),
        opened,
    })
}

/// A `SessionStarted`: place the session, then write what was held for it
/// (a `Gap` for rows dropped past the cap first — they were the oldest),
/// then the start itself.
fn started(
    convs: &mut Conversations,
    layout: &Layout,
    start: &Start<'_>,
    tap_root: &SessionId,
    record: &LogRecord,
) -> Result<SinkWrite> {
    let placement = convs.locator.place(layout, start, tap_root)?;
    if let Some(warning) = &placement.warning {
        tracing::warn!("persistence: {warning}");
    }
    let session = start.session;
    let conv = placement.conv;
    // The writer before the held rows: a refused open (locked elsewhere)
    // must not lose them.
    let opened = convs.writer(layout, &conv, placement.new)?.1;
    let held = convs.locator.take_held(session);
    let writer = convs
        .writers
        .get_mut(&conv)
        .expect("invariant: opened above");
    let written = write_started(writer, session, &held, record);
    convs.release_if_idle(&conv);
    written?;
    Ok(SinkWrite {
        conv: Some(conv),
        opened,
    })
}

/// The rows held for `session` (after a `Gap` for those dropped past the
/// cap — they were the oldest), then its start.
fn write_started(
    writer: &mut ConvWriter,
    session: &SessionId,
    held: &Held,
    record: &LogRecord,
) -> Result<()> {
    if held.dropped > 0 {
        let gap = LogRecord::new(
            session.clone(),
            LogPayload::Gap {
                dropped: held.dropped,
            },
        );
        writer.append(session, &gap)?;
    }
    for held in &held.records {
        writer.append(session, held)?;
    }
    writer.append(session, record)?;
    Ok(())
}

/// Any other row: written into its session's conversation when known —
/// else the tap root's, which the tap only names once it knows the session
/// belongs under it — else held until the session's start.
fn row(
    convs: &mut Conversations,
    layout: &Layout,
    tap_root: &SessionId,
    record: &LogRecord,
) -> Result<SinkWrite> {
    let session = &record.session;
    if !convs.locator.holds(session) {
        let conv = match convs.locator.resolve(layout, session)? {
            Some(conv) => Some(conv),
            None if tap_root != session => convs.locator.resolve(layout, tap_root)?,
            None => None,
        };
        // The tap-root fallback must agree with where the session's start
        // goes (rule 2: a sub-agent joins its parent's conversation): were
        // they to differ, the session's file would be split across two
        // directories, and every lookup by id (`find_on_disk`) would read
        // only the first.
        if let Some(conv) = conv {
            let (writer, opened) = convs.writer(layout, &conv, false)?;
            let written = writer.append(session, record);
            convs.release_if_idle(&conv);
            written?;
            return Ok(SinkWrite {
                conv: Some(conv),
                opened,
            });
        }
    }
    if let Some(lost) = convs.locator.hold(session, record.clone()) {
        tracing::warn!(
            session = %lost,
            "persistence: held records past the cap; the oldest is dropped and marked as a gap"
        );
    }
    Ok(SinkWrite::default())
}

#[cfg(test)]
#[path = "sink_flow_tests.rs"]
mod flow_tests;
#[cfg(test)]
#[path = "sink_life_tests.rs"]
mod life_tests;
#[cfg(test)]
#[path = "sink_tests.rs"]
mod tests;
