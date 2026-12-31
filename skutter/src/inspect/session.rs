//! `skutter inspect session <id>` (#558).
//!
//! A session's live agent/model/name is session-scoped state that lives only
//! in its own event log — it cannot be reconstructed by re-running load-time
//! discovery the way `inspect prompt`/`agents`/`skills`/`config` do. This view
//! instead reads the session's own persisted `.jsonl` file directly and folds
//! the "last write wins" events — no engine, no LLM, just the log. Any
//! session id resolves, sub-agents included (#1107); the view also names its
//! conversation, the conversation's head and its sessions.

use std::fmt::Write as _;

use anyhow::{Context, Result};
use entanglement_core::{OutEvent, SessionId};

use entanglement_runtime::session_store::{LogPayload, LogRecord};

use crate::session_store::index::Index;
use crate::session_store::SessionStore;

/// Read `id`'s persisted log and print its resolved agent/model/name
/// (folded from the log's events, last write wins).
pub fn inspect_session(sessions: &SessionStore, id: &str) -> Result<()> {
    let session_id = SessionId::new(id);
    if sessions.conversation_of(&session_id)?.is_none() {
        // A pre-0.9 root log gets its own message (#1108).
        return Err(sessions.missing_session(&session_id));
    }
    let records = sessions
        .read(&session_id)
        .with_context(|| format!("reading the session log of `{id}`"))?;
    print!("{}", render_session(&session_id, &records));
    if let Some(conv) = sessions.conversation_of(&session_id)? {
        let layout = sessions
            .layout()
            .context("Failed to determine data directory")?;
        let index = Index::load(&layout, &conv)?;
        print!("{}", render_conversation(&conv, &index));
    }
    Ok(())
}

/// The conversation part: its id, its head and every session it holds,
/// in start order.
fn render_conversation(conv: &SessionId, index: &Index) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "conversation: {}", conv.0);
    let head = index.head();
    let _ = writeln!(
        out,
        "head:    {}",
        head.as_ref().map_or("(none)", |h| h.0.as_str())
    );
    let _ = writeln!(out, "sessions:");
    for s in index.sessions() {
        let role = if Some(&s) == head.as_ref() {
            "head"
        } else if index.is_compacted_away(&s) {
            "compacted"
        } else if index.is_root(&s) {
            "root"
        } else {
            "sub-agent"
        };
        let _ = writeln!(out, "  {}  ({role})", s.0);
    }
    out
}

/// State folded from `target`'s own records in a (possibly multi-session) log —
/// mirrors the "last write wins" scan [`SessionStore::list_conversations`] runs for
/// `name`, extended to agent/model.
#[derive(Default)]
struct FoldedState {
    started: bool,
    agent: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    name: Option<String>,
}

fn fold(target: &SessionId, records: &[LogRecord]) -> FoldedState {
    let mut state = FoldedState::default();
    for r in records {
        let LogPayload::Out(ev) = &r.payload else {
            continue;
        };
        match ev {
            OutEvent::SessionStarted {
                session,
                agent,
                model,
                ..
            } if session == target => {
                state.started = true;
                state.agent = Some(agent.clone());
                state.model = model.clone();
            }
            OutEvent::AgentChanged { session, agent, .. } if session == target => {
                state.agent = Some(agent.clone());
            }
            OutEvent::ModelChanged {
                session,
                provider,
                model,
                ..
            } if session == target => {
                state.provider = Some(provider.clone());
                state.model = Some(model.clone());
            }
            OutEvent::SessionMetaChanged { session, name, .. } if session == target => {
                state.name = name.clone();
            }
            _ => {}
        }
    }
    state
}

