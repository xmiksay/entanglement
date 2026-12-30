//! `agent_send` — send a follow-up prompt to a sub-agent already launched
//! with `agent`, instead of talking to it exactly once (#609, ADR-0162).
//!
//! The child→parent channel already existed: [`crate::subagent::collect_child_answer`]
//! ends its wait on **any** `Done` carrying text, so a child that concludes
//! "I'm blocked, advise" already unparks its parent today. The only missing
//! piece was the reply — `InMsg::Prompt` is session-addressed with no parent/
//! child restriction, and a child session task stays alive after its turn
//! ends, so prompting it starts a fresh turn on its existing context. This
//! module is structurally "a launcher against an existing session": it shares
//! the `background` flag ([ADR-0161](../../../docs/adr/archive/0161-unified-async-work-background-flag-and-one-poll.md))
//! and the [`collect_child_answer`][crate::subagent::collect_child_answer]
//! wait with `agent`, and reuses [`AgentRegistry`] for both the descendant
//! check (a handle is only ever sendable by the session that launched it) and
//! the completion bookkeeping `poll` reads.
//!
//! **Refusals are load-bearing** (ADR-0162 §4): a closed (tombstoned) or
//! hibernated child must never be silently prompted. A hibernated child's
//! session task is gone from memory — the engine-wide supervisor's
//! lazy-`Prompt` path would otherwise respawn a *blank* session wearing the
//! right id, discarding its context. [`AgentRegistry::begin_send`] resolves
//! ownership and lifecycle in one lock acquisition and this module never
//! calls `Holly::send` unless it returns `Ok` — or `Resume`, when the engine
//! resumes a hibernated id lazily from the embedder's log (#1026).

use std::time::Duration;

use entanglement_core::{AgentState, ContentPart, Holly, InMsg, OutEvent, SessionId, ToolSpec};
use tokio::sync::broadcast::{error::RecvError, Receiver};

use crate::agent_registry::{AgentRegistry, SendOutcome};
use crate::retained_output::RetainedOutputRegistry;
use crate::seam::reply;
use crate::subagent::{collect_child_turn, format_agent_answer, ChildTurn, Finisher};
use crate::tool_names::AGENT_SEND_TOOL;

/// The `agent_send` tool schema advertised to the model, alongside `agent`
/// (#609, ADR-0162) — appended by [`crate::subagent::agent_specs`], now
/// unconditionally advertised like `agent` itself (ADR-0207 §4/§6/§9): it is
/// only useful against a handle `agent` already produced (ADR-0207 §7
/// retires the `propose_plan` sponsored build handoff this once also
/// re-engaged), but withholding it per profile is exactly the kind of
/// agent-dependent advertisement ADR-0207 §9 retires.
pub fn agent_send_spec() -> ToolSpec {
    ToolSpec::with_schema(
        AGENT_SEND_TOOL,
        "Send a follow-up prompt to a sub-agent you already launched with \
         agent. Use this to steer a child that's still working, or follow \
         up with one that already finished, instead of spawning a fresh \
         one. Blocks until the child's next answer by default, exactly like \
         agent; pass background: true to return immediately and collect the \
         answer later with poll. Refused for an agent_id you didn't launch, \
         or one whose session has closed; one that has hibernated is resumed \
         if the host supports it, else refused.",
        serde_json::json!({
            "type": "object",
            "properties": {
                "agent_id": {
                    "type": "string",
                    "description": "The handle of a sub-agent you launched — from \
                        agent's reply/handle."
                },
                "prompt": {
                    "type": "string",
                    "description": "The message to send the sub-agent."
                },
                "background": {
                    "type": "boolean",
                    "description": "Return immediately instead of waiting for the \
                        sub-agent's next answer. Poll the same agent_id with \
                        `poll` to collect it later. Default false (blocks until \
                        the sub-agent's next answer)."
                }
            },
            "required": ["agent_id", "prompt"]
        }),
    )
}

struct SendInput {
    agent_id: String,
    prompt: String,
    background: bool,
}

