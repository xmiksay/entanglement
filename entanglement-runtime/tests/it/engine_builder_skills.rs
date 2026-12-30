//! `EngineBuilder::skill_resolver` serves `load_skill` too (#998): with a
//! per-session resolver, `list_skills` and `load_skill` serve one session
//! the same skills, a refreshed selection shows on the next call of both, the
//! executor's `load_skill` wins over one already in the registry — at
//! dispatch, on the advertised surface (ADR-0266) and in the workdir
//! rewrite of its path arguments — and two engines
//! sharing one registry each keep their own resolver — the registry is never
//! written.

use std::borrow::Cow;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{
    content_text, stream_from_response, InMsg, Llm, LlmRequest, LlmResponse, LlmStream,
    MessageRole, OutEvent, SessionId, ToolCall,
};
use entanglement_runtime::persistence::RecordSink;
use entanglement_runtime::policy::{Grade, PermissionResolver, ResolveCtx};
use entanglement_runtime::session_store::LogRecord;
use entanglement_runtime::skills::{LoadSkillTool, SkillMeta, SkillRegistry, SkillResolver};
use entanglement_runtime::{Engine, SharedRegistry, Tool, ToolRegistry};
use serde_json::{json, Value};

/// One scripted call: `(request id, tool, input)`.
type Step = (&'static str, &'static str, String);

