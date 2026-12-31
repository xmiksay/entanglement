//! Whether a log lost a session's mode record (#1027): replay refuses to
//! rebuild such a session under the default mode, and a head can check it
//! before resuming.

use std::collections::HashSet;

use crate::protocol::{OutEvent, SessionId};

/// What a log says about its sessions' mode records, fed one event at a
/// time in log order — so a caller already walking a log folds it into that
/// one pass.
///
/// A session's mode record is missing when its **last** `SessionStarted`
/// comes after some `ModeChanged` in the log (it started in an era that
/// records modes) and no `ModeChanged` of its own follows that start.
///
/// WHY: `SessionStarted` carries the agent (#638) but not the mode, which
/// only the start-up `ModeChanged` records; without it replay would rebuild
/// the session under `DEFAULT_MODE` — wider than a `plan`/`research` one.
/// Positional, not log-wide: a 0.6.0 log (ADR-0214) records no mode, and once
/// a later release resumes its root the log does hold a `ModeChanged`, yet a
/// 0.6.0 sub-agent started before it still resumes under the default, as it
/// always did. And only a record after the last start counts: a resume
/// re-announces its start, so a mode from an earlier run says nothing about
/// the one that tore. The blind spot: a session started before the log's
/// first `ModeChanged` that lost its own — a root whose start-up record was
/// the first one — reads as pre-modes (#1102).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ModeFacts {
    /// A `ModeChanged` was seen: a start from here on must record its mode.
    moded: bool,
    /// The sessions whose last start came in the moded era with no
    /// `ModeChanged` of their own since.
    unrecorded: HashSet<SessionId>,
}

impl ModeFacts {
    /// Fold the facts of logs `events`, in order.
    pub fn of<'a>(events: impl IntoIterator<Item = &'a OutEvent>) -> Self {
        let mut facts = Self::default();
        for ev in events {
            facts.observe(ev);
        }
        facts
    }

    /// Fold the next event of the log.
    pub fn observe(&mut self, ev: &OutEvent) {
        match ev {
            OutEvent::SessionStarted { session, .. } if self.moded => {
                self.unrecorded.insert(session.clone());
            }
            OutEvent::SessionStarted { session, .. } => {
                self.unrecorded.remove(session);
            }
            OutEvent::ModeChanged { session, .. } => {
                self.moded = true;
                self.unrecorded.remove(session);
            }
            _ => {}
        }
    }

    /// Whether the log lost `session`'s mode record (see the type's doc).
    pub fn missing(&self, session: &SessionId) -> bool {
        self.unrecorded.contains(session)
    }
}

/// Whether a log's `events` lost `subject`'s mode record ([`ModeFacts`]).
pub fn mode_missing<'a>(
    events: impl IntoIterator<Item = &'a OutEvent>,
    subject: &SessionId,
) -> bool {
    ModeFacts::of(events).missing(subject)
}

/// Why a log that lost `subject`'s mode record does not replay — also
/// the reason a resume of `subject`, or of a copy of the log `subject` roots,
/// is refused with.
pub(crate) fn missing_mode(subject: &SessionId) -> String {
    format!(
        "the log starts session `{subject}` but holds no `ModeChanged` for it since its last \
         start (a record lost to a persistence gap), so its permission mode is unknown; resume \
         an intact log or start a fresh session"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started(session: &str, parent: Option<&str>) -> OutEvent {
        OutEvent::SessionStarted {
            session: SessionId::new(session),
            parent: parent.map(SessionId::new),
            predecessor: None,
            agent: "general".into(),
            model: None,
            root: parent.is_none(),
            ts: 0,
            user: None,
        }
    }

    fn mode(session: &str) -> OutEvent {
        OutEvent::ModeChanged {
            session: SessionId::new(session),
            mode: "plan".into(),
        }
    }

    fn hibernated(session: &str) -> OutEvent {
        OutEvent::SessionHibernated {
            session: SessionId::new(session),
            ts: 0,
        }
    }

    fn missing(log: &[OutEvent], session: &str) -> bool {
        mode_missing(log, &SessionId::new(session))
    }

    #[test]
    fn a_session_started_after_a_mode_record_needs_its_own() {
        let log = [
            started("root", None),
            mode("root"),
            started("kid", Some("root")),
        ];
        assert!(missing(&log, "kid"));
        assert!(!missing(&log, "root"));
        let mut whole = log.to_vec();
        whole.push(mode("kid"));
        assert!(!missing(&whole, "kid"));
    }

    /// A resume re-announces the start: a record from an earlier run does
    /// not stand in for the one the latest start lost.
    #[test]
    fn only_a_record_after_the_last_start_counts() {
        let log = [started("root", None), mode("root"), started("root", None)];
        assert!(missing(&log, "root"));
        let mut whole = log.to_vec();
        whole.push(mode("root"));
        assert!(!missing(&whole, "root"));
    }

    /// 0.6.0 → 0.9: the root resumed (and recorded its mode) while its
    /// 0.6.0 child slept; the child still resumes as the pre-modes session
    /// it is, and so does a log with no mode record at all.
    #[test]
    fn a_pre_modes_session_is_exempt_per_session() {
        let legacy = [
            started("root", None),
            started("kid", Some("root")),
            hibernated("kid"),
            hibernated("root"),
        ];
        assert!(!missing(&legacy, "root") && !missing(&legacy, "kid"));
        let mut resumed = legacy.to_vec();
        resumed.extend([started("root", None), mode("root")]);
        assert!(!missing(&resumed, "kid"));
        assert!(!missing(&resumed, "root"));
        // A child started after that resume is in the moded era.
        resumed.push(started("new", Some("root")));
        assert!(missing(&resumed, "new"));
    }

    /// The blind spot (#1102): a first start whose record was the log's
    /// first `ModeChanged` reads as pre-modes; a log that never starts the
    /// session is no gap.
    #[test]
    fn a_lost_first_record_and_a_foreign_log_are_not_flagged() {
        let log = [
            started("root", None),
            started("kid", Some("root")),
            mode("kid"),
        ];
        assert!(!missing(&log, "root"));
        assert!(!missing(&[mode("other")], "root"));
    }

    /// Replay refuses the gap, naming the session, rather than rebuilding
    /// it under the default; an intact log replays in its recorded mode.
    #[test]
    fn replay_refuses_a_session_that_lost_its_record() {
        let cfg = crate::EngineConfig::default();
        let log: Vec<_> = [
            started("root", None),
            mode("root"),
            started("kid", Some("root")),
        ]
        .into_iter()
        .map(|ev| (None, ev))
        .collect();
        let kid = SessionId::new("kid");
        let err = crate::session::Session::replay(&log, &cfg, &kid)
            .err()
            .expect("refused");
        assert_eq!(err.to_string(), missing_mode(&kid));
        let mut whole = log;
        whole.push((None, mode("kid")));
        let s = crate::session::Session::replay(&whole, &cfg, &kid).unwrap();
        assert_eq!(s.mode, "plan");
    }

    #[test]
    fn the_reason_names_the_session() {
        let text = missing_mode(&SessionId::new("kid"));
        assert!(text.contains("session `kid`"), "{text}");
        assert!(!text.starts_with("cannot resume"), "{text}");
    }
}
