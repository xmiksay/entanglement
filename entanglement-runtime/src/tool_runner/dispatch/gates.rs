//! The gate ladder every call climbs, model-issued or script-issued
//! (ADR-0227): resolve the tool (lazy MCP connect), the `Control` bypass,
//! the resolver's grade + grants, the credentialed-`http` gate — then run,
//! refuse, or park for approval.

use entanglement_core::Permission;

use crate::capability::{self, Capability};
use crate::policy::{deny_text, AskReason, Grade};
use crate::tools::ToolRegistry;
use crate::{mode, run_limits};

use super::decision::Prompt;
use super::grade::{grade_call, graded_name, GradeInputs};
use super::{script, Call, Declined, Dispatcher, Outcome, ScriptCall, Via};

/// What [`Dispatcher::clear`] decided: run, or refuse with the reason.
pub(super) enum Cleared {
    Run,
    Refused(Declined, String),
}

impl Dispatcher {
    /// Grade and run one call. `None` when a `Stop` unwound it.
    pub(crate) async fn run(&self, call: Call, via: Via<'_>) -> Option<Outcome> {
        if let Via::Script(_) = via {
            if let Some(why) = script::unreachable(&call.tool, &self.tools) {
                return Some(Outcome::Refused(Declined::Invalid, why));
            }
        }
        // A hallucinated name can never execute, so it is refused before the
        // ladder (#437) — after a lazy MCP connect had its chance (ADR-0201):
        // nothing connects at startup, so an unregistered `mcp__*` name
        // usually just means "not connected yet".
        let tools = match self.resolve_tools(&call.tool, via).await {
            Ok(tools) => tools,
            Err(msg) => return Some(Outcome::Refused(Declined::Invalid, msg)),
        };
        // ADR-0207 §3: a Control-only tool reads/orchestrates session state
        // and is never graded (a script never gets here — `unreachable`);
        // the spawning pair is the exception (ADR-0232), gated in [`Self::gate`].
        if capability::bypasses_grading(&call.tool, capability::capability_of(&call.tool, &tools)) {
            return Some(self.execute(&tools, call, via).await);
        }
        Some(match self.clear(&tools, &call, via).await? {
            Cleared::Run => self.execute(&tools, call, via).await,
            Cleared::Refused(declined, why) => Outcome::Refused(declined, why),
        })
    }

    /// The whole ladder for a model call whose route runs its own handler
    /// once cleared — `agent`/`agent_send` (ADR-0232): grade, mode deny,
    /// the unattended collapse and the approval park, the same rungs as
    /// any tool. `Err` is the refusal text the model sees; `None` when a
    /// `Stop` unwound the park.
    pub(crate) async fn gate(&self, call: &Call) -> Option<Result<(), String>> {
        Some(match self.clear(&self.tools, call, Via::Model).await? {
            Cleared::Run => Ok(()),
            Cleared::Refused(_, why) => Err(why),
        })
    }

