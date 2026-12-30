//! ADR-0226: one advertised surface, pinned for the session — a session's
//! tools array and system prompt are byte-identical from round 1 on, on every
//! wire, whatever is registered, removed, or enabled later. These run the
//! production resolvers (`tool_advertising::surface`, `system_prompt_mode`)
//! against a real engine + executor.

use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, EngineConfig, Holly, InMsg, Llm, LlmFactory, LlmRequest, LlmResponse,
    LlmStream, OutEvent, Permission, PermissionProfile, ResolvedModel, SessionId, ToolCall,
};
use entanglement_runtime::policy::{
    Grade, GrantStore, InMemoryGrantStore, ModeResolver, PermissionResolver, ResolveCtx,
};
use entanglement_runtime::tool_advertising::surface::{tool_spec_resolver, SurfaceSources};
use entanglement_runtime::tool_advertising::AdvertisingState;
use entanglement_runtime::tool_runner::{DiscoverySurface, ToolExecutor, ToolExecutorBuilder};
use entanglement_runtime::{system_prompt_mode, SharedRegistry, Tool, ToolRegistry};

/// One LLM request as the provider would see it.
#[derive(Debug, Clone, PartialEq)]
pub struct Req {
    pub names: Vec<String>,
    pub tools: String,
    /// The `script` spec alone — name, description and schema.
    pub script: String,
    pub system: String,
}

/// Every LLM request, in arrival order.
pub type Recorded = Arc<Mutex<Vec<Req>>>;

struct Recording {
    rec: Recorded,
    script: Arc<Mutex<Vec<LlmResponse>>>,
}

#[async_trait]
impl Llm for Recording {
    async fn stream(&mut self, req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        self.rec.lock().unwrap().push(Req {
            names: req.tools.iter().map(|t| t.name.clone()).collect(),
            tools: format!("{:?}", req.tools),
            script: format!("{:?}", req.tools.iter().find(|t| t.name == "script")),
            system: req.system.to_string(),
        });
        let resp = self.script.lock().unwrap().pop().unwrap_or(LlmResponse {
            text: "done".into(),
            tool_calls: vec![],
            ..Default::default()
        });
        Ok(stream_from_response(resp))
    }
}

/// A registered tool; the flag is its [`Tool::advertised`] answer.
struct Echo(&'static str, bool);
#[async_trait]
impl Tool for Echo {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(self.0)
    }
    fn advertised(&self) -> bool {
        self.1
    }
    async fn run(&self, input: &str) -> anyhow::Result<String> {
        Ok(format!("ran: {input}"))
    }
}

/// An engine whose `general` profile pins `<provider>/<model>`, wired exactly
/// like the binary: production resolvers + executor over one
/// `AdvertisingState`, with `read` (advertised), `glob` (hidden) and `gone`
/// registered.
pub struct Harness {
    pub holly: Holly,
    pub rec: Recorded,
    pub tools: SharedRegistry,
    pub sid: SessionId,
    _executor: tokio::task::JoinHandle<()>,
}

pub fn harness(provider: &str, model: &str, script: Vec<LlmResponse>) -> Harness {
    harness_with(provider, model, script, Permission::Allow, None)
}

/// [`harness`] over `base`, graded by `resolver` instead of the mode
/// resolver when one is given.
pub fn harness_with(
    provider: &str,
    model: &str,
    script: Vec<LlmResponse>,
    base: Permission,
    resolver: Option<Arc<dyn PermissionResolver>>,
) -> Harness {
    harness_built(provider, model, script, base, resolver, |b| b)
}

