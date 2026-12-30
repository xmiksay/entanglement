//! #1019: a hibernate or a process restart while a foreground script waits
//! on a nested card ends both cleanly in the log — the card's
//! `ApprovalResolved` and an error result for the `script` call — so a
//! resume answers the re-offered call instead of running the script from
//! the start again.

use std::time::Duration;

use entanglement_core::{ApprovalOutcome, Holly, InMsg, OutEvent, SessionId};
use entanglement_runtime::script_ops::ScriptRegistry;
use entanglement_runtime::tool_runner::ToolExecutorBuilder;
use tokio::sync::broadcast::Receiver;

use crate::attended_rejoin::next_of;
use crate::script_parks::{parking, parking_with, resolution};

type Log = Vec<(Option<InMsg>, OutEvent)>;

/// Prompt `sid` and record its log through the script's nested card.
async fn park(holly: &Holly, sub: &mut Receiver<OutEvent>, sid: &SessionId) -> (String, Log) {
    let prompt = InMsg::prompt(sid.clone(), "go");
    holly.send(prompt.clone()).await.unwrap();
    let mut log: Log = Vec::new();
    let mut inbound = Some(prompt);
    loop {
        let ev = next_of(sub, sid).await;
        let card = match &ev {
            OutEvent::ToolRequest { request_id, .. } => Some(request_id.clone()),
            _ => None,
        };
        log.push((inbound.take(), ev));
        if let Some(card) = card {
            assert_eq!(card, "r1:script:write");
            return (card, log);
        }
    }
}

/// `sid`'s events up to the `script` call's result, which it returns.
async fn until_answered(
    sub: &mut Receiver<OutEvent>,
    sid: &SessionId,
) -> (Vec<OutEvent>, OutEvent) {
    let mut seen = Vec::new();
    loop {
        let ev = next_of(sub, sid).await;
        if matches!(&ev, OutEvent::ToolOutput { request_id, .. } if request_id == "r1") {
            return (seen, ev);
        }
        seen.push(ev);
    }
}

fn assert_interrupted(before: &[OutEvent], answer: &OutEvent) {
    let OutEvent::ToolOutput {
        output, is_error, ..
    } = answer
    else {
        unreachable!()
    };
    assert!(*is_error, "{output}");
    assert!(output.contains("interrupted"), "{output}");
    assert!(
        !before
            .iter()
            .any(|e| matches!(e, OutEvent::ToolRequest { .. })),
        "the re-offer ran the script again: {before:?}"
    );
}

/// Hibernate, then resume from the full log (what an embedder's store
/// holds, the card's `ApprovalResolved` included): the re-offered call is
/// answered with the error, never run — the write never happens.
#[tokio::test]
async fn a_hibernate_answers_the_script_on_resume_instead_of_rerunning_it() {
    let (write, holly) = parking(false, ScriptRegistry::new());
    let sid = SessionId::new("s1");
    let mut sub = holly.subscribe();
    let (card, mut log) = park(&holly, &mut sub, &sid).await;
    holly.hibernate(sid.clone()).await.unwrap();
    loop {
        let ev = next_of(&mut sub, &sid).await;
        let end = matches!(&ev, OutEvent::ApprovalResolved { request_id, outcome, .. }
            if *request_id == card && *outcome == ApprovalOutcome::Stopped);
        log.push((None, ev));
        if end {
            break;
        }
    }
    holly.resume(sid.clone(), log).await.unwrap();
    let (before, answer) = until_answered(&mut sub, &sid).await;
    assert_interrupted(&before, &answer);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(write.0.lock().unwrap().is_empty(), "the write ran");
}

/// The in-process mark alone (a log that never recorded the nested card —
/// a lazily loaded session replays no `Resume` the executor sees) still
/// answers the re-offer.
#[tokio::test]
async fn a_hibernated_run_is_marked_in_process() {
    let (write, holly) = parking(false, ScriptRegistry::new());
    let sid = SessionId::new("s1");
    let mut sub = holly.subscribe();
    let (card, log) = park(&holly, &mut sub, &sid).await;
    holly.hibernate(sid.clone()).await.unwrap();
    assert_eq!(resolution(&mut sub, &card).await, ApprovalOutcome::Stopped);
    // The run unwinds on its own task right behind the card.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let log: Log = log
        .into_iter()
        .filter(|(_, ev)| !matches!(ev, OutEvent::ToolRequest { .. }))
        .collect();
    holly.resume(sid.clone(), log).await.unwrap();
    let (before, answer) = until_answered(&mut sub, &sid).await;
    assert_interrupted(&before, &answer);
    assert!(write.0.lock().unwrap().is_empty(), "the write ran");
}

/// A restart: a fresh engine resumes the log of a process that died with
/// the card up. The resumed call is answered with the error, and the card
/// the log left open ends `Stopped` on the wire.
#[tokio::test]
async fn a_restart_answers_the_script_and_ends_its_dangling_card() {
    restart_answers(|b| b).await;
}

/// #1029: the same restart with the `script` tool turned off — the
/// re-offered call still gets the interrupted error (not "unknown tool")
/// and the dangling card still ends `Stopped`.
#[tokio::test]
async fn a_restart_with_script_off_answers_and_ends_the_dangling_card() {
    restart_answers(|b| b.script(false)).await;
}

async fn restart_answers(configure: impl FnOnce(ToolExecutorBuilder) -> ToolExecutorBuilder) {
    let sid = SessionId::new("s1");
    let (first_write, first) = parking(false, ScriptRegistry::new());
    let mut first_sub = first.subscribe();
    let (card, log) = park(&first, &mut first_sub, &sid).await;

    let (write, holly) = parking_with(false, ScriptRegistry::new(), configure);
    let mut sub = holly.subscribe();
    holly.resume(sid.clone(), log).await.unwrap();
    let (before, answer) = until_answered(&mut sub, &sid).await;
    assert_interrupted(&before, &answer);
    assert!(
        before.iter().any(|e| matches!(e,
            OutEvent::ApprovalResolved { request_id, outcome: ApprovalOutcome::Stopped, .. }
                if *request_id == card)),
        "the dangling card was not ended: {before:?}"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(write.0.lock().unwrap().is_empty(), "the write ran");
    assert!(first_write.0.lock().unwrap().is_empty());
}

/// #1025: a prefix cut mid-`script` resumed as a copy into a fresh id —
/// the copy re-offers the source's call under its own id, and the executor
/// answers it interrupted there too rather than running the script again.
#[tokio::test]
async fn a_copy_answers_the_sources_interrupted_script() {
    let sid = SessionId::new("s1");
    let (first_write, first) = parking(false, ScriptRegistry::new());
    let mut first_sub = first.subscribe();
    let (_, log) = park(&first, &mut first_sub, &sid).await;

    let (write, holly) = parking(false, ScriptRegistry::new());
    let mut sub = holly.subscribe();
    let copy = SessionId::new("copy");
    holly.resume_copy(copy.clone(), log).await.unwrap();
    let (before, answer) = until_answered(&mut sub, &copy).await;
    assert_interrupted(&before, &answer);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(write.0.lock().unwrap().is_empty(), "the write ran");
    assert!(first_write.0.lock().unwrap().is_empty());
}
