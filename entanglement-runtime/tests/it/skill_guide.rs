//! #1022: an embedder serves the scripting guide (`script::guide_skill`)
//! through its own skill resolver — or overrides it per session with a
//! same-named skill — and can override the `list_skills`/`load_skill`
//! descriptions engine-wide: every session advertises the same bytes.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, InMsg, Llm, LlmRequest, LlmResponse, LlmStream, MessageRole, OutEvent,
    SessionId, ToolCall, ToolSpec,
};
use entanglement_runtime::persistence::RecordSink;
use entanglement_runtime::policy::{Grade, PermissionResolver, ResolveCtx};
use entanglement_runtime::script::{guide_skill, ScriptGuide, GUIDE_SKILL};
use entanglement_runtime::session_store::LogRecord;
use entanglement_runtime::skills::{SkillMeta, SkillRegistry, SkillResolver};
use entanglement_runtime::{Engine, EngineBuilder, ToolRegistry};

/// Loads the guide skill once per prompt, recording each request's surface.
#[derive(Clone, Default)]
struct LoadGuide {
    surfaces: Arc<Mutex<Vec<Vec<ToolSpec>>>>,
}

#[async_trait]
impl Llm for LoadGuide {
    async fn stream(&mut self, req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        self.surfaces.lock().unwrap().push(req.tools.to_vec());
        let answered = req
            .messages
            .last()
            .is_some_and(|m| m.role == MessageRole::Tool);
        let resp = if answered {
            LlmResponse {
                text: "done".into(),
                ..Default::default()
            }
        } else {
            LlmResponse {
                tool_calls: vec![ToolCall {
                    id: "k1".into(),
                    name: "load_skill".into(),
                    input: format!(r#"{{"skill_name":"{GUIDE_SKILL}"}}"#),
                    provider_meta: None,
                }],
                ..Default::default()
            }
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

fn one(skill: SkillMeta) -> Arc<SkillRegistry> {
    let mut reg = SkillRegistry::default();
    reg.insert(skill);
    Arc::new(reg)
}

/// Tenant `acme` gets the runtime's guide; `beta` its own `script` skill.
fn builder(llm: LoadGuide) -> EngineBuilder {
    let guide = one(guide_skill(&ScriptGuide::new()));
    let own = one(SkillMeta::new(GUIDE_SKILL, "ours", "our own guide"));
    let resolver: SkillResolver = Arc::new(move |s: &SessionId| {
        Some(if s.to_string().starts_with("acme:") {
            guide.clone()
        } else {
            own.clone()
        })
    });
    Engine::builder(
        Arc::new(move || Box::new(llm.clone()) as Box<dyn Llm>),
        ToolRegistry::new().shared(),
        Arc::new(AllowAll),
        Arc::new(NullSink),
    )
    .skill_resolver(resolver)
}

/// One prompt on `sid`: the `load_skill` output.
async fn load(engine: &Engine, sid: &str) -> String {
    let sid = SessionId::new(sid);
    let mut events = engine.holly().subscribe();
    engine
        .holly()
        .send(InMsg::prompt(sid.clone(), "go"))
        .await
        .unwrap();
    let mut out = None;
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("turn never finished")
            .expect("outbox closed");
        match ev {
            OutEvent::ToolOutput {
                session, output, ..
            } if session == sid => out = Some(output),
            OutEvent::Done { session, .. } if session == sid => {
                return out.expect("load_skill answered")
            }
            _ => {}
        }
    }
}

fn description<'a>(surface: &'a [ToolSpec], name: &str) -> &'a str {
    &surface
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("{name} not advertised"))
        .description
}

#[tokio::test]
async fn the_resolver_serves_or_overrides_the_guide_under_overridden_descriptions() {
    let llm = LoadGuide::default();
    let engine = builder(llm.clone())
        .list_skills_description("Skill roster.")
        .load_skill_description("Open a playbook.")
        .build()
        .expect("valid config");
    let served = load(&engine, "acme:1").await;
    assert!(served.contains("# `script` guide"), "{served}");
    assert!(
        served.contains("## Launch grading and approvals"),
        "{served}"
    );
    let own = load(&engine, "beta:1").await;
    assert!(own.contains("our own guide") && !own.contains("# `script` guide"));

    let surfaces = llm.surfaces.lock().unwrap().clone();
    assert!(surfaces.len() >= 2);
    assert!(
        surfaces
            .windows(2)
            .all(|w| format!("{:?}", w[0]) == format!("{:?}", w[1])),
        "every session advertises the same bytes"
    );
    assert_eq!(description(&surfaces[0], "list_skills"), "Skill roster.");
    assert_eq!(description(&surfaces[0], "load_skill"), "Open a playbook.");
    assert_eq!(
        surfaces[0]
            .iter()
            .filter(|s| s.name == "list_skills")
            .count(),
        1
    );
}

/// The default texts name no language, no library file, no `read` tool.
#[tokio::test]
async fn the_default_descriptions_are_neutral() {
    let llm = LoadGuide::default();
    let engine = builder(llm.clone()).build().expect("valid config");
    load(&engine, "acme:1").await;
    let surface = llm.surfaces.lock().unwrap()[0].clone();
    for name in ["list_skills", "load_skill"] {
        let text = description(&surface, name);
        for word in ["Rune", "Rhai", "lib.", "`read`", ".rn"] {
            assert!(!text.contains(word), "{name} names {word}: {text}");
        }
    }
    // The `script` spec's guide pointer holds whether or not the host
    // registers the guide.
    assert!(description(&surface, "script")
        .contains("If list_skills lists a `script` skill, load it for worked examples"));
}
