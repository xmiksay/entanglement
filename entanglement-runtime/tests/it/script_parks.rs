//! #1019: a script parked on a nested card — the card's end is always
//! wire-visible (`ApprovalResolved`, ADR-0240), whether a `Stop`, a
//! background `kill` or a hibernate takes the run, and the park never
//! blocks the session's other frames.

use std::time::Duration;

use entanglement_core::{
    ApprovalOutcome, Holly, InMsg, OutEvent, PendingApproval, Permission, SessionId,
};
use entanglement_runtime::attendance::Attendance;
use entanglement_runtime::script::ScriptLimits;
use entanglement_runtime::script_ops::ScriptRegistry;
use entanglement_runtime::ToolRegistry;
use tokio::sync::broadcast::Receiver;

use crate::attended_mode::card;
use crate::script_bindings::{output, script_call, spawn_with_scripts, table, FetchDoc, WriteFile};
use crate::unattended_mode::{collect_for, done_text};

const WAIT: Duration = Duration::from_secs(5);
const WRITE_SCRIPT: &str = r#"fs::write("out.txt", "x").await?; "ok""#;

/// A watched build-like mode (scripts allowed, a write asks) running
/// `script`, in the background when `background`.
fn parking(background: bool, scripts: ScriptRegistry) -> (WriteFile, Holly) {
    let write = WriteFile::default();
    let mut reg = ToolRegistry::new();
    reg.register(FetchDoc);
    reg.register(write.clone());
    let input = serde_json::json!({ "script": WRITE_SCRIPT, "background": background });
    let attendance = Attendance::new();
    // Watched: the card waits for its approver instead of expiring.
    std::mem::forget(attendance.watch_all());
    let holly = spawn_with_scripts(
        reg,
        table(Permission::Ask, &["script", "fetch"]),
        vec![script_call("r1", input), done_text()],
        ScriptLimits::default(),
        attendance,
        scripts,
    );
    (write, holly)
}

/// The card `request_id`'s `ApprovalResolved` outcome.
async fn resolution(sub: &mut Receiver<OutEvent>, request_id: &str) -> ApprovalOutcome {
    loop {
        match tokio::time::timeout(WAIT, sub.recv()).await {
            Ok(Ok(OutEvent::ApprovalResolved {
                request_id: r,
                outcome,
                ..
            })) if r == request_id => return outcome,
            Ok(Ok(_)) => {}
            other => panic!("no ApprovalResolved for {request_id}: {other:?}"),
        }
    }
}

async fn list_pending(
    holly: &Holly,
    sub: &mut Receiver<OutEvent>,
    c: &str,
) -> Vec<PendingApproval> {
    holly
        .send_from_wire(InMsg::ListPending {
            correlation_id: c.into(),
            root: None,
        })
        .await
        .unwrap();
    loop {
        match tokio::time::timeout(WAIT, sub.recv()).await {
            Ok(Ok(OutEvent::PendingList {
                correlation_id,
                approvals,
            })) if correlation_id == c => return approvals,
            Ok(Ok(_)) => {}
            other => panic!("no PendingList for {c}: {other:?}"),
        }
    }
}

async fn list_questions(holly: &Holly, sub: &mut Receiver<OutEvent>, c: &str) -> usize {
    holly
        .send_from_wire(InMsg::ListQuestions {
            correlation_id: c.into(),
            session: None,
        })
        .await
        .unwrap();
    loop {
        match tokio::time::timeout(WAIT, sub.recv()).await {
            Ok(Ok(OutEvent::QuestionList {
                correlation_id,
                questions,
            })) if correlation_id == c => return questions.len(),
            Ok(Ok(_)) => {}
            other => panic!("no QuestionList for {c}: {other:?}"),
        }
    }
}

/// While the write's card waits, the session still answers its list
/// queries; a `Stop` then drops the run, ends the card `Stopped` and leaves
/// nothing pending — the write never happens and no output is owed.
#[tokio::test]
async fn stop_during_a_parked_approval_ends_the_card() {
    let (write, holly) = parking(false, ScriptRegistry::new());
    let sid = SessionId::new("s1");
    let mut sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
    let rid = card(&mut sub, &sid).await;
    let listed = list_pending(&holly, &mut sub, "p1").await;
    assert_eq!(listed.len(), 1, "the script's card is listed");
    assert_eq!(listed[0].request_id, rid);
    assert_eq!(list_questions(&holly, &mut sub, "q1").await, 0);
    let after = holly.subscribe();
    holly
        .send(InMsg::Stop {
            session: sid.clone(),
        })
        .await
        .unwrap();
    assert_eq!(resolution(&mut sub, &rid).await, ApprovalOutcome::Stopped);
    assert!(list_pending(&holly, &mut sub, "p2").await.is_empty());
    let events = collect_for(after, &sid, Duration::from_millis(300)).await;
    assert!(
        output(&events).is_none_or(|o| !o.contains("=> ")),
        "{events:?}"
    );
    assert!(
        write.0.lock().unwrap().is_empty(),
        "the write ran after Stop"
    );
}

/// A background script killed while its nested card waits: the card ends
/// `Stopped` on the wire and leaves the pending registry.
#[tokio::test]
async fn a_kill_during_a_parked_approval_ends_the_card() {
    let scripts = ScriptRegistry::new();
    let (write, holly) = parking(true, scripts.clone());
    let sid = SessionId::new("s1");
    let mut sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
    let rid = card(&mut sub, &sid).await;
    let handle = scripts
        .snapshot_ops(Some(&sid))
        .pop()
        .expect("the background script is listed")
        .handle;
    scripts.poll(&handle, &sid, true, 0).await.expect("kill");
    assert_eq!(resolution(&mut sub, &rid).await, ApprovalOutcome::Stopped);
    assert!(list_pending(&holly, &mut sub, "p1").await.is_empty());
    assert!(
        write.0.lock().unwrap().is_empty(),
        "the write ran after kill"
    );
}

/// A hibernate while a foreground script waits on its card: the card ends
/// `Stopped` (the turn's cards go with the session, ADR-0232), nothing is
/// left pending, and the run is dropped — a resume re-offers the parked
/// `script` call (at-least-once, like any parked `ToolExec`).
#[tokio::test]
async fn a_hibernate_during_a_parked_approval_ends_the_card() {
    let (write, holly) = parking(false, ScriptRegistry::new());
    let sid = SessionId::new("s1");
    let mut sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
    let rid = card(&mut sub, &sid).await;
    holly.hibernate(sid.clone()).await.unwrap();
    assert_eq!(resolution(&mut sub, &rid).await, ApprovalOutcome::Stopped);
    assert!(list_pending(&holly, &mut sub, "p1").await.is_empty());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        write.0.lock().unwrap().is_empty(),
        "the write ran after hibernate"
    );
}