    /// Every gate short of execution: grade + grants, the resolver's deny,
    /// the credentialed-`http` gate, the unattended collapse and the
    /// approval park. `None` when a `Stop` unwound the park.
    async fn clear(&self, tools: &ToolRegistry, call: &Call, via: Via<'_>) -> Option<Cleared> {
        // A test run (#1042) or a read-confined run (#1048) refuses before
        // grading — a pluggable resolver is never asked about a call that
        // cannot run.
        if let Via::Script(sc) = via {
            if let Some(why) = self.script_refusal(tools, call, sc) {
                return Some(Cleared::Refused(Declined::Denied, why));
            }
        }
        let (grade, arg) = self.grade(tools, &call.tool, &call.input).await;
        // A refusal names what was graded (ADR-0249), as the card does.
        let graded = graded_name(tools, &call.tool, &call.input);
        // ADR-0207 §4: absolute, no prompt — names the way out, or gives
        // the resolver's own reason (#964).
        let (perm, reason) = match grade {
            Grade::Deny(reason) => {
                return Some(Cleared::Refused(
                    Declined::Denied,
                    deny_text(&graded, &self.mode, reason),
                ))
            }
            Grade::Allow => (Permission::Allow, None),
            Grade::Ask(reason) => (Permission::Ask, reason),
        };
        // ADR-0227: a credentialed `http` call forces one approval per host
        // per session, whatever the grade.
        let host = self
            .http_gate
            .credentialed_host(&call.tool, &call.input)
            .filter(|host| !self.http_gate.is_approved(&self.session, host));
        let floored = self.floored(tools, &call.tool, &call.input);
        // ADR-0228: a trusted script, or one the user chose **Run all** for,
        // passes every remaining gate — a graded `Ask` (a resolver's
        // reasoned one included) and the credentialed-`http` approval. The
        // denies above (mode, ceiling) already won. A floored write is the
        // exception for **Run all**: approving a script once must not let
        // it author trusted code unseen, so that write gets its own card. A
        // trusted script's writes are its owner's, and pass.
        if let Via::Script(sc) = via {
            if sc.run_all() && (!floored || sc.trusted()) {
                return Some(Cleared::Run);
            }
        }
        // A test run (#1042) parks nothing and touches no approval state:
        // what would ask is refused. Read-only, it never reaches the
        // credentialed `http` gate (`http` is `exec`).
        if matches!(via, Via::Script(sc) if sc.testing()) {
            return Some(if perm == Permission::Allow && host.is_none() {
                Cleared::Run
            } else {
                Cleared::Refused(
                    Declined::Denied,
                    format!("tool `{graded}` needs approval — a test run never asks"),
                )
            });
        }
        let unattended = run_limits::unattended(&self.limits, &self.attendance, &self.chain);
        if let Some(host) = &host {
            if unattended {
                return Some(
                    if perm == Permission::Allow && self.explicit_http_allow(&arg) {
                        Cleared::Run
                    } else {
                        Cleared::Refused(
                            Declined::Denied,
                            format!(
                                "tool `{graded}` refused — an authenticated call to {host} needs \
                             approval and mode `{}` is unattended; an explicit `http(...)` allow \
                             rule permits it",
                                self.mode
                            ),
                        )
                    },
                );
            }
        }
        if host.is_none() {
            if perm == Permission::Allow {
                return Some(Cleared::Run);
            }
            // A script asks once per exact call per run (tool + full input).
            if let Via::Script(sc) = via {
                if sc.was_approved(&call.tool, &call.input) {
                    return Some(Cleared::Run);
                }
            }
            // ADR-0207 §11: unattended, a first `Ask` collapses to a denial;
            // a repeat of the same call — graded by the same rule, ADR-0247
            // — parks (bounded by the timeout). A script never repeats
            // (#1048): retrying a call (same argument) its run was refused is
            // refused again, while the model's direct repeat or a relaunch
            // (a new run) making it escalates.
            if unattended && !self.escalates(call, &graded, arg.as_deref(), via) {
                if let Via::Script(sc) = via {
                    sc.refused(&graded, arg.as_deref());
                }
                return Some(Cleared::Refused(
                    Declined::Denied,
                    self.unattended_refusal(&graded, reason.as_ref(), via),
                ));
            }
        }
        let prompt = match host {
            Some(host) => Prompt::Host(host),
            None => Prompt::Grade(reason),
        };
        self.park(call, via, arg, prompt, floored).await
    }

    /// The grade (mode grade, grants, the write floor) — the first rung of
    /// every call, shared with `script`'s own launch (ADR-0228).
    ///
    /// A tool returning [`CallGrading`][crate::tools::CallGrading] from its
    /// `call_grading(input)` is graded under the target name and capabilities
    /// it returns (ADR-0249): the resolver, the grants and the
    /// approval card all see the target, not the envelope tool.
    pub(crate) async fn grade(
        &self,
        tools: &ToolRegistry,
        tool: &str,
        input: &str,
    ) -> (Grade, Option<String>) {
        // A per-call grading override: the tool tells us what name and
        // capabilities to grade as (e.g. an embedder's `invoke` -> its target).
        let call_grade = tools.get(tool).and_then(|t| t.call_grading(input));
        let graded = call_grade.as_ref().map_or(tool, |cg| cg.name.as_str());
        let capabilities = call_grade.as_ref().map(|cg| cg.capabilities);
        self.grade_as(tools, graded, input, capabilities).await
    }

