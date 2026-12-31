//! What a resume's log says about each sub-agent it revives (#1026): whether
//! its turn is still in flight — the engine re-offers a parked tool batch, so
//! an answer is still to come — or it was idle, with its last answer.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use entanglement_core::protocol::UsagePurpose;
use entanglement_core::{AgentState, InMsg, OutEvent, SessionId};

use super::{AgentRegistry, AgentStatus};

/// How long a learned status waits for its child's `SessionStarted`, which
/// follows its `Resume` at once: an entry no start ever takes (a copy
/// resume's ids, a child the resume did not revive) expires instead of
/// accumulating — as `SessionPolicies`' resume hints do.
const LEARNED_TTL: Duration = Duration::from_secs(60);

impl AgentRegistry {
    /// Learn the sub-agents `records` revive, ahead of their
    /// `SessionStarted` (the executor reads a `Resume` before its events).
    pub fn learn_resume(&self, records: &[(Option<InMsg>, OutEvent)]) {
        let now = Instant::now();
        let mut learned = self.resumed_lock();
        learned.retain(|_, (at, _)| at.elapsed() < LEARNED_TTL);
        learned.extend(
            last_turns(records)
                .into_iter()
                .map(|(session, status)| (session, (now, status))),
        );
    }

    /// How [`Self::track_resumed`] registers `session`: as learned, else
    /// `Running` — a lagged `Resume` errs on the side of waiting. Taken on
    /// every start, tracked or not, so no entry outlives it.
    pub(super) fn resumed_status(&self, session: &SessionId) -> AgentStatus {
        self.resumed_lock()
            .remove(session)
            .filter(|(at, _)| at.elapsed() < LEARNED_TTL)
            .map_or(AgentStatus::Running, |(_, status)| status)
    }

    fn resumed_lock(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<SessionId, (Instant, AgentStatus)>> {
        // Never held across a panic: provably unpoisoned.
        self.resumed.lock().expect("resumed-turns mutex poisoned")
    }
}

/// One session's turn, folded by the rules core's replay uses to decide
/// what a resume re-offers — `TurnFold` in
/// `entanglement-core/src/session/replay_pending.rs`, which is crate-private:
/// keep the two in step. Only whether a tool batch is still parked at the
/// end matters here, so the context it rebuilds is reduced to flags.
#[derive(Default)]
struct Turn {
    child: bool,
    ended: bool,
    /// `TurnFold::in_turn`: a prompt arriving meanwhile is stashed.
    in_turn: bool,
    stashed: bool,
    round_started: bool,
    stop_requested: bool,
    /// The current round emitted tool calls, not yet committed.
    calls: bool,
    /// A committed tool batch the turn has not ended: what resume re-offers.
    batch: bool,
    text: String,
    answer: Option<String>,
}

impl Turn {
    fn prompt(&mut self) {
        if self.in_turn {
            self.stashed = true;
        } else {
            self.in_turn = true;
        }
    }

    fn stop(&mut self) {
        if self.in_turn {
            self.stop_requested = true;
        }
    }

    fn round_event(&mut self) {
        if !self.round_started {
            self.round_started = true;
            self.in_turn = true;
            self.stashed = false;
        }
    }

    fn commit(&mut self) {
        self.round_started = false;
        if std::mem::take(&mut self.calls) {
            self.batch = true;
        }
    }

    fn end_turn(&mut self) {
        self.batch = false;
        self.stop_requested = false;
        self.in_turn = std::mem::take(&mut self.stashed);
    }

    fn done(&mut self) {
        self.commit();
        self.end_turn();
        let text = std::mem::take(&mut self.text);
        if !text.trim().is_empty() {
            self.answer = Some(text.trim().to_string());
        }
    }

    /// A resting `Status`: a cancel only when a `Stop` was logged or a
    /// round or batch is open (`TurnFold::cancelled`). Its partial text is
    /// no answer.
    fn cancelled(&mut self) {
        if !(self.stop_requested || self.round_started || self.batch) {
            return;
        }
        self.text.clear();
        self.commit();
        self.end_turn();
    }

    fn hibernated(&mut self) {
        self.text.clear();
        self.commit();
        self.stashed = false;
        self.stop_requested = false;
        self.in_turn = self.batch;
    }