/// Parse the `agent_send` tool input. `None` when `agent_id`/`prompt` is
/// missing or empty, or the input isn't a JSON object — the caller replies
/// with guidance rather than silently picking a default (unlike `agent`,
/// there is no sane default target here).
fn parse_input(input: &str) -> Option<SendInput> {
    let v: serde_json::Value = serde_json::from_str(input).ok()?;
    // Trimmed exactly as `permission_arg` grades it (ADR-0235), so the
    // handle resolved is the handle graded.
    let agent_id = v
        .get("agent_id")
        .and_then(|a| a.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let prompt = v
        .get("prompt")
        .and_then(|p| p.as_str())
        .filter(|s| !s.is_empty())?
        .to_string();
    let background = v
        .get("background")
        .and_then(|b| b.as_bool())
        .unwrap_or(false);
    Some(SendInput {
        agent_id,
        prompt,
        background,
    })
}

/// Orchestrate one `agent_send` call (#609, ADR-0162): resolve `agent_id`
/// against `registry` (ownership + lifecycle, [`AgentRegistry::begin_send`]),
/// refuse clearly on anything but a live child owned by `parent`, then send
/// `InMsg::Prompt` and either reply immediately (`background: true`) or park
/// on [`collect_child_answer`] for the child's next answer — the same guard
/// path and wait `agent`'s blocking route takes, starting from `Prompt`
/// instead of `Spawn`.
///
/// `events` must be a receiver subscribed *before* this call runs (the caller
/// subscribes synchronously in the tool executor's single-threaded loop), so
/// the child's events can't race ahead of the watcher — mirrors
/// [`crate::subagent::launch_subagent`]/[`crate::subagent::run_agent`].
#[allow(clippy::too_many_arguments)]
pub async fn run_agent_send(
    holly: Holly,
    mut events: Receiver<OutEvent>,
    registry: AgentRegistry,
    retained: RetainedOutputRegistry,
    parent: SessionId,
    request_id: String,
    input: String,
    // Resumes a hibernated child, and settles it once it answered (#1026).
    finish: Finisher,
) {
    let Some(parsed) = parse_input(&input) else {
        reply(
            &holly,
            parent,
            request_id,
            "agent_send: requires a non-empty `agent_id` and `prompt`".to_string(),
            true,
        )
        .await;
        return;
    };
    let child = SessionId::new(parsed.agent_id.clone());

    // The lifecycle fold that moves a handle across compactions reads a lossy
    // broadcast; re-derive ownership and the live session from the engine's
    // directory first (ADR-0234).
    // Held to the prompt's send: a finished child's retire is then wholly
    // before or after this send (#1026).
    let order = finish.order(&child).await;
    registry.heal_from(&holly);
    let resume = finish.resumes_hibernated();
    let (status_tx, started, target, prior) =
        match begin(&registry, &parent, &child, &parsed.agent_id, resume) {
            Ok(v) => v,
            Err(refusal) => {
                drop(order);
                reply(&holly, parent, request_id, refusal, true).await;
                return;
            }
        };

    let content = vec![ContentPart::text(parsed.prompt)];
    let sent = holly
        .send(InMsg::Prompt {
            session: target.clone(),
            content,
        })
        .await;
    drop(order);
    if sent.is_err() {
        reply(
            &holly,
            parent,
            request_id,
            "agent_send: engine inbox closed".to_string(),
            true,
        )
        .await;
        return;
    }

    // Whether the call already has its reply: then the answer is only
    // recorded, for `poll`.
    let mut replied = false;
    if let Some(prior) = prior {
        match await_resumed(&holly, &mut events, &target).await {
            Resumed::Yes => {}
            Resumed::Failed(why) => {
                // Not an answer of the child's: its last one stays pollable.
                let _ = status_tx.send(prior);
                let refusal = format!("agent_send: could not resume sub-agent `{child}`: {why}");
                reply(&holly, parent, request_id, refusal, true).await;
                return;
            }
            // The prompt stays queued behind the load: the child is
            // running from here, watched below, its answer left to `poll`.
            Resumed::Pending => {
                let pending = format!(
                    "agent_send: sub-agent `{child}` is still resuming after {}s; \
                     the prompt stays queued — call poll with this agent_id to \
                     collect its answer.",
                    RESUME_WAIT.as_secs()
                );
                reply(&holly, parent.clone(), request_id.clone(), pending, true).await;
                replied = true;
            }
        }
    }

    if !replied && parsed.background {
        replied = true;
        reply(
            &holly,
            parent.clone(),
            request_id.clone(),
            format!(
                "Prompt sent to sub-agent `{child}`. It does not wait for an \
                 answer — call poll with this agent_id to await its reply."
            ),
            false,
        )
        .await;
    } else if !replied {
        holly.emit_status(&parent, AgentState::WaitingAgent);
    }

    let ChildTurn { answer, settled } =
        collect_child_turn(&holly, &parent, &mut events, &target).await;
    let elapsed = started.elapsed();
    let _ = status_tx.send(crate::agent_registry::AgentStatus::Complete {
        answer: answer.clone(),
        elapsed,
    });
    finish.settle(&holly, &registry, settled.as_ref()).await;

    if !replied {
        reply(
            &holly,
            parent.clone(),
            request_id,
            format_agent_answer(&child, elapsed, answer, &retained, Some(&parent)),
            false,
        )
        .await;
    }
}

/// Resolve [`AgentRegistry::begin_send`] into either the fresh watch sender
/// to drive, or the exact refusal text to reply with — pulled out of
/// [`run_agent_send`] so the message mapping is testable without a `Holly` or
/// a live turn to park a `ToolResult` against (the registry's own ownership +
/// lifecycle contract is unit-tested directly in `agent_registry.rs`; this is
/// only the message mapping on top of it).
fn begin(
    registry: &AgentRegistry,
    parent: &SessionId,
    child: &SessionId,
    agent_id: &str,
    resume: bool,
) -> Result<
    (
        tokio::sync::watch::Sender<crate::agent_registry::AgentStatus>,
        std::time::Instant,
        SessionId,
        Option<crate::agent_registry::AgentStatus>,
    ),
    String,
> {
    match registry.begin_send(parent, child, resume) {
        SendOutcome::Ok(tx, started, target) => Ok((tx, started, target, None)),
        SendOutcome::Resume(tx, started, target, prior) => Ok((tx, started, target, Some(prior))),
        SendOutcome::Unknown => Err(unknown_message(agent_id)),
        SendOutcome::Closed => Err(closed_message(agent_id)),
        SendOutcome::Hibernated => Err(hibernated_message(agent_id)),
    }
}

/// Unknown-handle refusal (mirrors `poll`'s convention): the same message for
/// "never launched" and "belongs to someone else", so a stranger's guess
/// can't confirm existence.
fn unknown_message(agent_id: &str) -> String {
    format!(
        "agent_send: unknown agent_id `{agent_id}` — it was never launched by \
         this session (use the agent_id from agent's reply)."
    )
}

/// ADR-0162 §4: a closed (tombstoned) child refuses clearly — the id is spent
/// and can never run again.
fn closed_message(agent_id: &str) -> String {
    format!(
        "agent_send: sub-agent `{agent_id}` has closed — its session ended and \
         cannot be sent another prompt. Its last answer stays readable with \
         poll; spawn a fresh sub-agent with agent to continue the work."
    )
}

/// How long [`await_resumed`] waits for the embedder's loader: a bound on
/// a loader that never answers, not a budget a working one comes near.
const RESUME_WAIT: Duration = Duration::from_secs(30);

/// How [`await_resumed`] ended.
enum Resumed {
    Yes,
    /// The load was refused or failed: the prompt never runs.
    Failed(String),
    /// No word within [`RESUME_WAIT`]: the load may still land, and the
    /// prompt queued behind it run.
    Pending,
}

/// Wait for the prompt to resume `target` (#1026): its `SessionStarted`,
/// or the `Error` a refused or failed load answers the prompt with (core's
/// `refuse_queued` gives a refused `Prompt` only that `Error`, no `Done`).
async fn await_resumed(
    holly: &Holly,
    events: &mut Receiver<OutEvent>,
    target: &SessionId,
) -> Resumed {
    // Registered once its replay succeeded, so a failed load never is.
    let resumed = || holly.session_info(target).is_some() && holly.is_live(target);
    let wait = async {
        loop {
            match events.recv().await {
                Ok(OutEvent::SessionStarted { session, .. }) if &session == target => {
                    return Resumed::Yes
                }
                Ok(OutEvent::Error {
                    session, message, ..
                }) if &session == target => return Resumed::Failed(message),
                Ok(_) => {}
                // The start or the refusal may be among the missed events:
                // the directory says which, or the wait goes on.
                Err(RecvError::Lagged(_)) if resumed() => return Resumed::Yes,
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return Resumed::Failed("engine closed".to_string()),
            }
        }
    };
    match tokio::time::timeout(RESUME_WAIT, wait).await {
        Ok(outcome) => outcome,
        Err(_) if resumed() => Resumed::Yes,
        Err(_) => Resumed::Pending,
    }
}

/// ADR-0162 §4: a hibernated child refuses loudly instead of silently
/// respawning blank. Its context isn't lost — a head can resume it — but this
/// tool can't do that from inside a running turn.
fn hibernated_message(agent_id: &str) -> String {
    format!(
        "agent_send: sub-agent `{agent_id}` has hibernated (evicted from \
         memory to free resources) — sending it a prompt now would silently \
         start it over with no memory of its prior work, so this is refused. \
         Its context is not lost: a resume brings it back, but that isn't \
         something this tool can trigger. Treat it as unreachable for now — \
         if the work still needs doing, spawn a fresh sub-agent instead."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_input_reads_agent_id_prompt_and_background() {
        let p =
            parse_input(r#"{"agent_id":"s-abc","prompt":"keep going","background":true}"#).unwrap();
        assert_eq!(p.agent_id, "s-abc");
        assert_eq!(p.prompt, "keep going");
        assert!(p.background);
    }

    /// ADR-0235: the id resolved is the id graded — both trimmed.
    #[test]
    fn parse_input_resolves_the_same_trimmed_id_permission_grades() {
        let input = r#"{"agent_id":"  s-abc ","prompt":"hi"}"#;
        let p = parse_input(input).unwrap();
        assert_eq!(p.agent_id, "s-abc");
        assert_eq!(
            crate::permission::permission_arg(&crate::ToolRegistry::new(), AGENT_SEND_TOOL, input)
                .as_deref(),
            Some(p.agent_id.as_str())
        );
        assert!(parse_input(r#"{"agent_id":"   ","prompt":"hi"}"#).is_none());
    }

    #[test]
    fn parse_input_defaults_background_to_false() {
        let p = parse_input(r#"{"agent_id":"s-abc","prompt":"hi"}"#).unwrap();
        assert!(!p.background);
    }

    #[test]
    fn parse_input_rejects_missing_or_empty_fields() {
        assert!(parse_input(r#"{"prompt":"hi"}"#).is_none());
        assert!(parse_input(r#"{"agent_id":"s-abc"}"#).is_none());
        assert!(parse_input(r#"{"agent_id":"","prompt":"hi"}"#).is_none());
        assert!(parse_input(r#"{"agent_id":"s-abc","prompt":""}"#).is_none());
        assert!(parse_input("not json").is_none());
    }

    /// #609: a call for an `agent_id` this session never launched refuses
    /// with the same message an outright-nonexistent handle gets — a
    /// stranger's guess (or a typo) can't confirm existence, and neither
    /// case ever reaches `Holly::send`.
    #[test]
    fn begin_refuses_an_unknown_handle() {
        let registry = AgentRegistry::default();
        let parent = SessionId::new("parent");
        let child = SessionId::new("s-nope");

        let err = begin(&registry, &parent, &child, "s-nope", false).unwrap_err();
        assert!(err.contains("unknown agent_id"), "{err}");
    }

    #[test]
    fn begin_refuses_a_stranger() {
        let registry = AgentRegistry::default();
        let owner = SessionId::new("owner");
        let stranger = SessionId::new("stranger");
        let child = SessionId::new("child");
        registry.register(child.clone(), owner, "build".to_string());

        let err = begin(&registry, &stranger, &child, "child", false).unwrap_err();
        assert!(err.contains("unknown agent_id"), "{err}");
    }

    #[test]
    fn begin_refuses_a_closed_child() {
        let registry = AgentRegistry::default();
        let parent = SessionId::new("parent2");
        let child = SessionId::new("child2");
        registry.register(child.clone(), parent.clone(), "build".to_string());
        registry.mark_closed(&child);

        let err = begin(&registry, &parent, &child, "child2", false).unwrap_err();
        assert!(err.contains("closed"), "{err}");
    }

    #[test]
    fn begin_refuses_a_hibernated_child() {
        let registry = AgentRegistry::default();
        let parent = SessionId::new("parent3");
        let child = SessionId::new("child3");
        registry.register(child.clone(), parent.clone(), "build".to_string());
        registry.mark_hibernated(&child);

        let err = begin(&registry, &parent, &child, "child3", false).unwrap_err();
        assert!(err.contains("hibernated"), "{err}");
    }

    #[test]
    fn begin_accepts_a_live_owned_child() {
        let registry = AgentRegistry::default();
        let parent = SessionId::new("parent4");
        let child = SessionId::new("child4");
        registry.register(child.clone(), parent.clone(), "build".to_string());

        assert!(begin(&registry, &parent, &child, "child4", false).is_ok());
    }
}
