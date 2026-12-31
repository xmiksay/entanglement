//! #1027: a sub-agent torn off between its `SessionStarted` and its
//! start-up `ModeChanged` (a crash; no gap tombstone marks a torn tail) must
//! not make the whole conversation unresumable: `skutter`'s resume brings
//! the root back in its recorded mode, with that child left down.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, EngineConfig, Holly, InMsg, Llm, LlmRequest, LlmResponse, LlmStream,
    OutEvent, SessionId,
};
use skutter::session_store::{check_for_resume, read_path, resume_with_mode};

struct DoneLlm;
#[async_trait]
impl Llm for DoneLlm {
    async fn stream(&mut self, _req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        Ok(stream_from_response(LlmResponse {
            text: "done".into(),
            tool_calls: vec![],
            ..Default::default()
        }))
    }
}

fn line(ts: u64, session: &str, payload: &str) -> String {
    format!(r#"{{"ts":{ts},"session":"root","payload":{{"direction":"out",{payload}}}}}"#)
        .replace("SID", session)
}

/// A `plan` root with a live `sib` that recorded its mode and a live `kid`
/// whose log ends right after its start.
fn log() -> String {
    let started = |ts, sid: &str, parent: &str| {
        let root = parent == "null";
        let parent = if root {
            "null".to_string()
        } else {
            format!(r#""{parent}""#)
        };
        line(
            ts,
            sid,
            &format!(
                r#""kind":"session_started","session":"SID","parent":{parent},"agent":"general","model":null,"root":{root},"ts":{ts}"#
            ),
        )
    };
    let mode = |ts, sid: &str| {
        line(
            ts,
            sid,
            r#""kind":"mode_changed","session":"SID","mode":"plan""#,
        )
    };
    [
        started(1, "root", "null"),
        mode(2, "root"),
        started(3, "sib", "root"),
        mode(4, "sib"),
        started(5, "kid", "root"),
    ]
    .join("\n")
}

#[tokio::test]
async fn a_torn_off_child_stays_down_and_its_root_resumes() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let path = tmp.path().join("log.jsonl");
    std::fs::write(&path, log()).unwrap();
    let records = read_path(&path).expect("load");

    let agents = skutter::agents::built_in_registry().expect("built-in agents");
    let check = check_for_resume(&records, |n| agents.get(n).is_some()).expect("resumable");
    let (root, sib, kid) = (
        SessionId::new("root"),
        SessionId::new("sib"),
        SessionId::new("kid"),
    );
    assert_eq!(check.down, std::slice::from_ref(&kid));
    let holly = Holly::spawn(EngineConfig {
        llm_factory: Arc::new(|| Box::new(DoneLlm) as Box<dyn Llm>),
        agents,
        ..EngineConfig::default()
    });

    let mut sub = holly.subscribe();
    resume_with_mode(&holly, &root, &records, &check, false, None)
        .await
        .expect("resume");
    // A turn on each is the barrier: its inbox is FIFO, so its start-up
    // `ModeChanged` precedes that turn's `Done`.
    for sid in [&root, &sib] {
        holly
            .send(InMsg::prompt(sid.clone(), "go"))
            .await
            .expect("prompt");
    }

    let (mut root_mode, mut sib_mode, mut kid_refused) = (None, None, false);
    let mut done = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let ev = tokio::time::timeout_at(deadline, sub.recv())
            .await
            .expect("a turn never finished")
            .expect("broadcast closed");
        match ev {
            OutEvent::ModeChanged { session, mode } if session == root => root_mode = Some(mode),
            OutEvent::ModeChanged { session, mode } if session == sib => sib_mode = Some(mode),
            OutEvent::Error {
                session, message, ..
            } if session == kid => {
                assert!(message.contains("holds no `ModeChanged`"), "{message}");
                kid_refused = true;
            }
            OutEvent::Error {
                session, message, ..
            } => panic!("`{session}` failed: {message}"),
            OutEvent::Done { session, .. } if session == root || session == sib => {
                done += 1;
                if done == 2 {
                    break;
                }
            }
            _ => {}
        }
    }
    assert_eq!(root_mode.as_deref(), Some("plan"));
    assert_eq!(sib_mode.as_deref(), Some("plan"));
    assert!(kid_refused, "core's cascade refuses the child too");
    assert!(!holly.is_live(&kid));
    assert!(holly.is_live(&sib));
}
