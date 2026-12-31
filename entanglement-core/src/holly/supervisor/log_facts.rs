//! What a `Resume`'s refusal checks read from its log, gathered in one pass
//! (#1025): the checks share one walk instead of one each. An admitted resume
//! still walks the log again — the replay of every revived session, its
//! metadata and starting mode.

use crate::protocol::{InMsg, OutEvent, SessionId};
use crate::session::ModeFacts;

/// The facts about one target id a replayed log holds.
#[derive(Debug, Default, PartialEq)]
pub(super) struct LogFacts {
    /// The log starts the target (a `SessionStarted` for it).
    pub(super) starts_target: bool,
    /// The log starts anyone at all (else it is a bare single-session log).
    pub(super) starts_any: bool,
    /// The log names the target anywhere: an event or message of its own,
    /// or a start, adoption or succession naming it.
    pub(super) names_target: bool,
    /// The target's last lifecycle event is its `SessionEnded`.
    ended: bool,
    /// The target's parent as logged last (its start, or a later move).
    parent: Option<SessionId>,
    /// The log's root ([`crate::session::log_root`]): what a copy rebuilds.
    pub(super) root: Option<SessionId>,
    /// Which sessions' mode records the log lost (#1027).
    pub(super) modes: ModeFacts,
}

impl LogFacts {
    /// Scan `records` for `target`, handing every compaction lineage
    /// (source, successor) to `lineage` on the way.
    pub(super) fn scan(
        records: &[(Option<InMsg>, OutEvent)],
        target: &SessionId,
        mut lineage: impl FnMut(&SessionId, &SessionId),
    ) -> Self {
        let mut facts = Self::default();
        for (msg, ev) in records {
            facts.modes.observe(ev);
            facts.names_target |= msg.as_ref().and_then(InMsg::session) == Some(target)
                || ev.session() == Some(target);
            match ev {
                OutEvent::SessionStarted {
                    session,
                    parent,
                    predecessor,
                    root,
                    ..
                } => {
                    facts.starts_any = true;
                    if facts.root.is_none() && (*root || parent.is_none()) {
                        facts.root = Some(session.clone());
                    }
                    if let Some(source) = predecessor {
                        lineage(source, session);
                    }
                    facts.names_target |=
                        parent.as_ref() == Some(target) || predecessor.as_ref() == Some(target);
                    if session == target {
                        facts.starts_target = true;
                        facts.ended = false;
                        facts.parent = parent.clone();
                    }
                }
                OutEvent::ParentChanged { session, parent } => {
                    facts.names_target |= parent == target;
                    if session == target {
                        facts.parent = Some(parent.clone());
                    }
                }
                OutEvent::SessionHibernated { session, .. } if session == target => {
                    facts.ended = false;
                }
                OutEvent::SessionEnded { session, .. } if session == target => facts.ended = true,
                _ => {}
            }
        }
        facts
    }

    /// The log shows the target a sub-agent that ended (ADR-0028).
    pub(super) fn ended_child(&self) -> bool {
        self.ended && self.parent.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started(session: &str, parent: Option<&str>, pred: Option<&str>) -> OutEvent {
        OutEvent::SessionStarted {
            session: SessionId::new(session),
            parent: parent.map(SessionId::new),
            predecessor: pred.map(SessionId::new),
            agent: "general".into(),
            model: None,
            root: parent.is_none(),
            ts: 0,
            user: None,
        }
    }

    fn ended(session: &str) -> OutEvent {
        OutEvent::SessionEnded {
            session: SessionId::new(session),
            ts: 0,
        }
    }

    fn scan(log: &[OutEvent], target: &str) -> (LogFacts, Vec<(String, String)>) {
        let records: Vec<_> = log.iter().map(|ev| (None, ev.clone())).collect();
        let mut lineages = Vec::new();
        let facts = LogFacts::scan(&records, &SessionId::new(target), |s, t| {
            lineages.push((s.0.clone(), t.0.clone()))
        });
        (facts, lineages)
    }

    #[test]
    fn an_ended_child_is_one_whose_last_lifecycle_event_is_its_end() {
        let log = [
            started("r", None, None),
            started("k", Some("r"), None),
            ended("k"),
        ];
        assert!(scan(&log, "k").0.ended_child());
        let mut resumed = log.to_vec();
        resumed.push(started("k", Some("r"), None));
        assert!(!scan(&resumed, "k").0.ended_child());
        // A root's end is no ended child: a root is left alone.
        assert!(!scan(&[started("r", None, None), ended("r")], "r")
            .0
            .ended_child());
    }

    #[test]
    fn a_log_that_only_points_at_the_target_names_but_never_starts_it() {
        let log = [started("r", None, None), started("succ", None, Some("t"))];
        let (facts, lineages) = scan(&log, "t");
        assert!(facts.names_target && facts.starts_any && !facts.starts_target);
        assert_eq!(lineages, [("t".to_string(), "succ".to_string())]);
    }

    #[test]
    fn a_foreign_log_neither_starts_nor_names_the_target() {
        let (facts, _) = scan(&[started("r", None, None)], "fresh");
        assert!(facts.starts_any && !facts.names_target && !facts.starts_target);
        let (bare, _) = scan(&[], "fresh");
        assert_eq!(bare, LogFacts::default());
    }

    /// The root is the first parentless start; the mode facts are the
    /// log's (#1027), folded in the same pass.
    #[test]
    fn the_scan_folds_the_log_root_and_its_mode_records() {
        let mode = |s: &str| OutEvent::ModeChanged {
            session: SessionId::new(s),
            mode: "plan".into(),
        };
        let log = [
            started("r", None, None),
            mode("r"),
            started("k", Some("r"), None),
            started("r2", None, None),
        ];
        let (facts, _) = scan(&log, "k");
        assert_eq!(facts.root, Some(SessionId::new("r")));
        assert!(facts.modes.missing(&SessionId::new("k")));
        assert!(!facts.modes.missing(&SessionId::new("r")));
    }
}