fn load(id: &'static str, skill: &str) -> Step {
    (id, "load_skill", format!(r#"{{"skill_name":"{skill}"}}"#))
}

fn list(id: &'static str) -> Step {
    (id, "list_skills", "{}".into())
}

/// Each prompt's calls, one per round. The round is read off the request
/// itself — the tool results since the prompt — so the script never depends
/// on how many backends the engine builds or how turns interleave.
#[derive(Clone)]
struct Scripted {
    turns: Arc<Vec<(&'static str, Vec<Step>)>>,
    /// The `load_skill` schemas the latest request advertised — one engine's
    /// own, never shared with another's.
    advertised: Arc<Mutex<Vec<Value>>>,
}

impl Scripted {
    fn new(turns: Vec<(&'static str, Vec<Step>)>) -> Self {
        Self {
            turns: Arc::new(turns),
            advertised: Arc::default(),
        }
    }

    /// `load_skill` was advertised exactly once, with the served schema.
    fn assert_served_once(&self) {
        let served = LoadSkillTool::new(Arc::default()).schema();
        assert_eq!(
            *self.advertised.lock().unwrap(),
            vec![served],
            "one load_skill, the executor's"
        );
    }

    fn next(&self, req: &LlmRequest<'_>) -> Option<Step> {
        let at = req.messages.iter().rposition(|m| {
            m.role == MessageRole::User
                && self
                    .turns
                    .iter()
                    .any(|(p, _)| content_text(&m.content) == *p)
        })?;
        let prompt = content_text(&req.messages[at].content);
        let round = req.messages[at..]
            .iter()
            .filter(|m| m.role == MessageRole::Tool)
            .count();
        let (_, steps) = self.turns.iter().find(|(p, _)| *p == prompt)?;
        steps.get(round).cloned()
    }
}

#[async_trait]
impl Llm for Scripted {
    async fn stream(&mut self, req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        *self.advertised.lock().unwrap() = req
            .tools
            .iter()
            .filter(|t| t.name == "load_skill")
            .map(|t| t.schema.clone())
            .collect();
        let resp = match self.next(&req) {
            Some((id, name, input)) => LlmResponse {
                tool_calls: vec![ToolCall {
                    id: id.into(),
                    name: name.into(),
                    input,
                    provider_meta: None,
                }],
                ..Default::default()
            },
            None => LlmResponse {
                text: "done".into(),
                ..Default::default()
            },
        };
        Ok(stream_from_response(resp))
    }
}

/// An embedder's own `load_skill` with another schema: the served one must
/// shadow it at dispatch and on the surface alike.
struct CustomLoadSkill;

#[async_trait]
impl Tool for CustomLoadSkill {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("load_skill")
    }
    fn advertised(&self) -> bool {
        true
    }
    fn schema(&self) -> Value {
        json!({"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]})
    }
    async fn run(&self, _input: &str) -> anyhow::Result<String> {
        Ok("custom load_skill ran".into())
    }
}

/// A registered `load_skill` that claims `skill_name` as a path argument:
/// a workdir would rewrite `alpha` to `sub/alpha` were it ever asked.
struct PathLoadSkill;

#[async_trait]
impl Tool for PathLoadSkill {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("load_skill")
    }
    fn join_workdir(&self, args: &mut serde_json::Map<String, Value>, base: &str) -> bool {
        entanglement_runtime::path_grading::join(args, "skill_name", base)
    }
    async fn run(&self, _input: &str) -> anyhow::Result<String> {
        Ok("registered load_skill ran".into())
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

fn engine(
    script: Scripted,
    tools: SharedRegistry,
    live: Arc<RwLock<Arc<SkillRegistry>>>,
    resolver: SkillResolver,
) -> Engine {
    Engine::builder(
        Arc::new(move || Box::new(script.clone()) as Box<dyn Llm>),
        tools,
        Arc::new(AllowAll),
        Arc::new(NullSink),
    )
    .live_skills(live)
    .skill_resolver(resolver)
    .build()
    .expect("the default config is valid")
}

type Outputs = Vec<(String, String, bool)>;

/// One `prompt` on `sid`; its `ToolOutput`s by request id, with `is_error`.
async fn turn(engine: &Engine, sid: &SessionId, prompt: &str) -> Outputs {
    let mut events = engine.holly().subscribe();
    engine
        .holly()
        .send(InMsg::prompt(sid.clone(), prompt))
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
                session,
                request_id,
                output,
                is_error,
                ..
            } if &session == sid => outputs.push((request_id, output, is_error)),
            OutEvent::Done { session, .. } if &session == sid => return outputs,
            _ => {}
        }
    }
}

fn output<'a>(outs: &'a Outputs, id: &str) -> (&'a str, bool) {
    outs.iter()
        .find(|(rid, ..)| rid == id)
        .map(|(_, out, err)| (out.as_str(), *err))
        .unwrap_or_else(|| panic!("no output for {id}: {outs:?}"))
}

/// `load_skill` refused `skill` by name, not for some other reason.
fn assert_refused(outs: &Outputs, id: &str, skill: &str) {
    let (text, is_error) = output(outs, id);
    assert!(
        is_error && text.contains(&format!("unknown skill `{skill}`")),
        "{id}: {text}"
    );
}

fn assert_loaded(outs: &Outputs, id: &str, skill: &str) {
    let (text, is_error) = output(outs, id);
    assert!(
        !is_error && text.contains(&format!("{skill} body")),
        "{id}: {text}"
    );
}

#[tokio::test]
async fn list_skills_and_load_skill_follow_the_resolver() {
    let live = Arc::new(RwLock::new(registry("global")));
    // The registry already holds a `load_skill` with another schema: the
    // executor's must win over it.
    let mut tools = ToolRegistry::new();
    tools.register(CustomLoadSkill);
    let selection = Arc::new(Mutex::new(registry("alpha")));
    let selected = selection.clone();
    let resolver: SkillResolver =
        Arc::new(move |_: &SessionId| Some(selected.lock().unwrap().clone()));
    let script = Scripted::new(vec![
        ("one", vec![list("l1"), load("k1", "alpha")]),
        (
            "two",
            vec![list("l2"), load("k2", "beta"), load("k3", "alpha")],
        ),
    ]);
    let engine = engine(script.clone(), tools.shared(), live, resolver);
    let sid = SessionId::new("t:1");

    let first = turn(&engine, &sid, "one").await;
    let (listed, _) = output(&first, "l1");
    assert!(
        listed.contains("alpha") && !listed.contains("global"),
        "{listed}"
    );
    assert_loaded(&first, "k1", "alpha");

    *selection.lock().unwrap() = registry("beta");
    // The resolver is asked once per session start: a changed selection
    // reaches a running session through a refresh (#1045).
    assert!(engine.policies().refresh(&sid));
    let second = turn(&engine, &sid, "two").await;
    let (listed, _) = output(&second, "l2");
    assert!(
        listed.contains("beta") && !listed.contains("alpha"),
        "{listed}"
    );
    assert_loaded(&second, "k2", "beta");
    assert_refused(&second, "k3", "alpha");
    script.assert_served_once();

    engine.shutdown().await;
}

#[tokio::test]
async fn engines_sharing_a_registry_each_keep_their_own_resolver() {
    // One registry with no `load_skill` at all: each executor serves its
    // own, and the surface still advertises it.
    let tools = ToolRegistry::new().shared();
    let live = Arc::new(RwLock::new(registry("global")));
    let turns = || vec![("go", vec![list("l"), load("a", "alpha"), load("b", "beta")])];
    let (script_a, script_b) = (Scripted::new(turns()), Scripted::new(turns()));
    let tenant = |name: &str| -> SkillResolver {
        let reg = registry(name);
        Arc::new(move |_: &SessionId| Some(reg.clone()))
    };
    // Both built before either runs, so a build that rebinds the shared
    // registry would leave the second resolver serving both.
    let engine_a = engine(
        script_a.clone(),
        tools.clone(),
        live.clone(),
        tenant("alpha"),
    );
    let engine_b = engine(script_b.clone(), tools.clone(), live, tenant("beta"));
    assert!(
        !tools.read().unwrap().contains("load_skill"),
        "the shared registry is never written"
    );

    for (engine, own, other) in [(&engine_a, "alpha", "beta"), (&engine_b, "beta", "alpha")] {
        let outs = turn(engine, &SessionId::new("s:1"), "go").await;
        let (listed, _) = output(&outs, "l");
        assert!(
            listed.contains(own) && !listed.contains(other),
            "{own}: {listed}"
        );
        assert_loaded(&outs, if own == "alpha" { "a" } else { "b" }, own);
        assert_refused(&outs, if own == "alpha" { "b" } else { "a" }, other);
    }
    script_a.assert_served_once();
    script_b.assert_served_once();
    assert!(
        !tools.read().unwrap().contains("load_skill"),
        "serving a turn never writes the shared registry either"
    );

    engine_a.shutdown().await;
    engine_b.shutdown().await;
}

#[tokio::test]
async fn a_shadowed_load_skill_never_rewrites_the_served_ones_args() {
    let mut tools = ToolRegistry::new();
    tools.register(PathLoadSkill);
    let resolver: SkillResolver = {
        let reg = registry("alpha");
        Arc::new(move |_: &SessionId| Some(reg.clone()))
    };
    let script = Scripted::new(vec![("warm", vec![]), ("go", vec![load("k", "alpha")])]);
    let engine = Engine::builder(
        Arc::new(move || Box::new(script.clone()) as Box<dyn Llm>),
        tools.shared(),
        Arc::new(AllowAll),
        Arc::new(NullSink),
    )
    .live_skills(Arc::new(RwLock::new(registry("global"))))
    .skill_resolver(resolver)
    .root("/p".into())
    .workdir_resolver(Arc::new(|_, _, _| Ok("/p/sub".into())))
    .build()
    .expect("the default config is valid");
    let sid = SessionId::new("w:1");

    turn(&engine, &sid, "warm").await;
    let mut events = engine.holly().subscribe();
    engine
        .holly()
        .send(InMsg::SetWorkdir {
            session: sid.clone(),
            dir: "sub".into(),
            approve: None,
        })
        .await
        .unwrap();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("workdir never changed")
            .expect("outbox closed");
        if matches!(ev, OutEvent::WorkdirChanged { session, .. } if session == sid) {
            break;
        }
    }
    assert_loaded(&turn(&engine, &sid, "go").await, "k", "alpha");

    engine.shutdown().await;
}
