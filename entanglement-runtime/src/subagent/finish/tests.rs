use std::time::Duration as Elapsed;

use entanglement_core::EngineConfig;

use super::*;

fn complete(tx: &tokio::sync::watch::Sender<AgentStatus>) {
    tx.send(AgentStatus::Complete {
        answer: "done".into(),
        elapsed: Elapsed::ZERO,
    })
    .unwrap();
}

fn finisher(policy: FinishedSubagent) -> Finisher {
    Finisher::new(policy, JobRegistry::new(), ScriptRegistry::new())
}

/// A running sub-agent anywhere under the child keeps it; once every one
/// of them answered, the child is quiet.
#[tokio::test]
async fn a_running_grandchild_keeps_its_ancestors_busy() {
    let reg = AgentRegistry::default();
    let (root, kid, grand) = (
        SessionId::new("root"),
        SessionId::new("kid"),
        SessionId::new("grand"),
    );
    let (kid_tx, _) = reg.register(kid.clone(), root.clone(), "general".into());
    let (grand_tx, _) = reg.register(grand.clone(), kid.clone(), "general".into());
    complete(&kid_tx);
    let f = finisher(FinishedSubagent::Hibernate);
    assert!(f.busy_under(&reg, &kid), "its sub-agent still runs");
    assert!(f.busy_under(&reg, &root), "busy two levels down");
    complete(&grand_tx);
    assert!(!f.busy_under(&reg, &kid));
    assert!(!f.busy_under(&reg, &grand), "a leaf with no work");
}

/// Settling never touches a session the engine no longer holds, and
/// `Keep` or an unsettled wait never retires anything.
#[tokio::test]
async fn settle_leaves_unsettled_kept_and_gone_children_alone() {
    let holly = Holly::spawn(EngineConfig::default());
    let reg = AgentRegistry::default();
    let (parent, child) = (SessionId::new("p"), SessionId::new("c"));
    let (tx, _) = reg.register(child.clone(), parent.clone(), "general".into());
    complete(&tx);
    finisher(FinishedSubagent::Close)
        .settle(&holly, &reg, None)
        .await;
    finisher(FinishedSubagent::Keep)
        .settle(&holly, &reg, Some(&child))
        .await;
    // Not live in this engine: nothing to tear down, nothing marked.
    finisher(FinishedSubagent::Close)
        .settle(&holly, &reg, Some(&child))
        .await;
    assert!(matches!(
        reg.begin_send(&parent, &child, false),
        crate::agent_registry::SendOutcome::Ok(..)
    ));
}

#[test]
fn keep_is_the_default_and_resuming_is_opt_in() {
    assert_eq!(FinishedSubagent::default(), FinishedSubagent::Keep);
    let f = Finisher::keep();
    assert!(!f.resumes_hibernated());
    assert!(f.resuming(true).resumes_hibernated());
}

/// #1026: a held child's gate blocks only that child; the last holder out
/// prunes it.
#[tokio::test]
async fn gates_are_per_child_and_pruned() {
    let f = Finisher::keep();
    let (a, b) = (SessionId::new("a"), SessionId::new("b"));
    let held = f.order(&a).await;
    let other = tokio::time::timeout(Elapsed::from_secs(1), f.order(&b))
        .await
        .expect("another child's gate is free");
    assert!(
        tokio::time::timeout(Elapsed::from_millis(50), f.order(&a))
            .await
            .is_err(),
        "the same child's gate waits"
    );
    drop(other);
    assert_eq!(f.gates.len(), 1, "b's gate pruned");
    drop(held);
    assert_eq!(f.gates.len(), 0, "a's gate pruned");
    drop(f.order(&a).await);
    assert_eq!(f.gates.len(), 0);
}

/// #1026 review: a waiter whose await is cancelled after the holder left
/// is the last one on the gate, and still prunes it.
#[tokio::test]
async fn a_cancelled_waiter_prunes_its_gate() {
    use std::future::Future;
    use std::task::{Context, Waker};

    let f = Finisher::keep();
    let a = SessionId::new("a");
    let held = f.order(&a).await;
    let mut waiter = Box::pin(f.order(&a));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(waiter.as_mut().poll(&mut cx).is_pending(), "a is held");
    drop(held);
    assert_eq!(f.gates.len(), 1, "the waiter still awaits it");
    drop(waiter);
    assert_eq!(f.gates.len(), 0, "the cancelled waiter pruned it");
}