/// [`harness_with`], the executor builder finished by `finish` (binding
/// sets, a session policy) before it spawns.
pub fn harness_built(
    provider: &str,
    model: &str,
    script: Vec<LlmResponse>,
    base: Permission,
    resolver: Option<Arc<dyn PermissionResolver>>,
    finish: impl FnOnce(ToolExecutorBuilder) -> ToolExecutorBuilder,
) -> Harness {
    let rec: Recorded = Arc::default();
    let script = Arc::new(Mutex::new(script));
    let factory: LlmFactory = {
        let (rec, script) = (rec.clone(), script.clone());
        Arc::new(move || {
            Box::new(Recording {
                rec: rec.clone(),
                script: script.clone(),
            }) as Box<dyn Llm>
        })
    };
    let mut profiles = crate::agents();
    let mut general = profiles.get("general").cloned().expect("general profile");
    general.provider = Some(provider.into());
    general.model = Some(model.into());
    profiles.insert(general);

    let advertising = Arc::new(AdvertisingState::new());
    let mut reg = ToolRegistry::new();
    for (name, advertised) in [("read", true), ("glob", false), ("gone", false)] {
        reg.register(Echo(name, advertised));
    }
    let tools = reg.shared();
    let resolved_factory = factory.clone();
    let holly = Holly::spawn(EngineConfig {
        llm_factory: factory,
        agents: profiles.clone(),
        model_resolver: Some(Arc::new(move |_user, provider: &str, model: &str| {
            Ok(ResolvedModel {
                provider: provider.into(),
                model: model.into(),
                llm_factory: resolved_factory.clone(),
                generation: None,
                context_window: None,
            })
        })),
        tool_spec_resolver: Some(tool_spec_resolver(SurfaceSources {
            tools: tools.clone(),
            advertising: advertising.clone(),
            // Mirror `boot.rs`: the spawn specs reach the model through the
            // resolver, never `cfg.tool_specs`, which the resolver replaces.
            agent_specs: entanglement_runtime::subagent::agent_specs(),
            request_mode: Some(entanglement_runtime::request_mode::ServedRequestMode::builtin()),
            script: true,
        })),
        system_prompt_resolver: Some(system_prompt_mode::resolver(advertising.clone())),
        ..EngineConfig::default()
    });

    let base = PermissionProfile::new(base);
    let active = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let perm_modes = crate::mode_support::perm_modes();
    let resolver = resolver.unwrap_or_else(|| {
        Arc::new(ModeResolver::new(
            perm_modes.clone(),
            crate::mode_support::allow_all_table(),
            tools.clone(),
            base.clone(),
            None,
        ))
    });
    let grants: Arc<dyn GrantStore> = Arc::new(InMemoryGrantStore::new());
    let builder = ToolExecutor::builder(&holly, tools.clone())
        .agents(profiles)
        .base(base)
        .active(active)
        .perm_modes(perm_modes)
        .resolver(resolver)
        .grants(grants)
        .mode_table(Arc::new(
            entanglement_runtime::mode::ModeTable::builtin()
                .expect("built-in permission modes must parse"),
        ))
        .discovery(DiscoverySurface {
            advertising,
            ..Default::default()
        });
    let executor = finish(builder).spawn();
    Harness {
        holly,
        rec,
        tools,
        sid: SessionId::new("s1"),
        _executor: executor,
    }
}

impl Harness {
    /// Send a prompt and collect this session's events up to its `Done`.
    pub async fn turn(&self, text: &str) -> Vec<OutEvent> {
        let mut sub = self.holly.subscribe();
        self.holly
            .send(InMsg::prompt(self.sid.clone(), text))
            .await
            .unwrap();
        let mut events = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(5), sub.recv()).await {
                Ok(Ok(ev)) if ev.session() == Some(&self.sid) => {
                    let done = matches!(ev, OutEvent::Done { .. });
                    events.push(ev);
                    if done {
                        return events;
                    }
                }
                Ok(Ok(_)) => {}
                other => panic!("turn did not finish: {other:?}"),
            }
        }
    }

    pub fn requests(&self) -> Vec<Req> {
        self.rec.lock().unwrap().clone()
    }
}

pub fn call(name: &str, input: &str) -> LlmResponse {
    LlmResponse {
        text: String::new(),
        tool_calls: vec![ToolCall {
            id: format!("call-{name}"),
            name: name.into(),
            input: input.into(),
            provider_meta: None,
        }],
        ..Default::default()
    }
}

pub fn text() -> LlmResponse {
    LlmResponse {
        text: "ok".into(),
        tool_calls: vec![],
        ..Default::default()
    }
}

