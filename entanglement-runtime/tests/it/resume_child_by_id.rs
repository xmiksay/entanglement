//! Resuming a sub-agent by its own id from its root's log (#1025): a live
//! tree logs through the persistence tap into an embedder-style sink keyed by
//! root, a whole root turn landing inside a sub-agent's. A fresh engine's `SessionLoader`
//! then maps the child (or grandchild) id to its root's rows and hands back
//! `pair_records` of them; the resumed session must send the model exactly
//! the context the live one did.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use entanglement_core::{
    content_text, stream_from_response, EngineConfig, Holly, InMsg, Llm, LlmRequest, LlmResponse,
    LlmStream, Message, MessageRole, OutEvent, SessionId, SessionLoader, UnknownSession,
};
use entanglement_runtime::persistence::{spawn_persistence_subscriber_with_sink, RecordSink};
use entanglement_runtime::session_store::{pair_records, LogPayload, LogRecord};
use tokio::sync::Semaphore;

use crate::eventually;

/// Every model request, by the session (`cache_key`) that sent it.
type Requests = Arc<Mutex<Vec<(String, Vec<Message>)>>>;
/// What the sink stored: each record beside the root it was appended under.
type Rows = Arc<Mutex<Vec<(SessionId, LogRecord)>>>;

fn last_user(messages: &[Message]) -> String {
    messages
        .iter()
        .rev()
        .find(|m| m.role == MessageRole::User)
        .map(|m| content_text(&m.content))
        .unwrap_or_default()
}

/// Answers `ack <last user text>`; a turn whose prompt says `slow` waits for
/// a `gate` permit first, so the test can run a root turn inside it.
struct TreeLlm {
    requests: Requests,
    gate: Arc<Semaphore>,
}

#[async_trait]
impl Llm for TreeLlm {
    async fn stream(&mut self, req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        let asked = last_user(req.messages);
        let who = req.cache_key.unwrap_or_default().to_string();
        self.requests
            .lock()
            .unwrap()
            .push((who, req.messages.to_vec()));
        if asked.contains("slow") {
            self.gate.acquire().await?.forget();
        }
        Ok(stream_from_response(LlmResponse {
            text: format!("ack {asked}"),
            ..Default::default()
        }))
    }
}

struct RootSink(Rows);

impl RecordSink for RootSink {
    fn append(&self, root: &SessionId, record: &LogRecord) -> anyhow::Result<()> {
        self.0.lock().unwrap().push((root.clone(), record.clone()));
        Ok(())
    }
}

/// The documented loader: find the root the id's records went to, return
/// that root's whole log, paired.
struct RootLoader(Vec<(SessionId, LogRecord)>);

#[async_trait]
impl SessionLoader for RootLoader {
    async fn load(&self, id: &SessionId) -> anyhow::Result<Option<Vec<(Option<InMsg>, OutEvent)>>> {
        let Some((root, _)) = self.0.iter().find(|(_, r)| &r.session == id) else {
            return Ok(None);
        };
        let log: Vec<LogRecord> = self
            .0
            .iter()
            .filter(|(r, _)| r == root)
            .map(|(_, rec)| rec.clone())
            .collect();
        Ok(Some(pair_records(&log)))
    }
}

fn engine(requests: &Requests, gate: &Arc<Semaphore>, unknown: UnknownSession) -> Holly {
    let (requests, gate) = (requests.clone(), gate.clone());
    Holly::spawn(EngineConfig {
        llm_factory: Arc::new(move || {
            Box::new(TreeLlm {
                requests: requests.clone(),
                gate: gate.clone(),
            }) as Box<dyn Llm>
        }),
        agents: crate::agents(),
        unknown_session: unknown,
        ..EngineConfig::default()
    })
}

fn spawn(child: &SessionId, parent: &SessionId, prompt: &str) -> InMsg {
    InMsg::Spawn {
        session: child.clone(),
        parent: Some(parent.clone()),
        predecessor: None,
        agent: "general".into(),
        prompt: prompt.into(),
        user: None,
        model: None,
        mode: None,
        workdir: None,
    }
}

/// How many `Done`s of `sid` the sink holds.
fn dones(rows: &Rows, sid: &SessionId) -> usize {
    rows.lock()
        .unwrap()
        .iter()
        .filter(|(_, r)| matches!(&r.payload, LogPayload::Out(OutEvent::Done { session, .. }) if session == sid))
        .count()
}

async fn until_dones(rows: &Rows, sid: &SessionId, n: usize) {
    assert!(
        eventually(|| dones(rows, sid) >= n).await,
        "{sid} never logged {n} Done(s)"
    );
}

