//! `EngineBuilder::skill_resolver` binds `load_skill` too (#998): with a
//! per-session resolver, `list_skills` and `load_skill` serve one session
//! the same skills, a changed selection shows on the next call of both, and
//! the resolver's `load_skill` replaces one already in the registry.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, InMsg, Llm, LlmRequest, LlmResponse, LlmStream, OutEvent, SessionId,
    ToolCall,
};
use entanglement_runtime::persistence::RecordSink;
use entanglement_runtime::policy::{Grade, PermissionResolver, ResolveCtx};
use entanglement_runtime::session_store::LogRecord;
use entanglement_runtime::skills::{LoadSkillTool, SkillMeta, SkillRegistry, SkillResolver};
use entanglement_runtime::{Engine, ToolRegistry};

fn call(id: &str, name: &str, input: &str) -> LlmResponse {
    LlmResponse {
        tool_calls: vec![ToolCall {
            id: id.into(),
            name: name.into(),
            input: input.into(),
            provider_meta: None,
        }],
        ..Default::default()
    }
}

/// Two turns: list then load `alpha`; after the selection changes, list
/// then load `beta`, then `alpha` again. The round counter is shared so the
/// script continues whether the engine reuses or rebuilds the backend.
struct Scripted(Arc<AtomicUsize>);

#[async_trait]
impl Llm for Scripted {
    async fn stream(&mut self, _req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        let load =
            |id: &str, name: &str| call(id, "load_skill", &format!(r#"{{"skill_name":"{name}"}}"#));
        let resp = match self.0.fetch_add(1, Ordering::SeqCst) {
            0 => call("l1", "list_skills", "{}"),
            1 => load("k1", "alpha"),
            3 => call("l2", "list_skills", "{}"),
            4 => load("k2", "beta"),
            5 => load("k3", "alpha"),
            _ => LlmResponse {
                text: "done".into(),
                ..Default::default()
            },
        };
        Ok(stream_from_response(resp))
    }
}

struct AllowAll;

#[async_trait]
impl PermissionResolver for AllowAll {
    async fn resolve(&self, _ctx: &ResolveCtx<'_>, _tool: &str, _input: &str) -> Grade {
        Grade::Allow
    }
}

struct NullSink;

impl RecordSink for NullSink {
    fn append(&self, _root: &SessionId, _record: &LogRecord) -> anyhow::Result<()> {
        Ok(())
    }
}

fn registry(name: &str) -> Arc<SkillRegistry> {
    let mut reg = SkillRegistry::default();
    reg.insert(SkillMeta::new(
        name,
        format!("{name} skill"),
        format!("{name} body"),
    ));
    Arc::new(reg)
}

/// One prompt on `sid`; its `ToolOutput`s by request id, with `is_error`.
async fn turn(engine: &Engine, sid: &SessionId) -> Vec<(String, String, bool)> {
    let mut events = engine.holly().subscribe();
    engine
        .holly()
        .send(InMsg::prompt(sid.clone(), "go"))
        .await
        .unwrap();
    let mut outputs = Vec::new();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("turn never finished")
            .expect("outbox closed");
        match ev {
            OutEvent::ToolOutput {
                request_id,
                output,
                is_error,
                ..
            } => outputs.push((request_id, output, is_error)),
            OutEvent::Done { session, .. } if &session == sid => return outputs,
            _ => {}
        }
    }
}

fn output<'a>(outs: &'a [(String, String, bool)], id: &str) -> (&'a str, bool) {
    outs.iter()
        .find(|(rid, ..)| rid == id)
        .map(|(_, out, err)| (out.as_str(), *err))
        .unwrap_or_else(|| panic!("no output for {id}: {outs:?}"))
}

#[tokio::test]
async fn list_skills_and_load_skill_follow_the_resolver() {
    let live = Arc::new(RwLock::new(registry("global")));
    // The registry already holds the global `load_skill` (skutter's
    // `LoadSkillTool::new`): the resolver's binding must replace it.
    let mut tools = ToolRegistry::new();
    tools.register(LoadSkillTool::new(live.clone()));
    let selection = Arc::new(Mutex::new(registry("alpha")));
    let selected = selection.clone();
    let resolver: SkillResolver =
        Arc::new(move |_: &SessionId| Some(selected.lock().unwrap().clone()));
    let rounds = Arc::new(AtomicUsize::new(0));
    let engine = Engine::builder(
        Arc::new(move || Box::new(Scripted(rounds.clone())) as Box<dyn Llm>),
        tools.shared(),
        Arc::new(AllowAll),
        Arc::new(NullSink),
    )
    .live_skills(live)
    .skill_resolver(resolver)
    .build()
    .expect("the default config is valid");
    let sid = SessionId::new("t:1");

    let first = turn(&engine, &sid).await;
    let (listed, _) = output(&first, "l1");
    assert!(
        listed.contains("alpha") && !listed.contains("global"),
        "{listed}"
    );
    let (loaded, is_error) = output(&first, "k1");
    assert!(!is_error && loaded.contains("alpha body"), "{loaded}");

    *selection.lock().unwrap() = registry("beta");
    let second = turn(&engine, &sid).await;
    let (listed, _) = output(&second, "l2");
    assert!(
        listed.contains("beta") && !listed.contains("alpha"),
        "{listed}"
    );
    let (loaded, is_error) = output(&second, "k2");
    assert!(!is_error && loaded.contains("beta body"), "{loaded}");
    let (_, is_error) = output(&second, "k3");
    assert!(
        is_error,
        "alpha left the selection, so load_skill refuses it"
    );

    engine.shutdown().await;
}
