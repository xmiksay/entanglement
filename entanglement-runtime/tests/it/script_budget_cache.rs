//! #1019: a binding's budget key (the run's remaining seconds) goes into
//! its input only as the call runs — grading, the card and the run's
//! approval cache see the input as the script made it, so an approved call
//! repeated after the clock ticked is not asked again.

use entanglement_core::{InMsg, OutEvent, Permission, SessionId};
use entanglement_runtime::attendance::Attendance;
use entanglement_runtime::script::ScriptLimits;
use entanglement_runtime::ToolRegistry;

use crate::attended_mode::{approve, card};
use crate::script_bindings::{output, script_call, spawn, table};
use crate::script_runs::Rec;
use crate::unattended_mode::{collect, done_text};

#[tokio::test]
async fn an_approved_budgeted_call_is_not_asked_again_as_the_clock_ticks() {
    let rec = Rec::default();
    let mut reg = ToolRegistry::new();
    reg.register(rec.clone());
    let script = r#"
        rec::go().await?;
        time::sleep(time::Duration::from_millis(1200)).await;
        rec::go().await?;
        "done""#;
    let attendance = Attendance::new();
    std::mem::forget(attendance.watch_all());
    let holly = spawn(
        reg,
        table(Permission::Ask, &["script"]),
        vec![
            script_call("r1", serde_json::json!({ "script": script, "timeout": 10 })),
            done_text(),
        ],
        ScriptLimits::default(),
        attendance,
    );
    let sid = SessionId::new("s1");
    let mut sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
    let rid = card(&mut sub, &sid).await;
    let after = holly.subscribe();
    holly.send(approve(&sid, &rid)).await.unwrap();
    let events = collect(after, &sid).await;
    assert_eq!(
        output(&events).as_deref(),
        Some(r#"=> "done""#),
        "{events:?}"
    );
    let cards = events
        .iter()
        .filter(|e| matches!(e, OutEvent::ToolRequest { .. }))
        .count();
    assert_eq!(cards, 0, "the repeat was asked again: {events:?}");
    let budgets = rec.0.lock().unwrap().clone();
    assert_eq!(budgets.len(), 2, "{budgets:?}");
    // Each run got the budget left as it ran: the second, a sleep later,
    // less than the first.
    assert!(budgets[1] < budgets[0], "{budgets:?}");
}
