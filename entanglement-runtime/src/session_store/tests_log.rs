use super::*;
use entanglement_core::{InMsg, OutEvent};

#[test]
fn pair_records_associates_each_prompt_with_following_events() {
    let sid = SessionId::new("s");
    let prompt = |t: &str| {
        LogRecord::new(
            sid.clone(),
            LogPayload::In(InMsg::prompt(sid.clone(), t.to_string())),
        )
    };
    let text = |seq: u64, t: &str| {
        LogRecord::new(
            sid.clone(),
            LogPayload::Out(OutEvent::TextDelta {
                session: sid.clone(),
                seq,
                text: t.to_string(),
            }),
        )
    };
    let done = |seq: u64| {
        LogRecord::new(
            sid.clone(),
            LogPayload::Out(OutEvent::Done {
                session: sid.clone(),
                seq,
            }),
        )
    };

    let records = vec![
        prompt("hi"),
        text(1, "hello"),
        done(2),
        prompt("again"),
        text(3, "yo"),
        done(4),
    ];

    let paired = pair_records(&records);
    assert_eq!(paired.len(), 4);

    // First prompt pairs with the first out event; it's consumed so the
    // trailing events of that turn pair with `None`.
    match &paired[0] {
        (Some(InMsg::Prompt { content, .. }), OutEvent::TextDelta { .. }) => {
            assert_eq!(entanglement_core::content_text(content), "hi")
        }
        other => panic!("unexpected pairing: {other:?}"),
    }
    assert!(matches!(paired[1], (None, OutEvent::Done { .. })));
    match &paired[2] {
        (Some(InMsg::Prompt { content, .. }), OutEvent::TextDelta { .. }) => {
            assert_eq!(entanglement_core::content_text(content), "again")
        }
        other => panic!("unexpected pairing: {other:?}"),
    }
    assert!(matches!(paired[3], (None, OutEvent::Done { .. })));
}

#[test]
fn pair_records_drops_trailing_inbound_without_output() {
    let sid = SessionId::new("s");
    let records = vec![LogRecord::new(
        sid.clone(),
        LogPayload::In(InMsg::prompt(sid.clone(), "no reply yet".to_string())),
    )];
    assert!(pair_records(&records).is_empty());
}
#[test]
fn integrity_gap_detects_and_sums_tombstones() {
    let sid = SessionId::new("s");
    let records = vec![
        LogRecord::new(sid.clone(), LogPayload::Gap { dropped: 4 }),
        LogRecord::new(
            sid.clone(),
            LogPayload::Out(OutEvent::Done {
                session: sid.clone(),
                seq: 1,
            }),
        ),
        LogRecord::new(sid.clone(), LogPayload::Gap { dropped: 6 }),
    ];
    assert_eq!(integrity_gap(&records), Some(10));
}

#[test]
fn integrity_gap_none_for_clean_log() {
    let sid = SessionId::new("s");
    let records = vec![LogRecord::new(
        sid.clone(),
        LogPayload::Out(OutEvent::Done {
            session: sid.clone(),
            seq: 1,
        }),
    )];
    assert_eq!(integrity_gap(&records), None);
}

/// A prompt sent while a batch is parked lands just before the executor's
/// `ToolResult`, both ahead of the next event: the result must not displace
/// the prompt, and a second queued prompt pairs with the event after.
#[test]
fn pair_records_keeps_prompts_queued_behind_other_inbound() {
    let sid = SessionId::new("s");
    let inbound = |msg: InMsg| LogRecord::new(sid.clone(), LogPayload::In(msg));
    let done = |seq: u64| {
        LogRecord::new(
            sid.clone(),
            LogPayload::Out(OutEvent::Done {
                session: sid.clone(),
                seq,
            }),
        )
    };
    let records = vec![
        inbound(InMsg::prompt(sid.clone(), "steer")),
        inbound(InMsg::tool_result(sid.clone(), "c1", "out")),
        inbound(InMsg::Stop {
            session: sid.clone(),
        }),
        done(1),
        done(2),
        done(3),
    ];
    let paired = pair_records(&records);
    assert!(matches!(&paired[0].0, Some(InMsg::Prompt { content, .. })
        if entanglement_core::content_text(content) == "steer"));
    assert!(matches!(paired[1].0, Some(InMsg::Stop { .. })));
    assert!(paired[2].0.is_none());
}

/// A root log interleaves its spawn tree (#1025): each `Out` takes the oldest
/// queued prompt of its **own** session, so a root prompt is never claimed
/// by a sub-agent's event and a sub-agent's prompt never slips behind the
/// reply it caused.
#[test]
fn pair_records_pairs_within_each_session_of_an_interleaved_tree() {
    let (root, kid, grand) = (
        SessionId::new("root"),
        SessionId::new("kid"),
        SessionId::new("grand"),
    );
    let prompt = |sid: &SessionId, t: &str| {
        LogRecord::new(
            sid.clone(),
            LogPayload::In(InMsg::prompt(sid.clone(), t.to_string())),
        )
    };
    let text = |sid: &SessionId, t: &str| {
        LogRecord::new(
            sid.clone(),
            LogPayload::Out(OutEvent::TextDelta {
                session: sid.clone(),
                seq: 1,
                text: t.to_string(),
            }),
        )
    };
    // The kid's and grandchild's prompts are logged first, but the root
    // answers first: one shared queue handed the root the kid's prompt.
    let records = vec![
        prompt(&kid, "kid q"),
        prompt(&root, "root q"),
        prompt(&grand, "grand q"),
        text(&root, "root a"),
        text(&grand, "grand a"),
        text(&kid, "kid a"),
        text(&root, "root more"),
    ];
    let paired = pair_records(&records);
    let shape: Vec<(Option<String>, String)> = paired
        .iter()
        .map(|(inbound, ev)| {
            let asked = inbound.as_ref().map(|m| match m {
                InMsg::Prompt {
                    session, content, ..
                } => {
                    format!("{}:{}", session.0, entanglement_core::content_text(content))
                }
                other => panic!("unexpected inbound {other:?}"),
            });
            (asked, ev.session().expect("session event").0.clone())
        })
        .collect();
    let want = |q: Option<&str>, s: &str| (q.map(String::from), s.to_string());
    assert_eq!(
        shape,
        vec![
            want(Some("root:root q"), "root"),
            want(Some("grand:grand q"), "grand"),
            want(Some("kid:kid q"), "kid"),
            want(None, "root"),
        ]
    );
}

/// A session's prompt with no later event of its own is dropped, even when
/// other sessions' events follow it.
#[test]
fn pair_records_drops_a_prompt_only_other_sessions_answered() {
    let (root, kid) = (SessionId::new("root"), SessionId::new("kid"));
    let records = vec![
        LogRecord::new(
            root.clone(),
            LogPayload::In(InMsg::prompt(root.clone(), "unanswered".to_string())),
        ),
        LogRecord::new(
            kid.clone(),
            LogPayload::Out(OutEvent::Done {
                session: kid.clone(),
                seq: 1,
            }),
        ),
    ];
    let paired = pair_records(&records);
    assert_eq!(paired.len(), 1);
    assert!(
        paired[0].0.is_none(),
        "the kid's event claims no root prompt"
    );
}
