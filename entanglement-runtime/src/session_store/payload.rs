//! [`LogPayload`] and its decode, which names a pre-0.9 log (ADR-0275).
//! Split out of `session_store.rs` (400-line cap).

use entanglement_core::{InMsg, OutEvent};
use serde::{Deserialize, Serialize};

/// Payload of a log record: either an inbound message, an outbound event, a
/// gap tombstone, or an adoption pointer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "direction",
    rename_all = "lowercase",
    try_from = "serde_json::Value"
)]
pub enum LogPayload {
    In(InMsg),
    Out(OutEvent),
    /// Tombstone marking that `dropped` records were lost before this point:
    /// the persistence recorder lagged the broadcast (#104), or its
    /// `RecordSink` refused an append (#723).
    /// It is not a real message — a poison marker. The file stays well-formed,
    /// so without it `Session::replay` would silently fold an incomplete
    /// history (e.g. a `ToolCall` missing its `ToolOutput`) into a wrong
    /// `Context`. [`integrity_gap`][super::integrity_gap] detects it so resume
    /// refuses.
    Gap {
        dropped: u64,
    },
    /// Adoption pointer (ADR-0234): the record's session moved under a
    /// session of *this* root's tree while its history stays in root `from`'s
    /// file (the tap routes by spawn-time root). Written by the tap into the
    /// adopting root on `OutEvent::ParentChanged`; an embedder's loader that
    /// stores by root follows it so this root restores the moved sub-tree
    /// (`skutter`'s conversation store drops it: the moved session's own
    /// records already sit in its conversation, ADR-0277). Carries no state
    /// of its own.
    Adopted {
        from: entanglement_core::SessionId,
    },
}

/// `LogPayload`'s plain derived shape — what [`TryFrom`] decodes before it
/// classifies a failure.
#[derive(Deserialize)]
#[serde(tag = "direction", rename_all = "lowercase")]
enum Strict {
    In(InMsg),
    Out(OutEvent),
    Gap { dropped: u64 },
    Adopted { from: entanglement_core::SessionId },
}

/// Why a pre-0.9 log's `SessionStarted` — one with no `mode` (ADR-0275) —
/// does not decode. Such a log is not supported: replay takes a session's
/// mode from its start, so it is refused rather than resumed under the
/// default mode. It is the text of
/// [`RecordError::Unsupported`][super::RecordError::Unsupported]; tell the
/// case by that variant ([`LogRecord::decode`][super::LogRecord::decode]),
/// never by this text.
pub const PRE_0_9_LOG: &str = "the session log predates entanglement 0.9: its `SessionStarted` \
     records no permission `mode` (ADR-0275), and 0.9 does not resume such a log — start a \
     fresh session";

/// Whether `value` is a pre-0.9 outbound `SessionStarted`: one that lacks
/// exactly its `mode` — it decodes once a mode is added. Any other broken
/// start is ordinary corruption.
pub(super) fn predates_start_mode(value: &serde_json::Value) -> bool {
    let Some(frame) = value.as_object() else {
        return false;
    };
    let field = |name: &str| frame.get(name).and_then(|v| v.as_str());
    if field("direction") != Some("out")
        || field("kind") != Some("session_started")
        || frame.contains_key("mode")
    {
        return false;
    }
    let mut with_mode = frame.clone();
    with_mode.insert("mode".into(), serde_json::Value::String(String::new()));
    Strict::deserialize(serde_json::Value::Object(with_mode)).is_ok()
}

impl TryFrom<serde_json::Value> for LogPayload {
    type Error = serde_json::Error;

    // WHY decode-then-classify: a pre-0.9 start must fail with the one
    // reason `RecordError::Unsupported` names, not a bare missing-field
    // error; any other undecodable frame — a variant removed before 0.9
    // among them — stays plain corruption.
    fn try_from(value: serde_json::Value) -> Result<Self, Self::Error> {
        match Strict::deserialize(&value) {
            Ok(Strict::In(m)) => Ok(Self::In(m)),
            Ok(Strict::Out(e)) => Ok(Self::Out(e)),
            Ok(Strict::Gap { dropped }) => Ok(Self::Gap { dropped }),
            Ok(Strict::Adopted { from }) => Ok(Self::Adopted { from }),
            Err(_) if predates_start_mode(&value) => Err(serde::de::Error::custom(PRE_0_9_LOG)),
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn decode(v: serde_json::Value) -> Result<LogPayload, serde_json::Error> {
        serde_json::from_value(v)
    }

    /// The frames retired before 0.9 (#1110: `set_agent`, the bash toggles,
    /// the tool overlay, 0.7's `history`) and any unknown or misdirected
    /// kind are plain decode errors — never the pre-0.9 reason, which only
    /// a mode-less start carries.
    #[test]
    fn retired_unknown_or_misdirected_kinds_fail() {
        for frame in [
            json!({"direction": "in", "kind": "set_agent", "session": "s", "agent": "plan"}),
            json!({"direction": "in", "kind": "bash_enable"}),
            json!({"direction": "in", "kind": "set_tool_overlay", "session": "s"}),
            json!({"direction": "out", "kind": "bash_changed", "enabled": false}),
            json!({"direction": "out", "kind": "tool_overlay_changed", "session": "s"}),
            json!({"direction": "out", "kind": "history", "session": "s"}),
            json!({"direction": "retired", "kind": "set_agent"}),
            json!({"direction": "in", "kind": "no_such_kind"}),
            json!({"direction": "sideways", "kind": "bash_changed"}),
        ] {
            let err = decode(frame.clone()).expect_err(&frame.to_string());
            assert!(!err.to_string().contains(PRE_0_9_LOG), "{frame}: {err}");
        }
    }

    /// A pre-0.9 start (no `mode`) fails with the one clear reason, not a
    /// bare missing-field error (ADR-0275).
    #[test]
    fn a_start_without_its_mode_names_the_old_log() {
        let old = json!({"direction": "out", "kind": "session_started", "session": "s",
                         "parent": null, "agent": "general", "model": null, "root": true,
                         "ts": 1});
        let err = decode(old.clone()).expect_err("pre-0.9 start");
        assert!(err.to_string().contains(PRE_0_9_LOG), "{err}");
        let mut broken = old.clone();
        broken["root"] = json!("yes");
        assert!(
            !predates_start_mode(&broken),
            "only a missing `mode` is pre-0.9"
        );
        let err = decode(broken).expect_err("a broken start");
        assert!(!err.to_string().contains(PRE_0_9_LOG), "{err}");
        let mut new = old;
        new["mode"] = json!("plan");
        assert!(matches!(
            decode(new).expect("a 0.9 start decodes"),
            LogPayload::Out(entanglement_core::OutEvent::SessionStarted { mode, .. }) if mode == "plan"
        ));
    }

    #[test]
    fn live_shapes_round_trip_unchanged() {
        for payload in [
            LogPayload::Gap { dropped: 3 },
            LogPayload::Adopted {
                from: entanglement_core::SessionId::new("p"),
            },
            LogPayload::In(InMsg::Stop {
                session: entanglement_core::SessionId::new("s"),
            }),
        ] {
            let text = serde_json::to_string(&payload).unwrap();
            let back: LogPayload = serde_json::from_str(&text).unwrap();
            assert_eq!(serde_json::to_string(&back).unwrap(), text);
        }
    }
}