/// The newest request `sid` sent, once one asking `asked` exists.
async fn request_of(requests: &Requests, sid: &SessionId, asked: &str) -> Vec<Message> {
    let found = || {
        requests
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(who, m)| who == &sid.0 && last_user(m) == asked)
            .map(|(_, m)| m.clone())
    };
    assert!(
        eventually(|| found().is_some()).await,
        "{sid} never asked `{asked}`"
    );
    found().expect("checked above")
}

/// `(role, text)` per message: what the model is told, in order.
fn transcript(messages: &[Message]) -> Vec<(MessageRole, String)> {
    messages
        .iter()
        .map(|m| (m.role, content_text(&m.content)))
        .collect()
}

/// A live root → kid → grand tree whose log interleaves a root turn inside
/// a kid turn. Returns the sink's rows as of the end of
/// that history, plus the live kid's and grandchild's next context.
async fn live_tree(
    ids: (&SessionId, &SessionId, &SessionId),
) -> (Vec<(SessionId, LogRecord)>, Vec<Message>, Vec<Message>) {
    let (root, kid, grand) = ids;
    let (requests, gate, rows): (Requests, _, Rows) = (
        Requests::default(),
        Arc::new(Semaphore::new(0)),
        Rows::default(),
    );
    let holly = engine(&requests, &gate, UnknownSession::SpawnBlank);
    let _tap = spawn_persistence_subscriber_with_sink(&holly, Arc::new(RootSink(rows.clone())));

    holly.send(InMsg::prompt(root.clone(), "r1")).await.unwrap();
    until_dones(&rows, root, 1).await;
    holly.send(spawn(kid, root, "slow k1")).await.unwrap();
    request_of(&requests, kid, "slow k1").await;
    // A whole root turn lands inside the kid's (parked on the gate).
    holly.send(InMsg::prompt(root.clone(), "r2")).await.unwrap();
    until_dones(&rows, root, 2).await;
    gate.add_permits(1);
    until_dones(&rows, kid, 1).await;
    holly.send(InMsg::prompt(kid.clone(), "k2")).await.unwrap();
    until_dones(&rows, kid, 2).await;
    holly.send(spawn(grand, kid, "g1")).await.unwrap();
    until_dones(&rows, grand, 1).await;

    let history = rows.lock().unwrap().clone();
    holly
        .send(InMsg::prompt(kid.clone(), "probe"))
        .await
        .unwrap();
    let live_kid = request_of(&requests, kid, "probe").await;
    holly
        .send(InMsg::prompt(grand.clone(), "probe"))
        .await
        .unwrap();
    let live_grand = request_of(&requests, grand, "probe").await;
    (history, live_kid, live_grand)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_and_a_grandchild_resume_by_their_own_ids() {
    let (root, kid, grand) = (
        SessionId::new("tree-root"),
        SessionId::new("tree-kid"),
        SessionId::new("tree-grand"),
    );
    let (history, live_kid, live_grand) = live_tree((&root, &kid, &grand)).await;
    let ack = |t: &str| (MessageRole::Assistant, format!("ack {t}"));
    let user = |t: &str| (MessageRole::User, t.to_string());
    // The kid's own story, none of the root's turns in it.
    assert_eq!(
        transcript(&live_kid),
        vec![
            user("slow k1"),
            ack("slow k1"),
            user("k2"),
            ack("k2"),
            user("probe")
        ]
    );

    // The kid, resumed by its id on a fresh engine.
    let requests = Requests::default();
    let gate = Arc::new(Semaphore::new(0));
    let loader = Arc::new(RootLoader(history.clone()));
    let holly = engine(&requests, &gate, UnknownSession::Resume(loader.clone()));
    holly
        .send(InMsg::prompt(kid.clone(), "probe"))
        .await
        .unwrap();
    let resumed = request_of(&requests, &kid, "probe").await;
    assert_eq!(transcript(&resumed), transcript(&live_kid));
    assert!(!holly.is_live(&root), "the root stays down");
    assert!(
        holly.is_live(&grand),
        "the kid's live sub-tree comes back with it"
    );

    // The grandchild alone: both ancestors stay down, its lineage intact.
    let requests = Requests::default();
    let holly = engine(&requests, &gate, UnknownSession::Resume(loader));
    holly
        .send(InMsg::prompt(grand.clone(), "probe"))
        .await
        .unwrap();
    let resumed = request_of(&requests, &grand, "probe").await;
    assert_eq!(transcript(&resumed), transcript(&live_grand));
    assert_eq!(
        transcript(&resumed),
        vec![user("g1"), ack("g1"), user("probe")]
    );
    assert!(!holly.is_live(&root) && !holly.is_live(&kid));
    let info = holly.session_info(&grand).expect("the grandchild is live");
    assert_eq!(info.parent, Some(kid.clone()));
}
