//! What a conversation's merged resume stream carries besides the head's
//! lineage: the compacted-away roots before it (#1107) and the sessions that
//! stayed under them. Resume rebuilds neither; a head shows neither.

use std::collections::{HashMap, HashSet};

use entanglement_core::{OutEvent, SessionId};

use super::{LogPayload, LogRecord};

/// Every root a later `SessionStarted` names as its compaction predecessor.
pub fn predecessors(records: &[LogRecord]) -> HashSet<SessionId> {
    records
        .iter()
        .filter_map(|r| match &r.payload {
            LogPayload::Out(OutEvent::SessionStarted {
                predecessor: Some(p),
                ..
            }) => Some(p.clone()),
            _ => None,
        })
        .collect()
}

/// The compacted-away roots of `records` plus every session whose latest
/// parent (its start's, then each `ParentChanged`) leads to one: a
/// sub-agent that ended before the compaction, and what it spawned. A live
/// one moved to the successor (ADR-0234) is not among them.
pub fn compacted_branch(records: &[LogRecord]) -> HashSet<SessionId> {
    let away = predecessors(records);
    if away.is_empty() {
        return away;
    }
    let mut parent: HashMap<&SessionId, Option<&SessionId>> = HashMap::new();
    for record in records {
        match &record.payload {
            LogPayload::Out(OutEvent::SessionStarted {
                session, parent: p, ..
            }) => {
                parent.insert(session, p.as_ref());
            }
            LogPayload::Out(OutEvent::ParentChanged { session, parent: p }) => {
                parent.insert(session, Some(p));
            }
            _ => {}
        }
    }
    let under_away = |session: &SessionId| {
        let mut cur = Some(session);
        // Bounded, so a malformed cyclic log can't spin.
        for _ in 0..=parent.len() {
            match cur {
                Some(s) if away.contains(s) => return true,
                Some(s) => cur = parent.get(s).copied().flatten(),
                None => return false,
            }
        }
        false
    };
    let mut branch: HashSet<SessionId> = parent
        .keys()
        .filter(|s| under_away(s))
        .map(|s| (*s).clone())
        .collect();
    branch.extend(away);
    branch
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_store::test_support::{moved, sid, started};

    #[test]
    fn the_branch_is_the_old_roots_and_what_stayed_under_them() {
        let records = [
            started("p", None, None),
            started("a", Some("p"), None),
            started("a2", Some("a"), None),
            started("k", Some("p"), None),
            started("s", None, Some("p")),
            moved("k", "s"),
            started("j", Some("s"), None),
        ];
        let mut branch: Vec<_> = compacted_branch(&records).into_iter().collect();
        branch.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(branch, [sid("a"), sid("a2"), sid("p")]);
        assert_eq!(predecessors(&records), HashSet::from([sid("p")]));
    }

    #[test]
    fn an_uncompacted_stream_has_no_branch() {
        let records = [started("p", None, None), started("a", Some("p"), None)];
        assert!(compacted_branch(&records).is_empty());
    }
}
