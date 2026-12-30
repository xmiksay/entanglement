//! The run-against-the-registry step (issue #451): reached by a straight
//! `Allow`, an approval, and the `Control` bypass alike, so every path runs
//! a call identically — state tools, pre-dispatch argument validation,
//! `FileChange` capture, the loop-breaker, `load_skill` posture. A script's
//! call additionally runs under the script's remaining budget (ADR-0227).

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use entanglement_core::{Holly, OutEvent, SessionId, ToolCall};

use crate::arg_validate;
use crate::skills::load_skill::parse_skill_id;
use crate::tool_names::LOAD_SKILL_TOOL;
use crate::tool_runner::call_grader::{self, CallGrader};
use crate::tools::{ToolExecution, ToolRegistry};

use super::{Call, Declined, Dispatcher, Outcome, Via};

impl Dispatcher {
    pub(super) async fn execute(&self, tools: &ToolRegistry, call: Call, via: Via<'_>) -> Outcome {
        let Call {
            request_id,
            tool,
            input,
            envelope,
            script_path,
            budget_key,
        } = call;
        let session = &self.session;
        // `update_tasks` carries no host resource (#231, ADR-0049): emit its
        // snapshot on a fresh seq (#157) and ack.
        if crate::plan_tasks::is_state_tool(&tool) {
            self.holly.emit_for_session(session, |seq| {
                crate::plan_tasks::state_event(session, seq, &tool, &input)
                    .expect("is_state_tool ⇒ state_event is Some")
            });
            return Outcome::text(crate::plan_tasks::ack(&tool).to_string(), false);
        }
        // Pre-dispatch argument validation (#560, ADR-0196 §6): a schema
        // violation never reaches `Tool::run`.
        if let Some(spec) = tools.spec_for(&tool) {
            if let Some(mut violation) = arg_validate::validate(&spec.schema, &input) {
                // Core's `mcp` unwrap collapsed any duplicate key under
                // `args`; the envelope still carries it.
                if let Some(env) = &envelope {
                    violation.duplicate_keys = arg_validate::find_duplicate_keys(&env.input);
                }
                tracing::warn!(
                    tool = %tool,
                    violation = ?violation.lines(),
                    "tool call failed pre-dispatch schema validation"
                );
                let reader = match via {
                    // An MCP schema reaches the model only in a tool result;
                    // a repeat violation points back instead of resending it.
                    Via::Model => arg_validate::Reader::Model {
                        schema_delivered: self.mark_delivered(&tool),
                    },
                    // A script's decline lands in the script, never in the
                    // model's context: it neither marks the schema delivered
                    // nor may point back at one (#844).
                    Via::Script(_) => arg_validate::Reader::Script {
                        script_path: script_path.as_deref(),
                    },
                };
                let mut output = arg_validate::decline_text(&spec, &violation, reader);
                if self.note_failure(via, &tool, &input, true) {
                    output.push_str("\n\n");
                    output.push_str(arg_validate::LOOP_BREAKER_NOTE);
                }
                // A script sees a decline as an `invalid` call, not a
                // failure of a tool that never ran (#1019).
                if let Via::Script(_) = via {
                    return Outcome::Refused(Declined::Invalid, output);
                }
                return Outcome::text(output, true);
            }
        }
        // Graded and cleared on the input as the script made it; the
        // budget the call may still spend goes in only now.
        let input = match (budget_key, via) {
            (Some(key), Via::Script(sc)) => sc.with_budget(&input, key),
            _ => input,
        };
        // The call's own grading context, reachable mid-run for targets it
        // reaches beyond its argument (redirect hops, #808/ADR-0225).
        let grader = CallGrader {
            tools: tools.clone(),
            resolver: self.resolver.clone(),
            chain: self.chain.clone(),
            grants: self.grants.clone(),
            session: session.clone(),
            mode: self.mode.clone(),
            root: self.grading_root.clone(),
            run_all: matches!(via, Via::Script(sc) if sc.run_all()),
        };
        let tool_call = ToolCall {
            id: request_id,
            name: tool.clone(),
            input: input.clone(),
            provider_meta: None,
        };
        let started = std::time::Instant::now();
        let unbounded = tools.get(&tool).is_some_and(|t| t.script_unbounded());
        // A test run's write is real, but no record of the session's (#1042).
        let record = !matches!(via, Via::Script(sc) if sc.testing());
        if matches!(via, Via::Script(_)) && shielded(tools, &tool) {
            let execution = self.run_shielded(tools, grader, tool_call, record).await;
            return self.ran(via, &tool, &input, started, execution);
        }
        let run = crate::file_change::capture_and_emit_if(
            record,
            &self.holly,
            session,
            call_grader::scope(grader, tools.execute(&tool_call, session)),
        );
        let execution = match via.budget(unbounded) {
            Some(budget) => match tokio::time::timeout(budget, run).await {
                Ok(execution) => execution,
                Err(_) => {
                    return Outcome::TimedOut(format!(
                        "binding `{tool}` was cut off at the script's time budget — it may or \
                         may not have taken effect"
                    ))
                }
            },
            None => run.await,
        };
        self.ran(via, &tool, &input, started, execution)
    }