fn render_session(target: &SessionId, records: &[LogRecord]) -> String {
    let state = fold(target, records);
    let mut out = String::new();
    if !state.started {
        let _ = writeln!(
            out,
            "warning: no SessionStarted record for `{}` in its log — its process may have \
             died before the start landed\n",
            target.0
        );
    }
    let _ = writeln!(out, "session: {}", target.0);
    let _ = writeln!(
        out,
        "agent:   {}",
        state.agent.as_deref().unwrap_or("(unknown)")
    );
    let model_line = match (&state.provider, &state.model) {
        (Some(p), Some(m)) => format!("{p}/{m}"),
        (None, Some(m)) => m.clone(),
        _ => "(provider default)".to_string(),
    };
    let _ = writeln!(out, "model:   {model_line}");
    let _ = writeln!(
        out,
        "name:    {}",
        state.name.as_deref().unwrap_or("(unset)")
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(session: &SessionId, ev: OutEvent) -> LogRecord {
        LogRecord {
            ts: 0,
            session: session.clone(),
            payload: LogPayload::Out(ev),
        }
    }

    #[test]
    fn folds_started_agent_model_name_last_write_wins() {
        let target = SessionId::new("root-1");
        let records = vec![
            out(
                &target,
                OutEvent::SessionStarted {
                    session: target.clone(),
                    parent: None,
                    predecessor: None,
                    agent: "build".to_string(),
                    mode: "build".into(),
                    model: Some("glm-4.5".to_string()),
                    root: true,
                    ts: 0,
                    user: None,
                },
            ),
            out(
                &target,
                OutEvent::AgentChanged {
                    session: target.clone(),
                    agent: "plan".to_string(),
                },
            ),
            out(
                &target,
                OutEvent::ModelChanged {
                    session: target.clone(),
                    provider: "zai".to_string(),
                    model: "glm-5.2".to_string(),
                    context_window: None,
                },
            ),
            out(
                &target,
                OutEvent::SessionMetaChanged {
                    session: target.clone(),
                    name: Some("my session".to_string()),
                    action: None,
                },
            ),
        ];

        let rendered = render_session(&target, &records);
        assert!(rendered.contains("agent:   plan"));
        assert!(rendered.contains("model:   zai/glm-5.2"));
        assert!(rendered.contains("name:    my session"));
        assert!(!rendered.contains("warning:"));
    }

    #[test]
    fn empty_log_reports_no_started_record() {
        let target = SessionId::new("orphan");
        let rendered = render_session(&target, &[]);
        assert!(rendered.contains("warning: no SessionStarted"));
        assert!(rendered.contains("agent:   (unknown)"));
    }

    #[test]
    fn a_sibling_sessions_records_are_ignored() {
        let target = SessionId::new("root-1");
        let sibling = SessionId::new("child-1");
        let records = vec![
            out(
                &target,
                OutEvent::SessionStarted {
                    session: target.clone(),
                    parent: None,
                    predecessor: None,
                    agent: "build".to_string(),
                    mode: "build".into(),
                    model: None,
                    root: true,
                    ts: 0,
                    user: None,
                },
            ),
            out(
                &sibling,
                OutEvent::SessionMetaChanged {
                    session: sibling.clone(),
                    name: Some("the child".to_string()),
                    action: None,
                },
            ),
        ];
        let rendered = render_session(&target, &records);
        assert!(rendered.contains("name:    (unset)"));
    }

    #[test]
    fn the_conversation_names_its_head_and_each_sessions_role() {
        use crate::session_store::journal::{header, Entry};
        fn id(s: &str) -> SessionId {
            SessionId::new(s)
        }
        let started =
            |c, s: &str, parent: Option<&str>, predecessor: Option<&str>| Entry::Started {
                c,
                ts: 0,
                session: id(s),
                parent: parent.map(id),
                predecessor: predecessor.map(id),
                root: parent.is_none(),
            };
        let conv = id("p");
        let entries = [
            header(&conv, 0),
            started(1, "p", None, None),
            started(2, "k", Some("p"), None),
            started(3, "s", None, Some("p")),
        ];
        let index = Index::from_entries(&conv, &entries).unwrap();
        let out = render_conversation(&conv, &index);
        assert!(out.contains("conversation: p"), "{out}");
        assert!(out.contains("head:    s"), "{out}");
        assert!(out.contains("  p  (compacted)"), "{out}");
        assert!(out.contains("  k  (sub-agent)"), "{out}");
        assert!(out.contains("  s  (head)"), "{out}");
    }

    /// `inspect session` of an id only the pre-0.9 layout has gets the same
    /// error as `run --resume`, and the file is left as it was (#1108).
    #[test]
    fn a_pre_09_log_gets_the_old_layout_error() {
        let temp = tempfile::tempdir().unwrap();
        let store = SessionStore::at(temp.path());
        std::fs::write(temp.path().join("old.jsonl"), "x\n").unwrap();
        let err = inspect_session(&store, "old").unwrap_err().to_string();
        assert!(err.contains("is a pre-0.9 log at"), "{err}");
        assert_eq!(
            std::fs::read(temp.path().join("old.jsonl")).unwrap(),
            b"x\n"
        );
        let err = inspect_session(&store, "nope").unwrap_err().to_string();
        assert!(err.starts_with("no session log for `nope`"), "{err}");
    }
}
