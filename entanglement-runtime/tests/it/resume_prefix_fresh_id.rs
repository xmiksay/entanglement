//! The documented truncate policy (`resumable_prefix`): a root log cut at its
//! first hole is resumed into a **fresh** session id, which comes back as a
//! copy of the log's root — its sub-agents' turns stay out — rather than
//! being refused as a log that never starts the id (#1025).

use std::sync::Arc;

use entanglement_core::{InMsg, MessageRole, SessionId, UnknownSession};
use entanglement_runtime::session_store::{pair_records, resumable_prefix, LogPayload, LogRecord};
use tokio::sync::Semaphore;

use crate::resume_child_by_id::{engine, live_tree, request_of, transcript, Requests};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_truncated_prefix_resumes_into_a_fresh_id() {
    let (root, kid, grand) = (
        SessionId::new("cut-root"),
        SessionId::new("cut-kid"),
        SessionId::new("cut-grand"),
    );
    let (history, _, _) = live_tree((&root, &kid, &grand)).await;
    let mut rows: Vec<LogRecord> = history
        .into_iter()
        .filter(|(r, _)| r == &root)
        .map(|(_, rec)| rec)
        .collect();
    rows.push(LogRecord::new(root.clone(), LogPayload::Gap { dropped: 3 }));
    let prefix = resumable_prefix(rows.into_iter().map(Ok::<_, ()>));
    assert!(prefix.truncated());

    let (requests, gate) = (Requests::default(), Arc::new(Semaphore::new(0)));
    let holly = engine(&requests, &gate, UnknownSession::SpawnBlank);
    let fresh = SessionId::new("cut-copy");
    holly
        .resume(fresh.clone(), pair_records(&prefix.records))
        .await
        .unwrap();
    holly
        .send(InMsg::prompt(fresh.clone(), "probe"))
        .await
        .unwrap();
    let ack = |t: &str| (MessageRole::Assistant, format!("ack {t}"));
    let user = |t: &str| (MessageRole::User, t.to_string());
    assert_eq!(
        transcript(&request_of(&requests, &fresh, "probe").await),
        vec![user("r1"), ack("r1"), user("r2"), ack("r2"), user("probe")]
    );
    let info = holly.session_info(&fresh).expect("the copy is live");
    assert_eq!(info.parent, None, "a copy of the root is a root");
    assert!(!holly.is_live(&root) && !holly.is_live(&kid));
}
