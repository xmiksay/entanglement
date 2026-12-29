//! `request_mode` — a blocked model's escape hatch out of a mode that denies
//! it a tool it needs (#560, ADR-0207 §10).
//!
//! `Capability::Control` ([`crate::capability::runtime_owned`]), so it is
//! never graded by the session's permission mode — the capability bypass
//! `tool_runner::dispatch` already gives every Control tool (§3) applies here
//! automatically, with nothing to add for grading. What *is* special-cased,
//! narrowly, inside that same bypass branch is orchestration: unlike
//! `update_tasks`/`load_skill`/the discovery tools (which just run and reply),
//! `request_mode` force-parks an approval exactly like `propose_plan` —
//! asking to widen a session's authority is a decision only the user makes,
//! never something a mode grade can wave through. It has no `Intercept`
//! route of its own; it reaches this module's [`run_request_mode`] by tool
//! name, from inside `dispatch`'s Control branch.
//!
//! Four refusal shapes, checked in order, each replying immediately with no
//! approval ever parked:
//!
//! 1. **Malformed input** — no `mode` field. Self-correctable, not a
//!    decision for the human (mirrors `propose_plan`'s validation-error
//!    replies).
//! 2. **Current mode is `auto`** — refused outright, unconditionally,
//!    regardless of the requested target (ADR-0207 §11): an unattended run
//!    has no one to approve the escalation, so the request can't even reach
//!    a park. This is the property that makes `auto` safe to leave running.
//! 3. **Target is `auto`** — refused from *any* current mode: a model asking
//!    to switch off supervision is not a request anyone should be one
//!    keystroke from granting.
//! 4. **Not a widening pair** along the engine's configured mode ladder
//!    (ADR-0267; on the built-in one only `research`→`plan`,
//!    `research`→`build`, `plan`→`build` widen) — refused; narrowing is the
//!    user's own action (`/mode`), never something the model requests on its
//!    own behalf.
//!
//! An embedder may turn the tool off (`EngineBuilder::request_mode(false)`,
//! ADR-0267), and a configured ladder with no widening pair turns it off by
//! itself ([`request_mode_spec_for`] is `None`): it is then neither
//! advertised nor dispatched — a call gets a tool error before any of the
//! checks above, and no prompt text mentions it.
//!
//! Past all four, the call force-parks on `Ask` unconditionally — approval
//! *is* the tool's semantics, mirroring `propose_plan`. On approval it
//! applies the switch the same way `InMsg::SetMode` always has (core
//! cascades it over the session's live spawn sub-tree, ADR-0207 §6) and
//! replies at once; on rejection it folds the typed reason back.

use entanglement_core::{AgentState, ApprovalKind, Holly, InMsg, SessionId};

use crate::mode::BUILTIN_LADDER;
use crate::pending::{self, PendingDecisions};
use crate::seam::{self, ApprovalDecision};
use crate::tool_names::REQUEST_MODE_TOOL;

/// The one mode `request_mode` may never target, from any current mode
/// (ADR-0207 §10) — an unattended run cannot escalate its own authority, so
/// nothing may ask its way into the one mode with no one watching to approve.
const AUTO_MODE: &str = "auto";

/// Every `(from, to)` pair `request_mode` may ask for along `ladder`
/// (narrowest → widest, ADR-0267): `to` sits wider than `from`, and neither
/// is [`AUTO_MODE`]. In ladder order, so the built-in ladder yields
/// `research -> plan, research -> build, plan -> build`. An empty ladder (or
/// one whose only wider mode is `auto`) yields none — nothing widens. A mode
/// listed twice ranks by its first position, as core ranks it, so a
/// duplicate never yields a `from == to` or a backwards pair.
fn widening_pairs<S: AsRef<str>>(ladder: &[S]) -> Vec<(&str, &str)> {
    let mut modes: Vec<&str> = Vec::new();
    for mode in ladder.iter().map(AsRef::as_ref) {
        if mode != AUTO_MODE && !modes.contains(&mode) {
            modes.push(mode);
        }
    }
    modes
        .iter()
        .enumerate()
        .flat_map(|(i, from)| modes[i + 1..].iter().map(move |to| (*from, *to)))
        .collect()
}