    /// A script's tracked write on its own task (#1019): a `Stop` or a
    /// background `kill` drops the script — and with it this future — but
    /// never the write half-done: it finishes, and records its `FileChange`
    /// (and the head's per-write backup) under the call's `ToolExec`
    /// scope, after the script is gone.
    async fn run_shielded(
        &self,
        tools: &ToolRegistry,
        grader: CallGrader,
        tool_call: ToolCall,
        record: bool,
    ) -> ToolExecution {
        let tool = tool_call.name.clone();
        let (holly, session, tools) = (self.holly.clone(), self.session.clone(), tools.clone());
        let scope = crate::exec_scope::current_exec_scope();
        let run = async move {
            let run = crate::file_change::capture_and_emit_if(
                record,
                &holly,
                &session,
                call_grader::scope(grader, tools.execute(&tool_call, &session)),
            );
            match scope {
                Some(crate::exec_scope::ExecScope::Seq(seq)) => {
                    crate::exec_scope::with_exec_seq(seq, run).await
                }
                Some(crate::exec_scope::ExecScope::Adopted) => {
                    crate::exec_scope::without_exec_seq(run).await
                }
                None => run.await,
            }
        };
        match tokio::spawn(run).await {
            Ok(execution) => execution,
            Err(e) => ToolExecution {
                content: crate::tools::text_parts(format!("tool `{tool}` failed: {e}")),
                is_error: true,
                exit_code: None,
                streams: None,
            },
        }
    }

    /// The [`Outcome`] of a call that ran.
    fn ran(
        &self,
        via: Via<'_>,
        tool: &str,
        input: &str,
        started: std::time::Instant,
        execution: ToolExecution,
    ) -> Outcome {
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let ToolExecution {
            mut content,
            is_error,
            exit_code,
            streams,
        } = execution;
        let mut output_text = entanglement_core::content_text(&content);
        // Two identical failing calls in a row mean the schema was never the
        // problem (#560, ADR-0196 §6).
        if self.note_failure(via, tool, input, is_error) && is_error {
            output_text.push_str("\n\n");
            output_text.push_str(arg_validate::LOOP_BREAKER_NOTE);
            content.push(entanglement_core::ContentPart::text(format!(
                "\n\n{}",
                arg_validate::LOOP_BREAKER_NOTE
            )));
        }
        if tool == LOAD_SKILL_TOOL {
            activate_skill(&self.holly, &self.active_skill, &self.session, &output_text);
        }
        Outcome::Ran {
            content,
            is_error,
            duration_ms: Some(duration_ms),
            exit_code,
            streams,
        }
    }

    /// Mark `tool`'s schema delivered to this session, returning whether it
    /// already was.
    fn mark_delivered(&self, tool: &str) -> bool {
        let mut delivered = self
            .advertising
            .delivered
            .lock()
            .expect("delivered-schema mutex poisoned");
        let seen = delivered.contains(&self.session, tool);
        delivered.mark(&self.session, tool);
        seen
    }

    /// Feed the loop-breaker, returning whether this repeats the previous
    /// failure. Only model calls count: the streak is about the model
    /// retrying one shape, and a script's calls in between must neither
    /// trip nor reset it (#844).
    fn note_failure(&self, via: Via<'_>, tool: &str, input: &str, is_error: bool) -> bool {
        matches!(via, Via::Model) && self.validation.note(&self.session, tool, input, is_error)
    }
}

/// Whether a script's call to `tool` runs [shielded](Dispatcher::run_shielded):
/// a [`script_unbounded`](crate::tools::Tool::script_unbounded) tool that
/// is no command — a write a dropped future could leave half-done. A
/// command is not shielded: its drop guard kills it, and exec changes are
/// never tracked (ADR-0212).
fn shielded(tools: &ToolRegistry, tool: &str) -> bool {
    tools.get(tool).is_some_and(|t| {
        t.script_unbounded()
            && !t
                .capabilities()
                .contains(&crate::capability::Capability::Exec)
    })
}

/// Record `session`'s skill-active posture (#400, ADR-0106; posture-only
/// since ADR-0194) from a `load_skill` result's `skill_id:` header and tell
/// any listening head; a failed load (no header) is a no-op.
fn activate_skill(
    holly: &Holly,
    active_skill: &Arc<Mutex<HashSet<SessionId>>>,
    session: &SessionId,
    result: &str,
) {
    let Some(skill_id) = parse_skill_id(result) else {
        return;
    };
    active_skill
        .lock()
        .expect("active-skill mutex poisoned")
        .insert(session.clone());
    holly.emit_for_session(session, |seq| OutEvent::SkillActive {
        session: session.clone(),
        seq,
        skill_id: Some(skill_id.to_string()),
        allowed_tools: None,
    });
}
