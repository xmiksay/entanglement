//! Routing helpers for the supervisor loop: per-session command delivery with
//! backpressure shedding (ADR-0028), supervisor-level error emission, resumed
//! session metadata, and the [`InMsg`] → [`SessionCmd`] mapping. Split out of
//! the supervisor loop so the routing seam reads on its own.

use tokio::sync::{broadcast, mpsc};

use crate::protocol::{InMsg, OutEvent, SessionId, SessionInfo};
use crate::session::{log_root, SessionCmd};

use super::{SeqRegistry, DEFAULT_AGENT, ROUTE_ATTEMPTS};

/// Route a command to a session without letting one saturated session block the
/// supervisor's single loop — and thereby delay routing to *every* other
/// session (ADR-0028). Tries a non-blocking send first; on a full channel it
/// retries a bounded number of times, yielding between attempts so a
/// merely-behind session can drain, then sheds the command with an
/// [`OutEvent::Error`] rather than parking the supervisor. A closed channel
/// (session already gone) is dropped silently.
pub(super) async fn route_to_session(
    tx: &mpsc::Sender<SessionCmd>,
    cmd: SessionCmd,
    session: &SessionId,
    events: &broadcast::Sender<OutEvent>,
    seqs: &SeqRegistry,
) {
    use mpsc::error::TrySendError;
    let mut cmd = cmd;
    for _ in 0..ROUTE_ATTEMPTS {
        match tx.try_send(cmd) {
            Ok(()) => return,
            Err(TrySendError::Closed(_)) => return,
            Err(TrySendError::Full(returned)) => {
                cmd = returned;
                tokio::task::yield_now().await;
            }
        }
    }
    tracing::warn!(%session, "session command channel saturated; command shed");
    emit_supervisor_error(
        events,
        seqs,
        session,
        "session busy: command dropped (command channel saturated)",
    );
}

/// Emit a supervisor-level [`OutEvent::Error`] for a session the supervisor
/// rejects or sheds (a refused resurrection, a failed replay, a saturated
/// channel). When the target session is *live* (e.g. a saturated channel) it has
/// a registered seq counter, so the error mints a real monotonic seq from the
/// shared registry (#157) and takes its ordered place in that session's content
/// stream. A retired id (a `Prompt` racing behind its close or hibernate) keeps
/// drawing from its retired seq cell (ADR-0239), so its error still takes a
/// real seq. Only an id that never started has no sequence: the seq is `0` — a
/// value core never mints, so it can't collide with content, and heads render
/// it unconditionally (the seq-`0` bypass) instead of dropping it under a
/// `seq > last` dedupe. On
/// these exceptional paths the tracing log is the primary signal; the
/// event tells any listening head the message did not land.
pub(super) fn emit_supervisor_error(
    events: &broadcast::Sender<OutEvent>,
    seqs: &SeqRegistry,
    session: &SessionId,
    message: &str,
) {
    seqs.with_next(session, |seq| {
        let _ = events.send(OutEvent::Error {
            session: session.clone(),
            seq,
            message: message.to_string(),
        });
    });
}

/// Best-effort [`SessionInfo`] for a resumed session, read from `session`'s own
/// `SessionStarted` record in the (possibly whole-sub-tree) replay log — never
/// another session's, since a root's log interleaves every spawned child's
/// records too (#415, mirroring the `is_target` scoping in
/// [`Session::replay`][crate::session::Session::replay]). A log that never
/// starts `session` is resumed as a copy of the log's root
/// ([`log_root`]), so the copy takes that root's agent and user, as a
/// parentless root succeeding nobody. An empty log (a blank session; a
/// non-empty one that starts nobody is refused, #1027) is a root under the
/// default agent.
pub(super) fn resume_meta(
    session: &SessionId,
    records: &[(Option<InMsg>, OutEvent)],
) -> SessionInfo {
    let own = started_info(records, session);
    let copied = || {
        let subject = log_root(records)?;
        let info = started_info(records, subject)?;
        Some(SessionInfo {
            session: session.clone(),
            parent: None,
            predecessor: None,
            root: true,
            ..info
        })
    };
    own.or_else(copied).unwrap_or_else(|| SessionInfo {
        session: session.clone(),
        parent: None,
        predecessor: None,
        agent: DEFAULT_AGENT.to_string(),
        root: true,
        user: None,
    })
}

/// `session`'s info from its first `SessionStarted` in `records`.
fn started_info(records: &[(Option<InMsg>, OutEvent)], session: &SessionId) -> Option<SessionInfo> {
    records.iter().find_map(|(_, ev)| match ev {
        OutEvent::SessionStarted {
            session: started,
            parent,
            predecessor,
            agent,
            root,
            user,
            ..
        } if started == session => Some(SessionInfo {
            session: session.clone(),
            parent: parent.clone(),
            predecessor: predecessor.clone(),
            agent: agent.clone(),
            root: *root,
            user: user.clone(),
        }),
        _ => None,
    })
}

