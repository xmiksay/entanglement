//! The engine's default model (#1120): a fresh session with no model choice of
//! its own — no `Spawn.model`, an agent naming no model — resolves
//! `EngineConfig::default_model` through `model_resolver` at its start, so it
//! follows a live catalog swap behind the resolver and is announced like any
//! binding; a default that no longer resolves refuses the spawn (a lazy root
//! included) instead of running on the build-time `llm_factory`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, EngineConfig, Holly, InMsg, Llm, LlmRequest, LlmResponse, LlmStream,
    ModelChoice, ModelResolver, OutEvent, ResolvedModel, SessionId,
};

use super::agent_model_pin::{drain_until, is_done, profile, registry};

/// Which backend served each request: `provider/model@vN`, or `startup`.
pub(crate) type Served = Arc<Mutex<Vec<String>>>;
/// A provider catalog by name → its version, swapped live by the test.
pub(crate) type LiveCatalog = Arc<RwLock<HashMap<String, u32>>>;

struct TagLlm {
    tag: String,
    served: Served,
}

#[async_trait]
impl Llm for TagLlm {
    async fn stream(&mut self, _req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        self.served.lock().unwrap().push(self.tag.clone());
        Ok(stream_from_response(LlmResponse {
            text: "done".into(),
            ..Default::default()
        }))
    }
}

pub(crate) fn tagged(tag: String, served: &Served) -> entanglement_core::LlmFactory {
    let served = served.clone();
    Arc::new(move || {
        Box::new(TagLlm {
            tag: tag.clone(),
            served: served.clone(),
        }) as Box<dyn Llm>
    })
}

/// Reads the catalog current at each call, as `docs/embedding/provider-catalog.md`
/// shows an embedder doing.
pub(crate) fn live_resolver(catalog: &LiveCatalog, served: &Served) -> ModelResolver {
    let (catalog, served) = (catalog.clone(), served.clone());
    Arc::new(move |_user, provider: &str, model: &str| {
        let version = *catalog
            .read()
            .unwrap()
            .get(provider)
            .ok_or_else(|| format!("unknown provider `{provider}`"))?;
        Ok(ResolvedModel {
            provider: provider.into(),
            model: model.into(),
            llm_factory: tagged(format!("{provider}/{model}@v{version}"), &served),
            generation: None,
            context_window: Some(64_000),
        })
    })
}

fn engine(catalog: &LiveCatalog, served: &Served) -> Holly {
    engine_with(live_resolver(catalog, served), served)
}

/// The default `acme/m1` resolved through `resolver`.
pub(crate) fn engine_with(resolver: ModelResolver, served: &Served) -> Holly {
    Holly::spawn(EngineConfig {
        llm_factory: tagged("startup".into(), served),
        default_model: Some(ModelChoice::new("acme", "m1")),
        model_resolver: Some(resolver),
        agents: registry([
            profile("general", None),
            profile("pinned", Some(("other", "p1"))),
        ]),
        ..EngineConfig::default()
    })
}

pub(crate) fn catalog(entries: &[(&str, u32)]) -> LiveCatalog {
    let map = entries.iter().map(|(p, v)| (p.to_string(), *v)).collect();
    Arc::new(RwLock::new(map))
}

pub(crate) fn spawn(sid: &str, parent: Option<&str>, agent: &str) -> InMsg {
    InMsg::Spawn {
        session: SessionId::new(sid),
        parent: parent.map(SessionId::new),
        predecessor: None,
        agent: agent.into(),
        prompt: "go".into(),
        user: None,
        model: None,
        mode: None,
        workdir: None,
    }
}

fn is_error(sid: &SessionId) -> impl Fn(&OutEvent) -> bool + '_ {
    move |e| matches!(e, OutEvent::Error { session, .. } if session == sid)
}

