//! `ReplayFrom` → `History` late-subscriber round-trip (#160, ADR-0072).
//!
//! A head that subscribed late asks for a session's content history from a seq
//! cursor; the runtime's history responder reads the persisted log and answers
//! with a single `CodingEvent::History` snapshot — content events past the
//! cursor, `correlation_id` echoed. Drives the responder end-to-end against a
//! pre-written log so the wiring (coding bus → log read → reply) is exercised,
//! not just the pure filter.

use std::time::Duration;

use entanglement_core::{OutEvent, SessionId};
use entanglement_runtime::session_store::{LogPayload, LogRecord};
use skutter::history::spawn_history_responder;
use skutter::protocol::{CodingBus, CodingEvent, CodingMsg};
use skutter::session_store::SessionStore;

fn out(sid: &SessionId, ev: OutEvent) -> LogRecord {
    LogRecord::new(sid.clone(), LogPayload::Out(ev))
}

#[tokio::test]
async fn replay_from_answers_with_content_after_cursor() {
    // A temp-dir store (#747): never the real data dir, and this test's
    // records never collide with another run's.
    let tmp = tempfile::tempdir().expect("temp dir");
    let store = SessionStore::at(tmp.path());
    let sid = SessionId::new("replay-root");

    // Persist a lifecycle event (no seq) plus three content events.
    for r in [
        out(
            &sid,
            OutEvent::SessionStarted {
                session: sid.clone(),
                parent: None,
                predecessor: None,
                agent: "build".into(),
                mode: "build".into(),
                model: None,
                root: true,
                ts: 0,
                user: None,
            },
        ),
        out(
            &sid,
            OutEvent::TextDelta {
                session: sid.clone(),
                seq: 1,
                text: "a".into(),
            },
        ),
        out(
            &sid,
            OutEvent::TextDelta {
                session: sid.clone(),
                seq: 2,
                text: "b".into(),
            },
        ),
        out(
            &sid,
            OutEvent::Done {
                session: sid.clone(),
                seq: 3,
            },
        ),
    ] {
        store.append(&sid, &r).expect("append record");
    }

    let bus = CodingBus::default();
    let mut sub = bus.subscribe();
    let responder = spawn_history_responder(&bus, store.clone());

    bus.send(CodingMsg::ReplayFrom {
        session: sid.clone(),
        correlation_id: "corr-1".into(),
        after_seq: 1,
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let ev = tokio::time::timeout_at(deadline, sub.recv())
            .await
            .expect("timed out waiting for History")
            .expect("broadcast closed");
        if let CodingEvent::History {
            correlation_id,
            session,
            events,
        } = ev
        {
            assert_eq!(correlation_id, "corr-1", "the request token is echoed back");
            assert_eq!(session, sid);
            // after_seq = 1 drops the SessionStarted (no seq) and the seq-1 delta,
            // keeping the seq-2 delta and the seq-3 Done in log order.
            assert_eq!(events.len(), 2, "got {events:?}");
            assert!(matches!(events[0], OutEvent::TextDelta { seq: 2, .. }));
            assert!(matches!(events[1], OutEvent::Done { seq: 3, .. }));
            break;
        }
    }
    responder.abort();
}