/// Map a session-scoped [`InMsg`] to the [`SessionCmd`] routed to its session
/// task, or `None` for a variant that is never routed (handled specially or
/// consumed off the inbound fan-out by the supervisor / a runtime service).
///
/// Returns `Option` rather than panicking on the non-routable variants (#160):
/// the supervisor filters them out before calling this, so a `None` here is a
/// contract slip to log-and-drop, not a reason to crash every live session (the
/// former `unreachable!` took down the whole supervisor loop).
pub(super) fn msg_to_cmd(msg: InMsg) -> Option<SessionCmd> {
    Some(match msg {
        InMsg::Prompt { content, .. } => SessionCmd::Prompt(content),
        InMsg::ToolResult {
            request_id,
            content,
            is_error,
            duration_ms,
            exit_code,
            ..
        } => SessionCmd::ToolResult(request_id, content, is_error, duration_ms, exit_code),
        InMsg::Stop { .. } => SessionCmd::Stop,
        InMsg::SetMode { mode, .. } => SessionCmd::SetMode(mode),
        InMsg::SetModel {
            provider, model, ..
        } => SessionCmd::SetModel(provider, model),
        InMsg::SetGeneration { overrides, .. } => SessionCmd::SetGeneration(overrides),
        InMsg::SetSessionMeta {
            name,
            action,
            if_unset,
            ..
        } => SessionCmd::SetSessionMeta(name, action, if_unset),
        InMsg::Oneshot { op, args, .. } => SessionCmd::Oneshot(op, args),
        InMsg::Compact {
            system_prompt,
            instructions,
            kept,
            ..
        } => SessionCmd::Compact(crate::session::CompactRequest::new(
            instructions,
            kept.map(u64::from),
            system_prompt,
        )),
        InMsg::RevertFiles { to_turn, .. } => SessionCmd::RevertFiles(to_turn),
        InMsg::ForkSession { at_turn, .. } => SessionCmd::Fork(at_turn),
        // Already validated (and `dir` made absolute) by the supervisor.
        InMsg::SetWorkdir { dir, .. } => SessionCmd::SetWorkdir(dir),
        // Approve/Reject/AnswerQuestion and the ListSessions/CloseSession/
        // HibernateSession queries are filtered out before routing (see
        // supervisor); Resume and Spawn are handled specially. The ask_user
        // ListQuestions (#515) is engine-global like ListSessions — a runtime
        // service answers it off the inbound fan-out, never a session task.
        // ListOperations (#607) is the same shape: answered by the runtime's
        // job/agent registries, never routed; so is ListPending (#726, the
        // parked-decision registry). None reach here.
        InMsg::Approve { .. }
        | InMsg::Reject { .. }
        | InMsg::AnswerQuestion { .. }
        | InMsg::ListSessions { .. }
        | InMsg::ListQuestions { .. }
        | InMsg::ListOperations { .. }
        | InMsg::ListPending { .. }
        | InMsg::CloseSession { .. }
        | InMsg::HibernateSession { .. }
        | InMsg::Resume { .. }
        | InMsg::Spawn { .. } => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use entanglement_provider::UserId;

    fn started(session: &str, parent: Option<&str>, agent: &str) -> (Option<InMsg>, OutEvent) {
        let ev = OutEvent::SessionStarted {
            session: SessionId::new(session),
            parent: parent.map(SessionId::new),
            predecessor: Some(SessionId::new("older")),
            agent: agent.into(),
            mode: "build".into(),
            model: None,
            root: parent.is_none(),
            ts: 0,
            user: Some(UserId::new("alice")),
        };
        (None, ev)
    }

    #[test]
    fn a_copy_takes_the_log_roots_agent_and_user_as_a_parentless_root() {
        let log = [
            started("r", None, "plan"),
            started("kid", Some("r"), "explore"),
        ];
        let info = resume_meta(&SessionId::new("copy"), &log);
        assert_eq!(info.session, SessionId::new("copy"));
        assert_eq!(info.agent, "plan");
        assert_eq!(info.user, Some(UserId::new("alice")));
        assert!(info.root);
        assert_eq!((info.parent, info.predecessor), (None, None));
    }

    #[test]
    fn a_started_session_reads_its_own_start() {
        let log = [
            started("r", None, "plan"),
            started("kid", Some("r"), "explore"),
        ];
        let info = resume_meta(&SessionId::new("kid"), &log);
        assert_eq!(info.agent, "explore");
        assert_eq!(info.parent, Some(SessionId::new("r")));
        assert!(!info.root);
    }

    #[test]
    fn a_bare_log_is_a_default_root() {
        let info = resume_meta(&SessionId::new("s"), &[]);
        assert_eq!(info.agent, DEFAULT_AGENT);
        assert_eq!(info.user, None);
    }
}
