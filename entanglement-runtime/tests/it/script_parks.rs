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
use entanglement_runtime::tool_runner::ToolExecutorBuilder;
use entanglement_runtime::ToolRegistry;
use tokio::sync::broadcast::Receiver;

use crate::attended_mode::{approve, card};
use crate::script_bindings::{
    build, output, script_call, spawn_with_scripts, table, FetchDoc, WriteFile,
};
use crate::unattended_mode::{ask_user_call, collect, collect_for, done_text};

const WAIT: Duration = Duration::from_secs(5);
const WRITE_SCRIPT: &str = r#"fs::write("out.txt", "x").await?; "ok""#;

/// A watched build-like mode (scripts allowed, a write asks) running
/// `script`, in the background when `background`.
pub(crate) fn parking(background: bool, scripts: ScriptRegistry) -> (WriteFile, Holly) {
    parking_with(background, scripts, |b| b)
}

/// [`parking`] with `configure` applied to the executor builder.
pub(crate) fn parking_with(
    background: bool,
    scripts: ScriptRegistry,
    configure: impl FnOnce(ToolExecutorBuilder) -> ToolExecutorBuilder,
) -> (WriteFile, Holly) {
    let write = WriteFile::default();
    let mut reg = ToolRegistry::new();
    reg.register(FetchDoc);
    reg.register(write.clone());
    let input = serde_json::json!({ "script": WRITE_SCRIPT, "background": background });
    let attendance = Attendance::new();
    // Watched: the card waits for its approver instead of expiring.
    std::mem::forget(attendance.watch_all());
    let holly = build(
        reg,
        table(Permission::Ask, &["script", "fetch"]),
        vec![script_call("r1", input), done_text()],
        ScriptLimits::default(),
        attendance,
        scripts,
        configure,
    );
    (write, holly)
}

/// The card `request_id`'s `ApprovalResolved` outcome.
pub(crate) async fn resolution(sub: &mut Receiver<OutEvent>, request_id: &str) -> ApprovalOutcome {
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
/// left pending, and the run is dropped — a resume answers the re-offered
/// `script` call with an error instead of running it again
/// (`script_interrupted`).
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

/// A batch of a `script` call parked on its nested card and an `ask_user`
/// call: the question is asked and answered while the card waits — a
/// parked card never blocks the session's other frames — and the card's
/// approval then finishes the script.
#[tokio::test]
async fn an_ask_user_answer_lands_while_a_script_card_waits() {
    let write = WriteFile::default();
    let mut reg = ToolRegistry::new();
    reg.register(write.clone());
    let attendance = Attendance::new();
    std::mem::forget(attendance.watch_all());
    let mut batch = script_call("r1", serde_json::json!({ "script": WRITE_SCRIPT }));
    batch
        .tool_calls
        .extend(ask_user_call("q1", QUESTION).tool_calls);
    let holly = spawn_with_scripts(
        reg,
        table(Permission::Ask, &["script"]),
        vec![batch, done_text()],
        ScriptLimits::default(),
        attendance,
        ScriptRegistry::new(),
    );
    let sid = SessionId::new("s1");
    let mut sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
    let (mut card_id, mut question) = (None, None);
    while card_id.is_none() || question.is_none() {
        match tokio::time::timeout(WAIT, sub.recv()).await {
            Ok(Ok(OutEvent::ToolRequest { request_id, .. })) => card_id = Some(request_id),
            Ok(Ok(OutEvent::UserQuestion { request_id, .. })) => question = Some(request_id),
            Ok(Ok(_)) => {}
            other => panic!("no card and question: {other:?}"),
        }
    }
    let card_id = card_id.unwrap();
    holly
        .send(InMsg::answer_question(
            sid.clone(),
            question.unwrap(),
            vec![vec!["A".into()]],
        ))
        .await
        .unwrap();
    loop {
        match tokio::time::timeout(WAIT, sub.recv()).await {
            Ok(Ok(OutEvent::ToolOutput { request_id, .. })) if request_id == "q1" => break,
            Ok(Ok(OutEvent::ToolOutput { request_id, .. })) if request_id == "r1" => {
                panic!("the script finished before its card was answered")
            }
            Ok(Ok(_)) => {}
            other => panic!("the answer never landed: {other:?}"),
        }
    }
    let listed = list_pending(&holly, &mut sub, "p1").await;
    assert_eq!(listed.len(), 1, "the card still waits");
    assert!(write.0.lock().unwrap().is_empty());
    let after = holly.subscribe();
    holly.send(approve(&sid, &card_id)).await.unwrap();
    let events = collect(after, &sid).await;
    assert_eq!(output(&events).as_deref(), Some(r#"=> "ok""#), "{events:?}");
    assert_eq!(write.0.lock().unwrap().len(), 1);
}

const QUESTION: &str =
    r#"{"questions":[{"question":"Which?","options":[{"label":"A"},{"label":"B"}]}]}"#;
