use std::collections::HashMap;

use super::*;

fn spec() -> McpServerSpec {
    McpServerSpec {
        command: Some("npx".into()),
        args: vec![
            "-y".into(),
            "@modelcontextprotocol/server-everything".into(),
        ],
        env: HashMap::new(),
        url: None,
        headers: HashMap::new(),
        disabled: false,
    }
}

fn every_msg() -> Vec<CodingMsg> {
    vec![
        CodingMsg::McpList {
            correlation_id: "c1".into(),
        },
        CodingMsg::McpAdd {
            name: "everything".into(),
            config: spec(),
        },
        CodingMsg::McpRemove {
            name: "everything".into(),
        },
        CodingMsg::McpAuth {
            name: "remote".into(),
            action: McpAuthAction::Check,
        },
        CodingMsg::ReplayFrom {
            session: SessionId::new("s1"),
            correlation_id: "c1".into(),
            after_seq: 12,
        },
    ]
}

#[test]
fn every_msg_roundtrips_under_its_kind_tag() {
    for msg in every_msg() {
        let json = serde_json::to_string(&msg).unwrap();
        assert!(
            json.starts_with(&format!(r#"{{"kind":"{}""#, msg.kind())),
            "{json}"
        );
        assert_eq!(serde_json::from_str::<CodingMsg>(&json).unwrap(), msg);
    }
    let replay = CodingMsg::ReplayFrom {
        session: SessionId::new("s1"),
        correlation_id: "c1".into(),
        after_seq: 12,
    };
    assert_eq!(
        serde_json::to_string(&replay).unwrap(),
        r#"{"kind":"replay_from","session":"s1","correlation_id":"c1","after_seq":12}"#
    );
}

/// The read-only queries may cross an untrusted wire; the MCP mutations may
/// not (ADR-0124, ADR-0153): an unapproved `McpAdd` spawns a local process,
/// a forged `McpAuth` opens a browser or destroys a credential.
#[test]
fn only_the_queries_are_wire_allowed() {
    for msg in every_msg() {
        let query = matches!(
            msg,
            CodingMsg::McpList { .. } | CodingMsg::ReplayFrom { .. }
        );
        assert_eq!(msg.wire_allowed(), query, "{}", msg.kind());
    }
    for action in [
        McpAuthAction::Connect,
        McpAuthAction::ConnectDeviceCode,
        McpAuthAction::Check,
        McpAuthAction::Disconnect,
    ] {
        let msg = CodingMsg::McpAuth {
            name: "remote".into(),
            action,
        };
        assert!(!msg.wire_allowed(), "{action:?}");
    }
}

#[test]
fn a_frame_parses_as_either_protocol() {
    let engine = Frame::parse(r#"{"kind":"stop","session":"s1"}"#).unwrap();
    assert!(matches!(engine, Frame::Engine(InMsg::Stop { .. })));
    for msg in every_msg() {
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(Frame::parse(&json).unwrap(), Frame::Coding(msg));
    }
}

/// A frame neither protocol knows reports the engine protocol's error, so a
/// typo'd engine frame does not read as a coding-extension complaint.
#[test]
fn an_unknown_frame_reports_the_engine_error() {
    let err = Frame::parse(r#"{"kind":"promt","session":"s1"}"#).unwrap_err();
    let engine = serde_json::from_str::<InMsg>(r#"{"kind":"promt","session":"s1"}"#).unwrap_err();
    assert_eq!(err.to_string(), engine.to_string());
    assert!(Frame::parse("not json").is_err());
}

#[test]
fn events_roundtrip() {
    let events = [
        CodingEvent::McpList {
            correlation_id: "c1".into(),
            servers: vec![McpServerStatus {
                name: "everything".into(),
                transport: "stdio".into(),
                connected: true,
                tools: vec!["mcp__everything__echo".into()],
                error: None,
                auth: None,
            }],
        },
        CodingEvent::McpChanged {
            name: "everything".into(),
            action: McpAction::Added,
            error: Some("refused".into()),
        },
        CodingEvent::History {
            correlation_id: "c1".into(),
            session: SessionId::new("s1"),
            events: vec![OutEvent::Done {
                session: SessionId::new("s1"),
                seq: 4,
            }],
        },
    ];
    for ev in events {
        let json = serde_json::to_string(&ev).unwrap();
        assert_eq!(serde_json::from_str::<CodingEvent>(&json).unwrap(), ev);
    }
    // A success omits `error`; a frame without it still parses.
    let ok = CodingEvent::McpChanged {
        name: "everything".into(),
        action: McpAction::Added,
        error: None,
    };
    let json = serde_json::to_string(&ok).unwrap();
    assert_eq!(
        json,
        r#"{"kind":"mcp_changed","name":"everything","action":"added"}"#
    );
}

#[tokio::test]
async fn the_bus_carries_messages_and_events_to_every_subscriber() {
    let bus = CodingBus::default();
    // Nobody listening: dropped, not an error.
    bus.send(CodingMsg::McpRemove { name: "x".into() });
    let mut inbound = bus.subscribe_inbound();
    let mut events = bus.clone().subscribe();
    bus.send(CodingMsg::McpList {
        correlation_id: "c1".into(),
    });
    assert!(matches!(
        inbound.recv().await.unwrap(),
        CodingMsg::McpList { .. }
    ));
    bus.emit(CodingEvent::McpChanged {
        name: "x".into(),
        action: McpAction::Removed,
        error: None,
    });
    assert!(matches!(
        events.recv().await.unwrap(),
        CodingEvent::McpChanged { .. }
    ));
}
