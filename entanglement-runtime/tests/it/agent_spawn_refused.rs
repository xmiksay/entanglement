//! A refused sub-agent spawn (#1120): the supervisor refuses a `Spawn` with
//! only an `Error` on the child's id — here an engine default model that no
//! longer resolves — and the runtime's `agent` call must answer its parent
//! with that error and give the mode's `max_agents` slot back, blocking and
//! `background` alike. A requested `model` rides the `Spawn` itself, so it
//! binds at the child's start without the default ever being tried.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, EngineConfig, Holly, InMsg, Llm, LlmFactory, LlmRequest, LlmResponse,
    LlmStream, MessageRole, ModelChoice, OutEvent, ResolvedModel, SessionId, ToolCall,
};
use entanglement_runtime::mode::{Limits, Mode, ModeTable, Rules};

use super::agent_model::spawn_executor_with;

/// Which backend answered each child turn: `provider/model`.
type Served = Arc<Mutex<Vec<String>>>;

const PROMPTS: [&str; 4] = ["first", "second", "pick", "child-task"];

/// The parent turns: `first` spawns blocking, `second` in the background,
/// `pick` blocking on `gpt-4o`; each finishes once its tool result is in.
/// A child answers `child-task` and records which backend served it.
struct ScriptLlm {
    tag: String,
    served: Served,
}

#[async_trait]
impl Llm for ScriptLlm {
    async fn stream(&mut self, req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        let at = req
            .messages
            .iter()
            .rposition(|m| m.role == MessageRole::User && PROMPTS.contains(&m.text().as_str()))
            .expect("a known prompt");
        let answered = req.messages[at..]
            .iter()
            .any(|m| m.role == MessageRole::Tool);
        let input = match req.messages[at].text().as_str() {
            _ if answered => return Ok(text("parent done")),
            "child-task" => {
                self.served.lock().unwrap().push(self.tag.clone());
                return Ok(text("child-answer"));
            }
            "first" => r#"{"agent":"general","prompt":"child-task"}"#,
            "second" => r#"{"agent":"general","prompt":"child-task","background":true}"#,
            _ => r#"{"agent":"general","prompt":"child-task","model":"gpt-4o"}"#,
        };
        Ok(stream_from_response(LlmResponse {
            tool_calls: vec![ToolCall {
                id: format!("call-{at}"),
                name: "agent".into(),
                input: input.into(),
                provider_meta: None,
            }],
            ..Default::default()
        }))
    }
}

fn text(t: &str) -> LlmStream {
    stream_from_response(LlmResponse {
        text: t.into(),
        ..Default::default()
    })
}

fn factory(tag: String, served: &Served) -> LlmFactory {
    let served = served.clone();
    Arc::new(move || {
        Box::new(ScriptLlm {
            tag: tag.clone(),
            served: served.clone(),
        }) as Box<dyn Llm>
    })
}

/// The default `gone/m` names a provider the resolver no longer knows.
fn engine(served: &Served) -> Holly {
    let resolver_served = served.clone();
    let cfg = EngineConfig {
        llm_factory: factory("startup".into(), served),
        agents: crate::agents(),
        default_model: Some(ModelChoice::new("gone", "m")),
        model_resolver: Some(Arc::new(move |_user, provider: &str, model: &str| {
            if provider == "gone" {
                return Err(format!("unknown provider `{provider}`"));
            }
            Ok(ResolvedModel {
                provider: provider.into(),
                model: model.into(),
                llm_factory: factory(format!("{provider}/{model}"), &resolver_served),
                generation: None,
                context_window: None,
            })
        })),
        ..EngineConfig::default()
    };
    let agents = cfg.agents.clone();
    let holly = Holly::spawn(cfg);
    // One sub-agent at a time: a leaked slot refuses the next spawn.
    let mode = Mode {
        name: "build".into(),
        default: entanglement_core::Permission::Allow,
        rules: Rules::default(),
        limits: Limits {
            max_agents: Some(1),
            ..Limits::default()
        },
    };
    let modes = Arc::new(ModeTable::new(vec![mode]).expect("single-mode table"));
    drop(spawn_executor_with(&holly, agents, modes));
    holly
}

