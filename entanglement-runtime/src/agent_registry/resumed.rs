//! What a resume's log says about each sub-agent it revives (#1026): whether
//! its turn is still in flight — the engine re-offers a parked tool batch, so
//! an answer is still to come — or it was idle, with its last answer.

use std::collections::HashMap;
use std::time::Duration;

use entanglement_core::{InMsg, OutEvent, SessionId};

use super::{AgentRegistry, AgentStatus};

impl AgentRegistry {
    /// Learn the sub-agents `records` revive, ahead of their
    /// `SessionStarted` (the executor reads a `Resume` before its events).
    pub fn learn_resume(&self, records: &[(Option<InMsg>, OutEvent)]) {
        self.resumed_lock().extend(last_turns(records));
    }

    /// How [`Self::track_resumed`] registers `session`: as learned, else
    /// `Running` — a lagged `Resume` errs on the side of waiting.
    pub(super) fn resumed_status(&self, session: &SessionId) -> AgentStatus {
        self.resumed_lock()
            .remove(session)
            .unwrap_or(AgentStatus::Running)
    }

    fn resumed_lock(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, AgentStatus>> {
        // Never held across a panic: provably unpoisoned.
        self.resumed.lock().expect("resumed-turns mutex poisoned")
    }
}

#[derive(Default)]
struct Turn {
    child: bool,
    ended: bool,
    /// A tool call since its last `Done`: a parked batch the resume
    /// re-offers (a text-only tail is dropped, like the live engine does).
    in_flight: bool,
    text: String,
    answer: Option<String>,
}

/// Each sub-agent `records` start and do not end, by its last turn's status.
fn last_turns(records: &[(Option<InMsg>, OutEvent)]) -> HashMap<SessionId, AgentStatus> {
    let mut turns: HashMap<SessionId, Turn> = HashMap::new();
    for (_, ev) in records {
        let Some(session) = ev.session() else {
            continue;
        };
        let turn = turns.entry(session.clone()).or_default();
        match ev {
            OutEvent::SessionStarted { parent, .. } => {
                turn.child = parent.is_some();
                turn.ended = false;
            }
            OutEvent::SessionEnded { .. } => turn.ended = true,
            OutEvent::ToolCall { .. } => turn.in_flight = true,
            OutEvent::TextDelta { text, .. } => turn.text.push_str(text),
            OutEvent::AmbiguousRetry { .. } => turn.text.clear(),
            OutEvent::Done { .. } => {
                turn.in_flight = false;
                let text = std::mem::take(&mut turn.text);
                if !text.trim().is_empty() {
                    turn.answer = Some(text.trim().to_string());
                }
            }
            _ => {}
        }
    }
    turns
        .into_iter()
        .filter(|(_, t)| t.child && !t.ended)
        .map(|(session, t)| {
            let status = if t.in_flight {
                AgentStatus::Running
            } else {
                AgentStatus::Complete {
                    answer: t
                        .answer
                        .unwrap_or_else(|| "sub-agent produced no output".into()),
                    elapsed: Duration::ZERO,
                }
            };
            (session, status)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(e: OutEvent) -> (Option<InMsg>, OutEvent) {
        (None, e)
    }

    fn started(s: &SessionId, parent: Option<&SessionId>) -> (Option<InMsg>, OutEvent) {
        ev(OutEvent::SessionStarted {
            session: s.clone(),
            parent: parent.cloned(),
            predecessor: None,
            agent: "general".into(),
            model: None,
            root: parent.is_none(),
            ts: 0,
            user: None,
        })
    }

    fn delta(s: &SessionId, text: &str) -> (Option<InMsg>, OutEvent) {
        ev(OutEvent::TextDelta {
            session: s.clone(),
            seq: 0,
            text: text.into(),
        })
    }

    fn done(s: &SessionId) -> (Option<InMsg>, OutEvent) {
        ev(OutEvent::Done {
            session: s.clone(),
            seq: 0,
        })
    }

    fn call(s: &SessionId) -> (Option<InMsg>, OutEvent) {
        ev(OutEvent::ToolCall {
            session: s.clone(),
            seq: 0,
            request_id: "c1".into(),
            tool: "bash".into(),
            input: "{}".into(),
            provider_meta: None,
            envelope: None,
        })
    }

    /// #1026: an idle revived child is complete with its last answer, one
    /// with a tool call past its last `Done` still runs; a root and an
    /// ended child are not learned at all.
    #[test]
    fn last_turns_tell_an_idle_child_from_one_in_flight() {
        let (root, idle, busy, gone) = (
            SessionId::new("root"),
            SessionId::new("idle"),
            SessionId::new("busy"),
            SessionId::new("gone"),
        );
        let records = vec![
            started(&root, None),
            started(&idle, Some(&root)),
            delta(&idle, " first "),
            done(&idle),
            started(&busy, Some(&root)),
            delta(&busy, "answer"),
            done(&busy),
            call(&busy),
            started(&gone, Some(&root)),
            ev(OutEvent::SessionEnded {
                session: gone.clone(),
                ts: 0,
            }),
            // An empty turn keeps the earlier answer.
            done(&idle),
        ];
        let turns = last_turns(&records);
        assert_eq!(turns.len(), 2, "{:?}", turns.keys().collect::<Vec<_>>());
        assert_eq!(
            turns[&idle],
            AgentStatus::Complete {
                answer: "first".into(),
                elapsed: Duration::ZERO
            }
        );
        assert_eq!(turns[&busy], AgentStatus::Running);

        let reg = AgentRegistry::default();
        reg.learn_resume(&records);
        assert_eq!(reg.resumed_status(&busy), AgentStatus::Running);
        assert!(matches!(
            reg.resumed_status(&idle),
            AgentStatus::Complete { .. }
        ));
        // Taken once; an unlearned id waits.
        assert_eq!(reg.resumed_status(&idle), AgentStatus::Running);
    }
}
