//! Record builders the store's tests share.

use entanglement_core::{InMsg, OutEvent, SessionId};

use super::{LogPayload, LogRecord};

pub fn sid(s: &str) -> SessionId {
    SessionId::new(s)
}

/// `s`'s `SessionStarted`: a root when `parent` is `None`.
pub fn started(s: &str, parent: Option<&str>, predecessor: Option<&str>) -> LogRecord {
    out(
        s,
        OutEvent::SessionStarted {
            session: sid(s),
            parent: parent.map(sid),
            predecessor: predecessor.map(sid),
            agent: "general".into(),
            mode: "build".into(),
            model: None,
            root: parent.is_none(),
            ts: 1,
            user: None,
        },
    )
}

pub fn prompt(s: &str, text: &str) -> LogRecord {
    LogRecord::new(sid(s), LogPayload::In(InMsg::prompt(sid(s), text)))
}

pub fn moved(s: &str, parent: &str) -> LogRecord {
    out(
        s,
        OutEvent::ParentChanged {
            session: sid(s),
            parent: sid(parent),
        },
    )
}

pub fn gap(s: &str, dropped: u64) -> LogRecord {
    LogRecord::new(sid(s), LogPayload::Gap { dropped })
}

pub fn out(s: &str, ev: OutEvent) -> LogRecord {
    LogRecord::new(sid(s), LogPayload::Out(ev))
}

/// The prompt texts of `records`, in order.
pub fn prompts(records: &[LogRecord]) -> Vec<String> {
    records
        .iter()
        .filter_map(|r| match &r.payload {
            LogPayload::In(InMsg::Prompt { content, .. }) => {
                Some(entanglement_core::content_text(content))
            }
            _ => None,
        })
        .collect()
}

pub fn ended(s: &str) -> LogRecord {
    out(
        s,
        OutEvent::SessionEnded {
            session: sid(s),
            ts: 2,
        },
    )
}