/// The parent is a root bound to a resolvable model of its own.
fn spawn_parent(parent: &SessionId, prompt: &str) -> InMsg {
    InMsg::Spawn {
        session: parent.clone(),
        parent: None,
        predecessor: None,
        agent: "general".into(),
        prompt: prompt.into(),
        user: None,
        model: Some(ModelChoice::new("openai", "parent")),
        mode: None,
        workdir: None,
    }
}

/// One parent turn: its `agent` call's output and `is_error`, plus the
/// events seen.
async fn parent_turn(
    holly: &Holly,
    parent: &SessionId,
    msg: InMsg,
) -> (String, bool, Vec<OutEvent>) {
    let mut sub = holly.subscribe();
    holly.send(msg).await.unwrap();
    let (mut output, mut is_error, mut seen) = (String::new(), false, Vec::new());
    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(10), sub.recv()).await {
        match &ev {
            OutEvent::ToolOutput {
                session,
                tool,
                output: o,
                is_error: e,
                ..
            } if session == parent && tool == "agent" => {
                output = o.clone();
                is_error = *e;
            }
            OutEvent::Done { session, .. } if session == parent => return (output, is_error, seen),
            _ => {}
        }
        seen.push(ev);
    }
    panic!("the parent's turn never finished (agent output so far: {output:?})");
}

fn child_starts(events: &[OutEvent], parent: &SessionId) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, OutEvent::SessionStarted { parent: Some(p), .. } if p == parent))
        .count()
}

#[tokio::test]
async fn a_refused_spawn_answers_the_parent_and_frees_the_slot() {
    let served = Served::default();
    let holly = engine(&served);
    let parent = SessionId::new("parent");

    // Blocking: the parent is answered with the refusal, not parked.
    let (output, is_error, seen) =
        parent_turn(&holly, &parent, spawn_parent(&parent, "first")).await;
    assert!(is_error, "{output}");
    assert!(output.contains("default model `gone/m`"), "{output}");
    assert_eq!(child_starts(&seen, &parent), 0);

    // Background: refused the same way instead of handing back a handle —
    // and not by `max_agents`, so the blocking call's slot came back.
    let (output, is_error, _) =
        parent_turn(&holly, &parent, InMsg::prompt(parent.clone(), "second")).await;
    assert!(is_error, "{output}");
    assert!(output.contains("default model `gone/m`"), "{output}");
    assert!(!output.contains("agent_id"), "{output}");

    // The background call's slot came back too: a spawn on a model that
    // resolves runs.
    let (output, is_error, _) =
        parent_turn(&holly, &parent, InMsg::prompt(parent.clone(), "pick")).await;
    assert!(!is_error, "{output}");
    assert!(output.contains("child-answer"), "{output}");
}

#[tokio::test]
async fn a_requested_model_binds_at_the_childs_start_without_the_default() {
    let served = Served::default();
    let holly = engine(&served);
    let parent = SessionId::new("parent");

    let (output, is_error, seen) =
        parent_turn(&holly, &parent, spawn_parent(&parent, "pick")).await;
    assert!(!is_error, "{output}");
    assert!(output.contains("child-answer"), "{output}");
    let child = seen
        .iter()
        .find_map(|e| match e {
            OutEvent::SessionStarted {
                session,
                parent: Some(p),
                model,
                ..
            } if p == &parent => {
                assert_eq!(model.as_deref(), Some("gpt-4o"));
                Some(session.clone())
            }
            _ => None,
        })
        .expect("the child started");
    let bound: Vec<_> = seen
        .iter()
        .filter_map(|e| match e {
            OutEvent::ModelChanged {
                session,
                provider,
                model,
                ..
            } if session == &child => Some(format!("{provider}/{model}")),
            _ => None,
        })
        .collect();
    assert_eq!(bound, ["openai/gpt-4o"], "one binding, never the default");
    assert_eq!(served.lock().unwrap().clone(), ["openai/gpt-4o"]);
}