    /// `TurnFold::into_parked_turn`: an uncommitted round with calls
    /// commits into the batch resume re-offers.
    fn in_flight(&self) -> bool {
        self.batch || self.calls
    }
}

/// Each sub-agent `records` start and do not end, by its last turn's status.
fn last_turns(records: &[(Option<InMsg>, OutEvent)]) -> HashMap<SessionId, AgentStatus> {
    let mut turns: HashMap<SessionId, Turn> = HashMap::new();
    for (msg, ev) in records {
        // Scoped by its own session, not the event it pairs with.
        match msg {
            Some(InMsg::Prompt { session, .. }) => {
                turns.entry(session.clone()).or_default().prompt()
            }
            Some(InMsg::Stop { session }) => turns.entry(session.clone()).or_default().stop(),
            _ => {}
        }
        let Some(session) = ev.session() else {
            continue;
        };
        let turn = turns.entry(session.clone()).or_default();
        match ev {
            OutEvent::SessionStarted { parent, .. } => {
                turn.child = parent.is_some();
                turn.ended = false;
                turn.text.clear();
            }
            OutEvent::SessionEnded { .. } => turn.ended = true,
            OutEvent::SessionHibernated { .. } => turn.hibernated(),
            OutEvent::TextDelta { text, .. } => {
                turn.round_event();
                turn.text.push_str(text);
            }
            OutEvent::ToolCall { .. } => {
                turn.round_event();
                turn.calls = true;
            }
            OutEvent::ReasoningDelta { .. }
            | OutEvent::ToolCallDelta { .. }
            | OutEvent::ReasoningBlock { .. }
            | OutEvent::Usage {
                purpose: UsagePurpose::Turn,
                ..
            } => turn.round_event(),
            OutEvent::ToolOutput { .. } => turn.commit(),
            OutEvent::AmbiguousRetry { .. } => {
                turn.round_event();
                turn.commit();
                turn.batch = false;
                turn.text.clear();
            }
            OutEvent::Done { .. } => turn.done(),
            OutEvent::Status {
                state: AgentState::Done,
                ..
            } => turn.cancelled(),
            _ => {}
        }
    }
    turns
        .into_iter()
        .filter(|(_, t)| t.child && !t.ended)
        .map(|(session, t)| {
            let status = if t.in_flight() {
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
            mode: "build".into(),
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

    fn resting(s: &SessionId) -> (Option<InMsg>, OutEvent) {
        ev(OutEvent::Status {
            session: s.clone(),
            state: AgentState::Done,
        })
    }

    fn stop(s: &SessionId, paired: (Option<InMsg>, OutEvent)) -> (Option<InMsg>, OutEvent) {
        (Some(InMsg::Stop { session: s.clone() }), paired.1)
    }

    fn prompt(s: &SessionId, paired: (Option<InMsg>, OutEvent)) -> (Option<InMsg>, OutEvent) {
        (
            Some(InMsg::Prompt {
                session: s.clone(),
                content: vec![entanglement_core::ContentPart::text("go")],
            }),
            paired.1,
        )
    }

    fn answered(answer: &str) -> AgentStatus {
        AgentStatus::Complete {
            answer: answer.into(),
            elapsed: Duration::ZERO,
        }
    }

    /// #1026 review: a `Stop` ends a turn with only a resting `Status`, as
    /// core's replay folds it (`TurnFold::cancelled`) — the child resumes
    /// idle with its last answer, never `Running` forever. An open batch
    /// proves the cancel without a logged `Stop`; a resting `Status` after
    /// a `Done` cancels nothing.
    #[test]
    fn a_stopped_turn_resumes_idle() {
        let (root, stopped, open, later) = (
            SessionId::new("root"),
            SessionId::new("stopped"),
            SessionId::new("open"),
            SessionId::new("later"),
        );
        let records = vec![
            started(&root, None),
            started(&stopped, Some(&root)),
            prompt(&stopped, delta(&stopped, "first")),
            done(&stopped),
            prompt(&stopped, call(&stopped)),
            delta(&stopped, "partial"),
            stop(&stopped, resting(&root)),
            resting(&stopped),
            started(&open, Some(&root)),
            prompt(&open, call(&open)),
            ev(OutEvent::ToolOutput {
                session: open.clone(),
                seq: 0,
                request_id: "c1".into(),
                tool: "bash".into(),
                output: "out".into(),
                content: Vec::new(),
                is_error: false,
                duration_ms: None,
                exit_code: None,
                envelope: None,
            }),
            resting(&open),
            started(&later, Some(&root)),
            prompt(&later, delta(&later, "kept")),
            done(&later),
            prompt(&later, resting(&later)),
        ];
        let turns = last_turns(&records);
        assert_eq!(turns[&stopped], answered("first"));
        assert_eq!(turns[&open], answered("sub-agent produced no output"));
        assert_eq!(turns[&later], answered("kept"));

        // A logged `Stop` before the turn streamed still ends it; one sent
        // while idle arms nothing, so a later batch stays parked.
        let idle_stop = SessionId::new("idle-stop");
        let records = vec![
            started(&root, None),
            started(&idle_stop, Some(&root)),
            stop(&idle_stop, resting(&root)),
            prompt(&idle_stop, call(&idle_stop)),
            resting(&root),
        ];
        assert_eq!(last_turns(&records)[&idle_stop], AgentStatus::Running);
    }

    /// #1026 review: text streamed before a hibernate or a new start is no
    /// answer — the live session dropped that stream.
    #[test]
    fn a_dropped_stream_is_no_answer() {
        let (root, child) = (SessionId::new("root"), SessionId::new("child"));
        let records = vec![
            started(&root, None),
            started(&child, Some(&root)),
            prompt(&child, delta(&child, "first")),
            done(&child),
            prompt(&child, delta(&child, "lost")),
            ev(OutEvent::SessionHibernated {
                session: child.clone(),
                ts: 0,
            }),
            started(&child, Some(&root)),
            delta(&child, "also lost"),
            started(&child, Some(&root)),
            prompt(&child, done(&child)),
        ];
        assert_eq!(last_turns(&records)[&child], answered("first"));
    }

    /// #1026 review: a learned status no start takes expires, and is pruned
    /// by the next resume.
    #[test]
    fn a_stale_learned_status_expires() {
        let reg = AgentRegistry::default();
        let stale = SessionId::new("stale");
        let long_ago = Instant::now()
            .checked_sub(LEARNED_TTL * 2)
            .expect("monotonic clock far enough from its origin");
        reg.resumed_lock()
            .insert(stale.clone(), (long_ago, answered("old")));
        assert_eq!(reg.resumed_status(&stale), AgentStatus::Running);

        reg.resumed_lock()
            .insert(stale.clone(), (long_ago, answered("old")));
        reg.learn_resume(&[]);
        assert!(reg.resumed_lock().is_empty(), "pruned on the next learn");
    }
}