    /// [`grade`](Self::grade) of `tool` under `capabilities` instead of its
    /// declared set (`None`: the declared set) — a read-graded `script`
    /// launch (#1048) grades on its read capability alone.
    pub(crate) async fn grade_as(
        &self,
        tools: &ToolRegistry,
        tool: &str,
        input: &str,
        capabilities: Option<&[Capability]>,
    ) -> (Grade, Option<String>) {
        let inputs = GradeInputs {
            tools,
            resolver: &*self.resolver,
            chain: &self.chain,
            grants: &*self.grants,
            session: &self.session,
            mode: &self.mode,
            root: self.grading_root.as_deref(),
            floor: Some((&*self.trust, self.files_root.as_path())),
            // `resolve_effective` falls back to the declared capabilities of
            // the tool in this call's snapshot.
            capability_override: capabilities,
        };
        grade_call(&inputs, tool, input).await
    }

    /// Why a script's call is refused before grading, `None`: grade it.
    /// A test run (#1042): its session is not live (no folded mode to grade
    /// under — fail closed, whatever the resolver), or what it is graded as
    /// may write or execute (a test run is read-only). A read-confined run
    /// (#1048): the call is not a read and no mode on the chain read-grades
    /// scripts any more — its launch never passed the new mode's card.
    fn script_refusal(&self, tools: &ToolRegistry, call: &Call, sc: &ScriptCall) -> Option<String> {
        if sc.testing() {
            if !self.holly.is_live(&self.session) {
                return Some(format!(
                    "session `{}` is not live — a test run against it runs no graded call",
                    self.session
                ));
            }
            return not_a_read(tools, call)
                .map(|graded| format!("tool `{graded}` refused — a test run is read-only"));
        }
        if !sc.read_confined() || self.chain_read_grades() {
            return None;
        }
        not_a_read(tools, call).map(|graded| {
            format!(
                "tool `{graded}` denied — this script was launched in a read-only mode, and \
                 stays read-only for its whole run; relaunch it to act with mode `{}`'s \
                 authority",
                self.mode
            )
        })
    }

    /// Whether this call is a write the floor carries at `Ask` (ADR-0228) —
    /// in every mode, `auto` included.
    pub(super) fn floored(&self, tools: &ToolRegistry, tool: &str, input: &str) -> bool {
        crate::script_trust::floored_write(tools, tool, input, &self.files_root, &self.trust)
    }

    /// Whether an unattended `Ask` of `call` parks: the session saw the
    /// same call (ADR-0247: the same rule, else the exact argument) refused
    /// earlier this turn — and, from a script, it is not a retry of the
    /// call (graded name + permission argument) its run was refused (#1048). The
    /// session tracker records the call either way, a script's retry
    /// included, so a relaunch — in a later turn too, after a background
    /// run's retry — escalates as its refusal said.
    fn escalates(&self, call: &Call, graded: &str, arg: Option<&str>, via: Via<'_>) -> bool {
        let repeated = self
            .denials
            .record_repeat(&self.session, self.repeat_of(call, arg));
        match via {
            Via::Model => repeated,
            Via::Script(sc) => repeated && !sc.was_refused(graded, arg),
        }
    }

