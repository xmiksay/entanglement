//! An agent only narrows its session's mode (#936): its `disallowed_tools`
//! deny a matching call on top of whatever the mode — or an embedder's own
//! resolver — grades, in its own session and in every sub-agent below it.
//! An MCP key (`mcp__docs__search`) denies the call made through the `mcp`
//! envelope, which core unwraps to that name before dispatch grades it.

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, AgentCatalog, EngineConfig, Holly, Llm, LlmRequest, LlmResponse,
    LlmStream, MessageRole, OutEvent, SessionId, ToolCall,
};
use entanglement_runtime::capability::Capability;
use entanglement_runtime::mode::Limits;
use entanglement_runtime::tool_names::AGENT_TOOL;
use entanglement_runtime::tool_runner::ToolExecutor;
use entanglement_runtime::{Tool, ToolRegistry};

use crate::spawn_grading::{run_turn, table_with};

const CHILD_TASK: &str = "child-task";

/// A read-only tool with nothing behind it.
struct Peek;

#[async_trait]
impl Tool for Peek {
    fn name(&self) -> Cow<'static, str> {
        "peek".into()
    }
    fn capabilities(&self) -> &'static [Capability] {
        &[Capability::Read]
    }
    async fn run(&self, _input: &str) -> anyhow::Result<String> {
        Ok("peeked".into())
    }
}

/// Stands in for MCP server `docs`'s `search` tool once connected.
struct DocsSearch;

#[async_trait]
impl Tool for DocsSearch {
    fn name(&self) -> Cow<'static, str> {
        "mcp__docs__search".into()
    }
    async fn run(&self, _input: &str) -> anyhow::Result<String> {
        Ok("searched".into())
    }
}

/// The parent makes `parent_calls` in order; a child (its task is
/// [`CHILD_TASK`]) calls `peek` once, then both answer plain text.
struct Scripted {
    parent_calls: Mutex<Vec<ToolCall>>,
    child_called: Mutex<bool>,
}

#[async_trait]
impl Llm for Scripted {
    async fn stream(&mut self, req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        let is_child = req
            .messages
            .iter()
            .any(|m| m.role == MessageRole::User && m.text() == CHILD_TASK);
        let call = if is_child {
            let mut called = self.child_called.lock().unwrap();
            (!*called).then(|| {
                *called = true;
                call("peek", "{}")
            })
        } else {
            let mut calls = self.parent_calls.lock().unwrap();
            (!calls.is_empty()).then(|| calls.remove(0))
        };
        Ok(stream_from_response(LlmResponse {
            text: if call.is_some() {
                String::new()
            } else {
                "done".into()
            },
            tool_calls: call.into_iter().collect(),
            ..Default::default()
        }))
    }
}

fn call(tool: &str, input: &str) -> ToolCall {
    ToolCall {
        id: format!("{tool}-call"),
        name: tool.into(),
        input: input.into(),
        provider_meta: None,
    }
}

/// `general` (the root's agent) narrowed by `disallowed`; `debug` is not.
fn engine(disallowed: &[&str], parent_calls: Vec<ToolCall>) -> Holly {
    let mut agents = AgentCatalog::default();
    for agent in crate::agents().iter() {
        let mut agent = agent.clone();
        if agent.name == "general" {
            agent.disallowed_tools = disallowed.iter().map(|k| k.to_string()).collect();
        }
        agents.insert(agent);
    }
    let mut tools = ToolRegistry::new();
    tools.register(Peek);
    tools.register(DocsSearch);
    // Advertising `mcp` is what makes core unwrap an envelope call.
    let mut specs = tools.specs();
    specs.push(entanglement_runtime::discover::mcp_spec());
    let cfg = EngineConfig {
        llm_factory: Arc::new(move || {
            Box::new(Scripted {
                parent_calls: Mutex::new(parent_calls.clone()),
                child_called: Mutex::new(false),
            }) as Box<dyn Llm>
        }),
        tool_specs: specs,
        agents: agents.clone(),
        ..EngineConfig::default()
    };
    let holly = Holly::spawn(cfg);
    ToolExecutor::builder(&holly, tools.shared())
        .agents(agents)
        .mode_table(table_with(&[], &[], Limits::default()))
        .spawn();
    holly
}

/// Every `name` result in `events`, as `(is_error, output)`.
fn outputs(events: &[OutEvent], name: &str) -> Vec<(bool, String)> {
    events
        .iter()
        .filter_map(|e| match e {
            OutEvent::ToolOutput {
                tool,
                output,
                is_error,
                ..
            } if tool == name => Some((*is_error, output.clone())),
            _ => None,
        })
        .collect()
}

fn peeks(events: &[OutEvent]) -> Vec<(bool, String)> {
    outputs(events, "peek")
}

#[tokio::test]
async fn a_disallowed_tool_is_denied_though_the_mode_allows_it() {
    let holly = engine(&["peek"], vec![call("peek", "{}")]);
    let events = run_turn(&holly, &SessionId::new("s1")).await;
    let peeks = peeks(&events);
    assert_eq!(peeks.len(), 1, "{events:?}");
    assert!(peeks[0].0, "{peeks:?}");
    assert!(
        peeks[0].1.contains("disallowed for agent `general`"),
        "{peeks:?}"
    );
}

#[tokio::test]
async fn an_unlisted_tool_runs_as_the_mode_grades_it() {
    let holly = engine(&["bash"], vec![call("peek", "{}")]);
    let events = run_turn(&holly, &SessionId::new("s1")).await;
    assert_eq!(peeks(&events), vec![(false, "peeked".into())], "{events:?}");
}

/// The narrowing binds a sub-agent too: a `debug` child of a narrowed
/// `general` cannot call what its parent's agent may not.
#[tokio::test]
async fn an_ancestor_agents_narrowing_binds_its_sub_agents() {
    let spawn = format!(r#"{{"agent":"debug","prompt":"{CHILD_TASK}"}}"#);
    let holly = engine(&["peek"], vec![call(AGENT_TOOL, &spawn)]);
    let events = run_turn(&holly, &SessionId::new("s1")).await;
    let peeks = peeks(&events);
    assert_eq!(peeks.len(), 1, "the child's call: {events:?}");
    assert!(
        peeks[0].0 && peeks[0].1.contains("disallowed for agent `general`"),
        "{peeks:?}"
    );
}

/// The MCP key the docs advertise denies the call the model makes through
/// the `mcp` envelope — graded under the unwrapped `mcp__docs__search`.
#[tokio::test]
async fn an_mcp_key_denies_a_call_through_the_envelope() {
    let envelope = r#"{"server":"docs","tool":"search","args":{"q":"x"}}"#;
    let holly = engine(&["mcp__docs__search"], vec![call("mcp", envelope)]);
    let events = run_turn(&holly, &SessionId::new("s1")).await;
    let searches = outputs(&events, "mcp__docs__search");
    assert_eq!(searches.len(), 1, "{events:?}");
    assert!(
        searches[0].0 && searches[0].1.contains("disallowed for agent `general`"),
        "{searches:?}"
    );
}

/// Unlisted, the same envelope call runs — the deny above is the key's.
#[tokio::test]
async fn an_envelope_call_runs_when_its_key_is_unlisted() {
    let envelope = r#"{"server":"docs","tool":"search"}"#;
    let holly = engine(&["mcp__docs__other"], vec![call("mcp", envelope)]);
    let events = run_turn(&holly, &SessionId::new("s1")).await;
    assert_eq!(
        outputs(&events, "mcp__docs__search"),
        vec![(false, "searched".into())],
        "{events:?}"
    );
}
