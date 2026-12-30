use entanglement_core::{AgentState, ApprovalOutcome, OutEvent, SessionId};

use super::scan;

fn sid() -> SessionId {
    SessionId::new("s")
}

fn exec(rid: &str, tool: &str) -> OutEvent {
    OutEvent::ToolExec {
        session: sid(),
        seq: 0,
        request_id: rid.into(),
        tool: tool.into(),
        input: "{}".into(),
        agent: "general".into(),
        envelope: None,
        workdir: None,
    }
}

fn card(rid: &str) -> OutEvent {
    OutEvent::ToolRequest {
        session: sid(),
        seq: 0,
        request_id: rid.into(),
        tool: "write (script)".into(),
        input: "{}".into(),
        reason: None,
        scopes: Vec::new(),
        detached: false,
    }
}

fn resolved(rid: &str) -> OutEvent {
    OutEvent::ApprovalResolved {
        session: sid(),
        seq: 0,
        request_id: rid.into(),
        outcome: ApprovalOutcome::Stopped,
    }
}

fn output(rid: &str) -> OutEvent {
    OutEvent::ToolOutput {
        session: sid(),
        seq: 0,
        request_id: rid.into(),
        tool: "script".into(),
        output: "=> 1".into(),
        content: Vec::new(),
        is_error: false,
        duration_ms: None,
        exit_code: None,
        envelope: None,
    }
}

fn found(events: &[OutEvent]) -> Vec<(String, Vec<String>)> {
    let mut found: Vec<_> = scan(events.iter())
        .into_iter()
        .map(|((_, rid), cards)| (rid, cards))
        .collect();
    found.sort();
    found
}

#[test]
fn a_pending_script_with_a_nested_card_was_started() {
    let events = [exec("r1", "script"), card("r1:script:write")];
    assert_eq!(
        found(&events),
        [("r1".to_string(), vec!["r1:script:write".to_string()])]
    );
    // Its card ended (a hibernate's unwind): started, nothing to end.
    let events = [
        exec("r1", "script"),
        card("r1:script:write"),
        resolved("r1:script:write"),
        exec("r1", "script"),
    ];
    assert_eq!(found(&events), [("r1".to_string(), Vec::new())]);
}

#[test]
fn an_unstarted_answered_or_cancelled_call_is_not_interrupted() {
    // Waiting on its launch card only: never started.
    assert!(found(&[exec("r1", "script"), card("r1")]).is_empty());
    // Answered.
    let events = [exec("r1", "script"), card("r1:script:write"), output("r1")];
    assert!(found(&events).is_empty());
    // A turn a `Stop` cancelled.
    let done = OutEvent::Status {
        session: sid(),
        state: AgentState::Done,
    };
    assert!(found(&[exec("r1", "script"), card("r1:script:write"), done]).is_empty());
    // Not a script.
    assert!(found(&[exec("r1", "bash"), card("r1:script:write")]).is_empty());
}