#[tokio::test]
async fn a_session_with_no_model_resolves_the_default_and_follows_a_swap() {
    let (live, served) = (catalog(&[("acme", 1), ("other", 1)]), Served::default());
    let holly = engine(&live, &served);
    let mut sub = holly.subscribe();

    let s1 = SessionId::new("s1");
    holly.send(spawn("s1", None, "general")).await.unwrap();
    let evs = drain_until(&mut sub, is_done(&s1)).await;
    assert!(evs.iter().any(|e| matches!(e,
        OutEvent::SessionStarted { model, .. } if model.as_deref() == Some("m1"))));
    assert!(evs.iter().any(|e| matches!(e,
        OutEvent::ModelChanged { provider, model, context_window, .. }
            if provider == "acme" && model == "m1" && *context_window == Some(64_000))));

    // The embedder swaps its catalog: the next session with no model, a
    // sub-agent and a lazily spawned root alike, resolves the new entry.
    live.write().unwrap().insert("acme".into(), 2);
    let child = SessionId::new("s1-child");
    holly
        .send(spawn("s1-child", Some("s1"), "general"))
        .await
        .unwrap();
    drain_until(&mut sub, is_done(&child)).await;
    let lazy = SessionId::new("lazy");
    holly.send(InMsg::prompt(lazy.clone(), "hi")).await.unwrap();
    drain_until(&mut sub, is_done(&lazy)).await;
    // A bound session keeps its backend until it resolves again.
    holly
        .send(InMsg::prompt(s1.clone(), "again"))
        .await
        .unwrap();
    drain_until(&mut sub, is_done(&s1)).await;

    assert_eq!(
        served.lock().unwrap().clone(),
        ["acme/m1@v1", "acme/m1@v2", "acme/m1@v2", "acme/m1@v1"],
        "the build-time backend serves nothing"
    );
}

#[tokio::test]
async fn an_agent_pin_wins_over_the_default() {
    let (live, served) = (catalog(&[("acme", 1), ("other", 1)]), Served::default());
    let holly = engine(&live, &served);
    let mut sub = holly.subscribe();
    let sid = SessionId::new("p");
    holly.send(spawn("p", None, "pinned")).await.unwrap();
    let evs = drain_until(&mut sub, is_done(&sid)).await;
    let bound: Vec<_> = evs
        .iter()
        .filter_map(|e| match e {
            OutEvent::ModelChanged { provider, .. } => Some(provider.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(bound, ["other"], "the default is never resolved for a pin");
    assert_eq!(served.lock().unwrap().clone(), ["other/p1@v1"]);
}

#[tokio::test]
async fn a_default_the_swap_removed_refuses_the_spawn() {
    let (live, served) = (catalog(&[("acme", 1)]), Served::default());
    let holly = engine(&live, &served);
    let mut sub = holly.subscribe();
    live.write().unwrap().remove("acme");

    let s1 = SessionId::new("s1");
    holly.send(spawn("s1", None, "general")).await.unwrap();
    let evs = drain_until(&mut sub, is_error(&s1)).await;
    match evs.last() {
        Some(OutEvent::Error { message, .. }) => {
            assert!(message.contains("default model `acme/m1`"), "{message}");
            assert!(message.contains("unknown provider"), "{message}");
        }
        other => panic!("expected an Error, got {other:?}"),
    }
    assert!(!evs
        .iter()
        .any(|e| matches!(e, OutEvent::SessionStarted { .. })));

    // A lazy root refuses the same way; its prompt runs nowhere.
    let lazy = SessionId::new("lazy");
    holly.send(InMsg::prompt(lazy.clone(), "hi")).await.unwrap();
    let evs = drain_until(&mut sub, is_error(&lazy)).await;
    assert!(!evs
        .iter()
        .any(|e| matches!(e, OutEvent::SessionStarted { .. })));

    // The id stays free: once the catalog has the provider again, a retry
    // starts on it.
    live.write().unwrap().insert("acme".into(), 3);
    holly.send(spawn("s1", None, "general")).await.unwrap();
    drain_until(&mut sub, is_done(&s1)).await;
    assert_eq!(served.lock().unwrap().clone(), ["acme/m1@v3"]);
}

#[tokio::test]
async fn no_default_keeps_the_session_on_the_build_time_backend_unbound() {
    let (live, served) = (catalog(&[("acme", 1)]), Served::default());
    let holly = Holly::spawn(EngineConfig {
        llm_factory: tagged("startup".into(), &served),
        model_resolver: Some(live_resolver(&live, &served)),
        ..EngineConfig::default()
    });
    let mut sub = holly.subscribe();
    let sid = SessionId::new("s1");
    holly.send(spawn("s1", None, "general")).await.unwrap();
    let evs = drain_until(&mut sub, is_done(&sid)).await;
    assert!(evs
        .iter()
        .any(|e| matches!(e, OutEvent::SessionStarted { model: None, .. })));
    assert!(!evs
        .iter()
        .any(|e| matches!(e, OutEvent::ModelChanged { .. })));
    assert_eq!(served.lock().unwrap().clone(), ["startup"]);
}
