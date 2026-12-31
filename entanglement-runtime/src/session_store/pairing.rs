//! Pairs a root log's raw records into the `(Option<InMsg>, OutEvent)` stream
//! `Holly::resume` folds. Split out of `session_store.rs` (400-line cap).

use std::collections::{HashMap, VecDeque};

use entanglement_core::{InMsg, OutEvent, SessionId};

use super::{LogPayload, LogRecord};

/// Pairs each `Out` record with an earlier `In` record **of the same
/// session** (`LogRecord::session`), in order.
///
/// The tap drains inbound first, so an `In` lands ahead of the events the
/// engine emits after seeing it — but several can land ahead of one event: a
/// `Prompt` sent while a tool batch is parked, then the executor's
/// `ToolResult`. The messages replay folds (`Prompt`, `Stop`) therefore queue
/// first in, first out, one per following `Out`; any other `In` carries no
/// state to restore, and letting it overwrite a queued prompt used to drop that
/// prompt from the resumed history. `In` records with no following `Out` of
/// their session are dropped.
///
/// WHY one queue per session (#1025): a root log interleaves its whole spawn
/// tree (ADR-0020), and the sessions answer their inbound in no common order.
/// One shared queue let a root's prompt be claimed by a sub-agent's event and
/// the sub-agent's own prompt slip behind the reply it caused — so a
/// sub-agent resumed by its own id replayed its reply before its prompt.
/// Keyed per session, every session pairs exactly as its own log would.
pub fn pair_records(records: &[LogRecord]) -> Vec<(Option<InMsg>, OutEvent)> {
    let mut queued: HashMap<&SessionId, VecDeque<InMsg>> = HashMap::new();
    let mut paired = Vec::new();
    for record in records {
        match &record.payload {
            LogPayload::In(msg @ (InMsg::Prompt { .. } | InMsg::Stop { .. })) => {
                queued
                    .entry(&record.session)
                    .or_default()
                    .push_back(msg.clone());
            }
            LogPayload::In(_) => {}
            LogPayload::Out(event) => {
                let inbound = queued
                    .get_mut(&record.session)
                    .and_then(VecDeque::pop_front);
                paired.push((inbound, event.clone()));
            }
            // A gap tombstone carries no state to restore. Resume paths call
            // `integrity_gap` and refuse before reaching here; this arm only
            // keeps pairing total-ordered if a caller pairs a gapped log anyway.
            LogPayload::Gap { .. } => {}
            // A retired frame (#720) is no hole and is never paired itself, but
            // what it caused still replays: a 0.6.0 `set_agent`'s own
            // `AgentChanged` reply is an ordinary `Out` record, folded
            // last-write-wins, so the session resumes under the last agent it
            // switched to (when that agent is still in the catalog).
            LogPayload::Retired { .. } => {}
            // A pointer to another root's records (ADR-0234), resolved by
            // the embedder's loader before pairing; nothing of its own to
            // replay.
            LogPayload::Adopted { .. } => {}
        }
    }
    paired
}
