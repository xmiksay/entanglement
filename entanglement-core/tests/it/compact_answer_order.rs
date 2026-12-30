//! Where a compaction request's answer lands (#1047, ADR-0274 §4): one the
//! source can no longer run is answered after its `Compacted` and before its
//! `SessionEnded`, which precedes everything its successor says; and one sent
//! to a closed id gets an `Error` + `Done`, like any compaction failure.

use std::time::Duration;

use entanglement_core::{ContentPart, InMsg, OutEvent, SessionId};

use crate::compact_with_prompt::{compact, engine_with, one_turn, Seen, NEW};

fn position(events: &[OutEvent], pred: impl Fn(&OutEvent) -> bool) -> usize {
    events
        .iter()
        .position(pred)
        .unwrap_or_else(|| panic!("no such event: {events:?}"))
}

/// A `Compact` stashed behind a turn that overflows: the source's tail runs
/// `Compacted` → the leftover's `Error` + `Done` → `SessionEnded`, all ahead of
/// the successor's `SessionStarted` on the one wire.
#[tokio::test]
async fn the_source_ends_before_its_successor_starts() {
    let seen = Seen::default();
    let holly = engine_with(&seen, None, Some(1), Some(4_000));
    let s1 = SessionId::new("s1");

    let mut sub = holly.subscribe();
    holly.send(InMsg::prompt(s1.clone(), "go")).await.unwrap();
    let mut events = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let ev = sub.recv().await.expect("bus open");
            let parked = matches!(ev, OutEvent::ToolExec { .. });
            events.push(ev);
            if parked {
                return;
            }
        }
    })
    .await
    .expect("the turn parked on its tool call");
    holly.send(compact(&s1, NEW)).await.unwrap();
    holly
        .send(InMsg::ToolResult {
            session: s1.clone(),
            request_id: "t1".into(),
            content: vec![ContentPart::text("x".repeat(14_000))],
            is_error: false,
            duration_ms: None,
            exit_code: None,
        })
        .await
        .unwrap();

    // Everything until the successor's turn is done.
    let mut successor: Option<SessionId> = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let ev = sub.recv().await.expect("bus open");
            if let OutEvent::SessionStarted {
                session,
                predecessor: Some(p),
                ..
            } = &ev
            {
                if *p == s1 {
                    successor = Some(session.clone());
                }
            }
            let done = successor.is_some()
                && matches!(&ev, OutEvent::Done { session, .. } if Some(session) == successor.as_ref());
            events.push(ev);
            if done {
                return;
            }
        }
    })
    .await
    .expect("the successor finished the turn");
    let successor = successor.expect("a successor");

    let on = |sid: &SessionId| {
        let sid = sid.clone();
        move |e: &OutEvent| e.session() == Some(&sid)
    };
    let compacted = position(&events, |e| {
        on(&s1)(e) && matches!(e, OutEvent::Compacted { .. })
    });
    let error = position(&events, |e| {
        on(&s1)(e) && matches!(e, OutEvent::Error { .. })
    });
    let ended = position(&events, |e| {
        on(&s1)(e) && matches!(e, OutEvent::SessionEnded { .. })
    });
    let started = position(&events, |e| {
        on(&successor)(e) && matches!(e, OutEvent::SessionStarted { .. })
    });
    assert!(
        compacted < error,
        "the answer follows Compacted: {events:?}"
    );
    assert!(
        matches!(&events[error + 1], OutEvent::Done { session, .. } if *session == s1),
        "a Done closes the answer: {events:?}"
    );
    assert!(error < ended, "{events:?}");
    assert!(ended < started, "the source ends first: {events:?}");
}

/// A compaction request to a closed id is refused with an `Error` and the
/// `Done` that closes its op — a `Compact` and a `Oneshot` alike; any other
/// frame keeps its bare `Error`.
#[tokio::test]
async fn a_compaction_sent_to_a_closed_id_is_answered_with_a_done() {
    let seen = Seen::default();
    let holly = engine_with(&seen, None, None, None);
    let s1 = SessionId::new("s1");
    one_turn(&holly, &s1, "hello").await;

    let mut sub = holly.subscribe();
    holly
        .send(InMsg::CloseSession {
            session: s1.clone(),
        })
        .await
        .unwrap();
    holly.send(compact(&s1, NEW)).await.unwrap();
    holly
        .send(InMsg::Oneshot {
            session: s1.clone(),
            op: "compact".into(),
            args: serde_json::json!({}),
        })
        .await
        .unwrap();
    holly.send(InMsg::prompt(s1.clone(), "late")).await.unwrap();

    // Two compactions answered (Error + Done each) and the prompt's Error.
    let mut kinds = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while kinds.len() < 5 {
            match sub.recv().await.expect("bus open") {
                OutEvent::Error { session, .. } if session == s1 => kinds.push("error"),
                OutEvent::Done { session, .. } if session == s1 => kinds.push("done"),
                _ => {}
            }
        }
    })
    .await
    .expect("every frame was answered");
    assert_eq!(kinds, ["error", "done", "error", "done", "error"]);
    // Nothing more: the prompt's refusal has no `Done`.
    tokio::time::sleep(Duration::from_millis(100)).await;
    while let Ok(ev) = sub.try_recv() {
        assert!(
            !matches!(ev, OutEvent::Done { ref session, .. } if *session == s1),
            "{ev:?}"
        );
    }
}