    /// The refusal of an unattended `Ask` that does not park: it says that
    /// the model's repeat in this turn asks the user (#1048) — from a
    /// script, that its own retry does not, and a direct repeat only when
    /// the model can make the call itself (a script-only tool such as
    /// `http` it cannot) — and a resolver's reason why the call needs
    /// asking at all (#968: it reaches outside the project root).
    fn unattended_refusal(&self, graded: &str, reason: Option<&AskReason>, via: Via<'_>) -> String {
        let why = reason.map_or_else(String::new, |w| format!(" ({})", w.text));
        let secs = self.limits.question_timeout;
        let ask = format!("ask the user for a one-time approval (waiting up to {secs}s)");
        let next = match via {
            Via::Model => format!("repeating this call in this turn will {ask}"),
            Via::Script(_) if script_only(&self.tools, graded) => format!(
                "a retry of this exact call inside this script is refused the same way; relaunching the script \
                 in this turn will {ask}"
            ),
            Via::Script(_) => format!(
                "a retry of this exact call inside this script is refused the same way; the model repeating the \
                 call, or relaunching the script, in this turn will {ask}"
            ),
        };
        format!(
            "tool `{graded}` denied{why} — mode `{}` is unattended (no one is watching to \
             approve); {next}",
            self.mode
        )
    }

    /// What makes a retry of `call` the same call (ADR-0247): the session
    /// mode's named rule that graded it `Ask`, else its graded name and
    /// exact argument —
    /// a default grade, or an `Ask` from elsewhere (an ancestor's clamp),
    /// keys on the argument as before.
    fn repeat_of(&self, call: &Call, arg: Option<&str>) -> run_limits::Repeat {
        let tool = &graded_name(&self.tools, &call.tool, &call.input);
        let rule = self.mode_table.get(&self.mode).and_then(|mode| {
            let capabilities = capability::capability_of(tool, &self.tools).unwrap_or(&[]);
            let workdir = crate::permission::permission_workdir(&self.tools, tool, &call.input);
            let kind = crate::permission::permission_scope(&self.tools, tool).arg;
            mode.deciding_rule(tool, capabilities, arg, kind, workdir.as_deref())
        });
        match rule {
            Some((key, Permission::Ask)) => run_limits::Repeat::Rule(key),
            // The graded name: a script's `read_raw` refused, the model's
            // direct `read` of the same path is the repeat.
            _ => run_limits::Repeat::Call {
                tool: tool.clone(),
                arg: arg.map(str::to_string),
            },
        }
    }

    /// Whether the mode carries an explicit, argument-scoped `http(...)`
    /// rule allowing this call — the only thing that lets an unattended mode
    /// make a credentialed call (a class-wide `exec` allow does not).
    fn explicit_http_allow(&self, arg: &Option<String>) -> bool {
        let Some(mode) = self.mode_table.get(&self.mode) else {
            return false;
        };
        let untrusted = |key: &str| self.http_gate.is_untrusted_rule(&self.mode, key);
        mode::rules::scoped_grade(
            &mode.rules,
            crate::tool_names::HTTP_TOOL,
            arg.as_deref(),
            untrusted,
        ) == Some(Permission::Allow)
    }
}

/// The name `call` is graded as when it is not a read — some capability
/// it is graded under is not [`Capability::Read`]; `None` for a read. An
/// unknown or future class is not a read, so it is refused rather than run.
fn not_a_read(tools: &ToolRegistry, call: &Call) -> Option<String> {
    let call_grade = tools
        .get(&call.tool)
        .and_then(|t| t.call_grading(&call.input));
    let capabilities = match &call_grade {
        Some(cg) => Some(cg.capabilities),
        None => capability::capability_of(&call.tool, tools),
    };
    let reads = capabilities
        .is_some_and(|caps| !caps.is_empty() && caps.iter().all(|c| matches!(c, Capability::Read)));
    (!reads).then(|| call_grade.map_or_else(|| call.tool.clone(), |cg| cg.name))
}

/// Whether the model cannot make a call graded as `graded` itself: a
/// registered tool that is not advertised (`http`, a script-only read
/// variant graded under its own name). An `mcp__*` tool is the model's
/// through the `mcp` envelope; an unregistered name is not known to be
/// script-only.
fn script_only(tools: &ToolRegistry, graded: &str) -> bool {
    !graded.starts_with("mcp__") && tools.get(graded).is_some_and(|t| !t.advertised())
}