/// Round 1 calls `read`, round 2 answers: both requests must carry the same
/// bytes.
async fn first_two_rounds(provider: &str, model: &str) -> Harness {
    let h = harness(
        provider,
        model,
        vec![text(), call("read", r#"{"path":"x"}"#)],
    );
    h.turn("go").await;
    let rec = h.requests();
    assert_eq!(rec.len(), 2, "{rec:#?}");
    assert_eq!(
        rec[0].tools, rec[1].tools,
        "tools array changed between rounds"
    );
    assert_eq!(
        rec[0].system, rec[1].system,
        "system prompt changed between rounds"
    );
    h
}

#[tokio::test]
async fn a_session_is_byte_stable_from_round_one() {
    first_two_rounds("zai", "glm-5.3").await;
}

/// No mode, no per-wire encoding: an Anthropic-bound and an OpenAI-bound
/// session advertise the very same bytes.
#[tokio::test]
async fn every_wire_gets_the_same_array() {
    let a = first_two_rounds("anthropic", "claude-sonnet-5").await;
    let b = first_two_rounds("openai", "gpt-4o").await;
    assert_eq!(a.requests()[0].tools, b.requests()[0].tools);
}

/// The rendered round-1 request carries exactly the advertised tools and the
/// executor's routes: the `mcp` envelope and the discovery tools in, the
/// retired surface and the unflagged tools out.
#[tokio::test]
async fn round_one_advertises_the_flagged_tools_only() {
    let h = harness("zai", "glm-5.3", vec![text()]);
    h.turn("one").await;
    let names = &h.requests()[0].names;
    for present in [
        "read",
        "mcp",
        "list_agents",
        "list_models",
        "list_skills",
        "list_mcp",
        "mcp_tools",
        "agent",
        "poll",
    ] {
        assert!(names.iter().any(|n| n == present), "{present}: {names:?}");
    }
    for absent in [
        "explore",
        "describe",
        "invoke",
        "glob",
        "gone",
        "mcp_enable",
    ] {
        assert!(!names.iter().any(|n| n == absent), "{absent}: {names:?}");
    }
}

/// A tool registered mid-session (an MCP server connecting) or removed never
/// moves the cached array; a call to the removed one declines.
#[tokio::test]
async fn registry_changes_never_move_the_array() {
    let h = harness("zai", "glm-5.3", vec![text(), call("gone", "{}"), text()]);
    h.turn("one").await;
    {
        let mut tools = h.tools.write().unwrap();
        tools.unregister("gone");
        tools.register(Echo("mcp__kb__search", false));
        tools.register(Echo("write", true));
    }
    let events = h.turn("two").await;
    let rec = h.requests();
    assert_eq!(rec.len(), 3, "{rec:#?}");
    assert_eq!(rec[0].tools, rec[1].tools);
    assert_eq!(rec[1].tools, rec[2].tools);
    let is_error = events.iter().find_map(|e| match e {
        OutEvent::ToolOutput { is_error, .. } => Some(*is_error),
        _ => None,
    });
    assert_eq!(is_error, Some(true), "{events:#?}");
}

struct DenyAll;

#[async_trait]
impl PermissionResolver for DenyAll {
    async fn resolve(&self, _ctx: &ResolveCtx<'_>, _tool: &str, _input: &str) -> Grade {
        Grade::Deny(None)
    }
}

/// #1019: the `script` spec — its description and schema — names no
/// policy: sessions graded by an allow-all mode resolver and by a deny-all
/// resolver advertise it byte for byte.
#[tokio::test]
async fn the_script_spec_is_the_same_under_any_policy() {
    let allow = harness("zai", "glm-5.3", vec![text()]);
    allow.turn("one").await;
    let deny = harness_with(
        "zai",
        "glm-5.3",
        vec![text()],
        Permission::Deny,
        Some(Arc::new(DenyAll)),
    );
    deny.turn("one").await;
    let (a, d) = (&allow.requests()[0], &deny.requests()[0]);
    assert!(a.script.starts_with("Some("), "no script spec: {a:#?}");
    assert_eq!(a.script, d.script);
    assert_eq!(a.tools, d.tools);
}
