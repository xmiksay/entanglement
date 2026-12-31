//! An offline, deterministic model standing in for a real provider — no key,
//! no network. It plays a tiny script keyed on the last user prompt so the
//! example drives real tool round-trips (a sub-agent, a script calling the
//! embedder's bindings) instead of only echoing.

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, Llm, LlmRequest, LlmResponse, LlmStream, Message, MessageRole, ToolCall,
};
use serde_json::json;

pub struct OfflineModel;

#[async_trait]
impl Llm for OfflineModel {
    async fn stream(&mut self, req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        let answered = req.messages.last().map(|m| m.role) == Some(MessageRole::Tool);
        let reply = if answered {
            // Summarize this round's tool results, as a model would.
            text(&format!("done: {}", tool_results(req.messages).join(" | ")))
        } else {
            let prompt = last_prompt(req.messages);
            if let Some(topic) = prompt.strip_prefix("delegate: ") {
                // The root: look at the models it may pick, and hand the
                // research to the `researcher` sub-agent profile.
                calls(vec![
                    ("models", "list_models", json!({})),
                    (
                        "delegate",
                        "agent",
                        json!({ "agent": "researcher", "prompt": format!("research: {topic}") }),
                    ),
                ])
            } else if let Some(topic) = prompt.strip_prefix("research: ") {
                // The sub-agent: a script over the tenant's own library,
                // which calls the embedder's `kb::` bindings.
                let source = format!("digest::run({topic:?}).await");
                calls(vec![("digest", "script", json!({ "script": source }))])
            } else if let Some(page) = prompt.strip_prefix("publish: ") {
                // A write the tenant's rules ask for: the call parks a card.
                let source = format!("kb::publish({page:?}).await");
                calls(vec![("publish", "script", json!({ "script": source }))])
            } else if prompt == "models" {
                calls(vec![("models", "list_models", json!({}))])
            } else if prompt == "servers" {
                calls(vec![("servers", "list_mcp", json!({}))])
            } else {
                text(&format!("ack {prompt}"))
            }
        };
        Ok(reply)
    }
}

/// The last real user prompt — skipping the engine's per-round notices.
fn last_prompt(messages: &[Message]) -> String {
    messages
        .iter()
        .rev()
        .find(|m| m.role == MessageRole::User && !m.text().starts_with('['))
        .map(|m| m.text())
        .unwrap_or_default()
}

/// The trailing tool results, in order.
fn tool_results(messages: &[Message]) -> Vec<String> {
    let mut results: Vec<String> = messages
        .iter()
        .rev()
        .take_while(|m| m.role == MessageRole::Tool)
        .map(|m| m.text())
        .collect();
    results.reverse();
    results
}

fn text(t: &str) -> LlmStream {
    stream_from_response(LlmResponse {
        text: t.into(),
        ..Default::default()
    })
}

fn calls(calls: Vec<(&str, &str, serde_json::Value)>) -> LlmStream {
    stream_from_response(LlmResponse {
        tool_calls: calls
            .into_iter()
            .map(|(id, name, input)| ToolCall {
                id: id.into(),
                name: name.into(),
                input: input.to_string(),
                provider_meta: None,
            })
            .collect(),
        ..Default::default()
    })
}