/// Whether `from` → `to` is one of `ladder`'s [`widening_pairs`]. The
/// executor resolves an unset ladder to the built-in one before calling
/// this; an explicitly empty ladder compares nothing, as in core, so it
/// refuses every request (fail closed). Narrowing, a same-mode request, a
/// mode name off the ladder and `auto` all refuse as non-widening.
fn widens(ladder: &[String], from: &str, to: &str) -> bool {
    widening_pairs(ladder).contains(&(from, to))
}

/// `request_mode` as the executor serves it along a ladder (ADR-0267): the
/// advertised spec plus, typed, the modes it may target — so other prompt
/// text can ask whether a mode is requestable without reading the schema
/// back. Built only by [`Self::for_ladder`]/[`Self::builtin`], so the
/// targets are always the spec's `enum`.
#[derive(Clone, Debug)]
pub struct ServedRequestMode {
    spec: entanglement_core::ToolSpec,
    targets: Vec<String>,
}

impl ServedRequestMode {
    /// The tool as served along `ladder` (narrowest → widest): the
    /// description names the ladder's [`widening_pairs`] and the `enum`
    /// every mode a request could widen into. `None` when the ladder has no
    /// widening pair (e.g. `["build", "auto"]`, one mode, or empty): the
    /// tool is then neither advertised nor served, exactly as if the
    /// embedder had turned it off. `run_request_mode` still validates the
    /// pair, since a raw/scripted backend can send anything.
    pub fn for_ladder<S: AsRef<str>>(ladder: &[S]) -> Option<Self> {
        let pairs = widening_pairs(ladder);
        if pairs.is_empty() {
            return None;
        }
        let mut targets: Vec<String> = Vec::new();
        for (_, to) in &pairs {
            if !targets.iter().any(|t| t == to) {
                targets.push((*to).to_string());
            }
        }
        let pairs = pairs
            .iter()
            .map(|(from, to)| format!("{from} -> {to}"))
            .collect::<Vec<_>>()
            .join(", ");
        // Only a ladder with `auto` on it has an `auto` to warn about.
        let auto = if ladder.iter().any(|m| m.as_ref() == AUTO_MODE) {
            "Never targets auto, and is refused outright while already in auto mode \
             — an unattended run cannot grant itself more authority. "
        } else {
            ""
        };
        let spec = entanglement_core::ToolSpec::with_schema(
            REQUEST_MODE_TOOL,
            format!(
                "Ask the user to widen this session's permission mode when a tool you \
                 need is blocked. Only widens: {pairs}. {auto}The user approves or \
                 rejects; to narrow the mode instead, that's the user's own action via \
                 /mode, not something to request."
            ),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "mode": {
                        "type": "string",
                        "enum": targets,
                        "description": "The mode to request switching to."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Why this mode is needed right now."
                    }
                },
                "required": ["mode", "reason"]
            }),
        );
        Some(Self { spec, targets })
    }

    /// The tool as served along the built-in ladder — what every default
    /// engine advertises; its `enum` is `["plan", "build"]`.
    pub fn builtin() -> Self {
        Self::for_ladder(&BUILTIN_LADDER)
            .expect("invariant: the built-in ladder has widening pairs")
    }

    /// The advertised spec.
    pub fn spec(&self) -> &entanglement_core::ToolSpec {
        &self.spec
    }

    /// The advertised spec, by value.
    pub fn into_spec(self) -> entanglement_core::ToolSpec {
        self.spec
    }

    /// Whether a request may target `mode` — what lets other prompt text
    /// point a model at requesting it (ADR-0267).
    pub fn offers(&self, mode: &str) -> bool {
        self.targets.iter().any(|t| t == mode)
    }
}

/// The `request_mode` schema for `ladder` — [`ServedRequestMode::for_ladder`]'s
/// spec, `None` when nothing widens.
pub fn request_mode_spec_for<S: AsRef<str>>(ladder: &[S]) -> Option<entanglement_core::ToolSpec> {
    ServedRequestMode::for_ladder(ladder).map(ServedRequestMode::into_spec)
}

/// The `request_mode` schema for the built-in ladder — what every default
/// engine advertises. Advertised unless the embedder turns the tool off or
/// its configured ladder has nothing to widen into (ADR-0267, amending
/// ADR-0207 §10's "unconditionally"); its `enum` is `["plan", "build"]`.
pub fn request_mode_spec() -> entanglement_core::ToolSpec {
    ServedRequestMode::builtin().into_spec()
}

/// Parse `request_mode`'s `{"mode": ..., "reason": ...}` input. `reason`
/// rides along for the approval prompt's context but isn't itself validated —
/// an absent one just renders as an empty explanation.
fn parse_target_mode(input: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(input).ok()?;
    value
        .get("mode")
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// Orchestrate one `request_mode` call — see the module doc for the four
/// refusal shapes and the force-park past them. `current_mode` is the
/// session's own mode as `tool_runner::dispatch` already resolved it (no
/// ancestor chain to consult: `Control` is never graded, so there is no
/// clamp here to reuse); `ladder` is the executor's configured mode ladder.
pub async fn run_request_mode(
    holly: &Holly,
    pending: &PendingDecisions,
    session: SessionId,
    request_id: String,
    input: String,
    current_mode: String,
    ladder: &[String],
) {
    let Some(requested) = parse_target_mode(&input) else {
        let output =
            "request_mode requires a `mode` field naming the mode to switch to".to_string();
        seam::reply(holly, session, request_id, output, true).await;
        return;
    };

    // 2. `auto` refuses every request outright — no park, regardless of
    // target (ADR-0207 §11: nobody is present to answer the prompt).
    if current_mode == AUTO_MODE {
        let output = format!(
            "tool `{REQUEST_MODE_TOOL}` refused: an unattended `auto` run cannot request more \
             authority than it was started with"
        );
        seam::reply(holly, session, request_id, output, true).await;
        return;
    }
    // 3. `auto` is never a valid target, from any current mode.
    if requested == AUTO_MODE {
        let output = format!(
            "tool `{REQUEST_MODE_TOOL}` refused: `auto` can never be requested — switching into \
             an unattended posture is the user's own action (/mode), not something a session \
             asks for itself"
        );
        seam::reply(holly, session, request_id, output, true).await;
        return;
    }
    // 4. Only a widening pair may be requested; narrowing (or a same-mode /
    // unknown-mode request) is refused the same way.
    if !widens(ladder, &current_mode, &requested) {
        let output = format!(
            "tool `{REQUEST_MODE_TOOL}` refused: `{current_mode}` -> `{requested}` does not \
             widen authority — narrowing (or switching sideways) is the user's own action \
             (/mode), never something to request"
        );
        seam::reply(holly, session, request_id, output, true).await;
        return;
    }

    // Past every refusal: force-park, always — approval is this tool's own
    // semantics, exactly like `propose_plan`.
    let req = pending::approval(
        &session,
        &request_id,
        ApprovalKind::Mode,
        REQUEST_MODE_TOOL,
        input.clone(),
        format!("requests a mode switch `{current_mode}` -> `{requested}`"),
        None,
    );
    let rx = pending::park_approval(holly, pending, req, requested.clone());
    holly.emit_status(&session, AgentState::WaitingApproval);

    match pending::await_decision(rx).await.into_approval() {
        ApprovalDecision::Approve { .. } => {
            // Applies the switch exactly like `InMsg::SetMode` always has —
            // core cascades it over the session's live spawn sub-tree
            // (ADR-0207 §6).
            if holly
                .send(InMsg::SetMode {
                    session: session.clone(),
                    mode: requested.clone(),
                })
                .await
                .is_err()
            {
                // Engine inbox closed — nothing left to reply to either.
                return;
            }
            holly.emit_status(&session, AgentState::Thinking);
            let output =
                format!("mode request approved — this session's mode switched to `{requested}`.");
            seam::reply(holly, session, request_id, output, false).await;
        }
        ApprovalDecision::Reject { reason } => {
            holly.emit_status(&session, AgentState::Thinking);
            let output = format!(
                "tool `{REQUEST_MODE_TOOL}` rejected: {}",
                reason.as_deref().unwrap_or("user")
            );
            seam::reply(holly, session, request_id, output, true).await;
        }
        // `Stop` (and a closed inbox) unwind silently.
        ApprovalDecision::Stop => {}
    }
}

#[cfg(test)]
mod tests;
