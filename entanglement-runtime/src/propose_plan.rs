//! `propose_plan` — the plan agent's one tool: submit a plan (`content` XOR
//! `path`) for the user's approval (#141, ADR-0042; #513, ADR-0145; #560,
//! ADR-0207 §7, which retires the sponsored-build handoff below in favor of
//! a plain mode switch).
//!
//! A plan is a **file** under `.entanglement/plans/`, not an in-memory
//! snapshot: `content` materializes (or overwrites) one there and `path` binds
//! to an existing `.md` file the agent already wrote or the user seeded (parse/
//! resolve logic lives in the sibling `resolve` module, split out to stay
//! under the file-size cap). Either way the resolved content rides back as an
//! `OutEvent::Plan` snapshot for the plan session itself (the wire event
//! non-TUI heads render) and the subsequent `ToolRequest` — the tool is
//! intercepted on [`OutEvent::ToolExec`] — like `ask_user` (ADR-0027) — and
//! **force-parked on the `Ask` path unconditionally** once past the mode
//! grade below. A malformed call (both/neither of `content`/`path`, a
//! missing/non-`.md` `path`, or a stale `path` — see the staleness guard
//! below) is refused immediately instead, with no approval prompt: it is a
//! self-correctable model error, not a decision for the human.
//!
//! **Plan authorship is graded by capability, not advertisement** (ADR-0207
//! §7): `propose_plan` carries `Capability::Plan`
//! ([`crate::capability::runtime_owned`]) and is advertised unconditionally —
//! the mode grade below is what actually closes authorship outside `plan`
//! mode. A mode that denies `Plan` (`research`/`build`/`auto`, per the
//! built-in table) declines the call flat, naming the mode and the way out,
//! *before* any file is materialized or an approval is ever parked. A mode
//! that allows it (`Allow` or `Ask` — `plan` mode grades it `Allow`) still
//! goes through the unconditional force-park below: grading only decides
//! whether the model may ask at all, never whether asking is skipped — user
//! approval *is* the tool's semantics, and no mode may `Allow` past it.
//!
//! **Staleness guard** (`path` mode only): the session must be the last party
//! known to have touched the bound file — tracked by [`crate::plan_files`] off
//! this module's own reads/writes plus the executor's `FileChange` audit for a
//! matching in-session `edit`/`write`/`apply_patch`. A file the *user* edited
//! out of band since is refused with a re-read-required error.
//!
//! - **Approve** → the session (and its live spawn sub-tree — core cascades
//!   `InMsg::SetMode` over it, ADR-0207 §6) switches to a mode **the approver
//!   chooses at the prompt** (#560, extending ADR-0207 §7) and the call
//!   returns immediately, naming the plan file and the mode landed in. No
//!   sponsored child, no permission root, no blocking wait: the same turn
//!   continues, plan still in context, and the model that wrote it executes
//!   it directly. This supersedes ADR-0138's sponsored `build` handoff
//!   entirely — approving a plan today spawns nothing.
//!
//!   **Which mode**: the prompt offers exactly two — `auto` (the *default*: a
//!   bare accept with no mode named lands here, since accepting a plan
//!   ordinarily means "go do it", and `auto` is the bounded posture with its
//!   own `question_timeout` and deny-list guarding an unattended run,
//!   ADR-0207 §11) or `build` (an explicit opt-in to the supervised
//!   posture instead). The choice is carried on [`InMsg::Approve::mode`] —
//!   the head's own record of what its user pressed — and read here off
//!   [`seam::Decision::Approve::mode`]; [`resolve_accept_mode`] is the single
//!   place that turns an absent/unrecognized value into the `auto` default,
//!   so "no mode named" and "an old/foreign head that doesn't know this
//!   field" degrade identically. Because the switch is applied via the same
//!   `InMsg::SetMode` → `OutEvent::ModeChanged` path every mode change always
//!   has used, replay reconstructs the outcome from the persisted
//!   `ModeChanged` record with no special-casing (`Session::replay`,
//!   `entanglement-core/src/session/replay.rs`) — it never needs to re-derive
//!   *how* the mode was chosen, only what it settled on.
//!
//!   The model may *suggest* one of the two via the tool's own optional
//!   `mode` argument (parsed by [`parse_suggested_mode`]) — carried through to
//!   the `ToolRequest`'s `suggested_mode` field so the head can pre-select it
//!   at the prompt (the TUI footer marks it "(suggested)",
//!   `skutter::tui::transcript`). A suggestion never decides: [`resolve_accept_mode`]
//!   only ever consults the *approver's* choice, never the model's. This is
//!   the deliberate asymmetry with `request_mode` (`crate::request_mode`),
//!   which refuses `auto` as a target outright — there the *model* is asking
//!   with no human in the loop; here a human is answering the prompt, so a
//!   suggestion of `auto` is just a hint the human can ignore. Do not unify
//!   the two: same word, different authority.
//! - **Reject + reason** → the existing rejection fold-back (`tool
//!   \`propose_plan\` rejected: <reason>`); the model revises and re-proposes in
//!   the same turn, no new code.
//!
//! **Stop while parked on the Ask wait**: registered with
//! [`crate::cancel::CancelRegistry`] by its caller (`tool_runner`'s
//! `Intercept::ProposePlan` arm), so a `Stop` targeting the plan session
//! aborts the wait — core's own turn cancellation on the same `Stop` already
//! means no `ToolResult` is owed.

use std::path::PathBuf;
use std::sync::Arc;

use entanglement_core::{AgentState, ApprovalKind, Holly, InMsg, OutEvent, SessionId, ToolSpec};

use crate::pending::{self, PendingDecisions};
use crate::plan_files::PlanFileRegistry;
use crate::policy::{deny_text, Grade, PermissionResolver};
use crate::seam::{self, ApprovalDecision};
use crate::tool_names::PROPOSE_PLAN_TOOL;
use crate::tool_runner::resolve_effective;

mod accept_mode;
mod resolve;
use accept_mode::{parse_suggested_mode, resolve_accept_mode};
pub(crate) use resolve::PLANS_DIR;
use resolve::{parse_plan_input, resolve_plan};

/// The `propose_plan` tool schema. Advertised **unconditionally** now
/// (ADR-0207 §7 — the old default-closed, per-profile allowlist gate is
/// retired along with the mask it read): every session sees it, and the mode
/// grade below is the gate that actually decides authorship. Rides the
/// shared `tool_specs`, like `update_tasks`. The built-in engine's text,
/// which points a model outside `plan` mode at `request_mode`.
pub fn propose_plan_spec() -> ToolSpec {
    propose_plan_spec_for(true)
}

/// [`propose_plan_spec`], pointing at `request_mode` only when the served
/// spec offers `plan` as a target (ADR-0267) — `true` renders the default
/// bytes unchanged, so the default prompt cache is unaffected.
pub fn propose_plan_spec_for(plan_requestable: bool) -> ToolSpec {
    let request = if plan_requestable {
        " — request it with request_mode if you are not there yet"
    } else {
        ""
    };
    ToolSpec::with_schema(
        PROPOSE_PLAN_TOOL,
        format!(
            "Submit the plan for the user's acceptance. Provide exactly one of \
             `content` (plan markdown to materialize as a new plan file under \
             .entanglement/plans/) or `path` (an existing .md plan file to submit \
             as-is — a file changed by someone else since you last read it is \
             refused, re-read it first). \
             Only usable in `plan` mode{request}. The user approves or rejects; on \
             approval this session's mode switches to whichever of `build`/`auto` \
             the user picked at the prompt (a bare accept defaults to `auto`) and \
             you continue the same turn implementing the plan directly. Optionally \
             suggest which one with `mode` — it only pre-selects that option for \
             the user, who always makes the actual choice. On rejection you \
             receive their reason and should revise and call propose_plan again."
        ),
        serde_json::json!({
            "type": "object",
            "properties": {
                "content": {
                    "type": "string",
                    "description": "The plan document, in markdown. Materializes (or overwrites) the plan file."
                },
                "path": {
                    "type": "string",
                    "description": "Path to an existing .md plan file to submit as-is, instead of `content`."
                },
                "mode": {
                    "type": "string",
                    "enum": ["build", "auto"],
                    "description": "Optional: which mode to suggest the user accept into. Pre-selects that option at the prompt; never decides — the user's own choice always wins."
                }
            }
        }),
    )
}

/// Orchestrate one `propose_plan` call: grade plan authorship for the
/// session's current mode, resolve its `content`/`path` input to a file,
/// surface it as a standard approval prompt, and park for the head's
/// decision.
///
/// A mode `Deny` (ADR-0207 §7) or a resolution failure (bad input, missing
/// file, staleness) replies immediately with no `ToolRequest` ever emitted —
/// never registers a pending waiter for it, so nothing is left dangling.
/// Otherwise registers the waiter with the lag-proof [`PendingDecisions`]
/// registry (#156) *before* emitting the request, so a fast decision routes
/// to this park rather than racing a per-task broadcast subscription that
/// could lag and drop it. A `Stop` while parked unwinds silently: core's turn
/// cancels on the same `Stop`, so no `ToolResult` is owed.
///
/// On **Approve**, switches `session` to whichever of `build`/`auto` the
/// approver picked (`InMsg::SetMode` — core cascades this over the session's
/// live spawn sub-tree, ADR-0207 §6; [`resolve_accept_mode`] is where the
/// choice becomes a concrete mode name, defaulting a bare accept to `auto`)
/// and replies at once; the same turn continues with the plan already in
/// context.
#[allow(clippy::too_many_arguments)]
pub async fn run_propose_plan(
    holly: Holly,
    pending: PendingDecisions,
    resolver: Arc<dyn PermissionResolver>,
    chain: Vec<SessionId>,
    mode: String,
    plan_files: Arc<PlanFileRegistry>,
    root: PathBuf,
    session: SessionId,
    request_id: String,
    input: String,
) {
    // ADR-0207 §7: graded by capability before anything else runs — a mode
    // that denies `Plan` never even gets a materialized file or a parked
    // approval out of a call it was always going to refuse.
    let grade = resolve_effective(&*resolver, &chain, PROPOSE_PLAN_TOOL, &input, None, None).await;
    if let Grade::Deny(reason) = grade {
        let output = deny_text(PROPOSE_PLAN_TOOL, &mode, reason);
        seam::reply(&holly, session, request_id, output, true).await;
        return;
    }

    // #560: the model's own suggestion for which acceptance option to
    // pre-select — a self-correctable validation error like the content/path
    // shape below, refused before any file is touched.
    let suggested_mode = match parse_suggested_mode(&input) {
        Ok(m) => m,
        Err(msg) => {
            seam::reply(&holly, session, request_id, msg, true).await;
            return;
        }
    };

    let plan_input = match parse_plan_input(&input) {
        Ok(p) => p,
        Err(msg) => {
            seam::reply(&holly, session, request_id, msg, true).await;
            return;
        }
    };
    let resolution = match resolve_plan(&root, &session, &plan_files, plan_input) {
        Ok(r) => r,
        Err(msg) => {
            seam::reply(&holly, session, request_id, msg, true).await;
            return;
        }
    };

    // Surface the resolved plan on the plan session itself (#513): non-TUI
    // heads render it immediately, and the TUI's status-line/editor
    // affordance binds to `path`. Mints a fresh per-session seq (#157).
    holly.emit_for_session(&session, |seq| OutEvent::Plan {
        session: session.clone(),
        seq,
        content: resolution.content.clone(),
        path: resolution.rel_path.clone(),
    });

    // A standard `ToolRequest` — the head renders the usual approve/reject
    // prompt. `input` carries the *resolved* content (not the model's raw
    // `content`-XOR-`path` call) so a `path`-mode approval still shows the
    // full plan text, not just a filename — `skutter::tui::tool_render`'s
    // `propose_plan` arm reads this same JSON shape. `suggested_mode` (#560)
    // rides along purely so the head can pre-select the model's suggestion at
    // the prompt — it plays no role in what actually gets applied below.
    // `park_approval` registers before emitting (#156).
    let plan_input = serde_json::json!({
        "content": resolution.content,
        "path": resolution.rel_path,
        "suggested_mode": suggested_mode,
    })
    .to_string();
    let req = pending::approval(
        &session,
        &request_id,
        ApprovalKind::Plan,
        PROPOSE_PLAN_TOOL,
        plan_input,
        "propose_plan always asks for approval",
        None,
    );
    let rx = pending::park_approval(&holly, &pending, req, resolution.rel_path.clone());
    holly.emit_status(&session, AgentState::WaitingApproval);

    match pending::await_decision(rx).await.into_approval() {
        ApprovalDecision::Approve { mode: chosen, .. } => {
            // #560: the *approver's* choice, never the model's suggestion —
            // `resolve_accept_mode` is the one place "no choice named"
            // becomes the `auto` default.
            let target_mode = resolve_accept_mode(chosen);
            // ADR-0207 §7: approval is a mode switch, not a spawn. Core
            // cascades this `SetMode` over the session's whole live spawn
            // sub-tree (ADR-0207 §6, `holly.rs`'s `InMsg::SetMode` handling),
            // so a plan session with running children switches them too.
            if holly
                .send(InMsg::SetMode {
                    session: session.clone(),
                    mode: target_mode.to_string(),
                })
                .await
                .is_err()
            {
                // Engine inbox closed — nothing left to reply to either.
                return;
            }
            set_thinking(&holly, &session);
            let output = format!(
                "plan file: {}\n\nplan approved — this session's mode switched to \
                 `{target_mode}`. Continue the same turn, implementing the plan directly.",
                resolution.rel_path
            );
            seam::reply(&holly, session, request_id, output, false).await;
        }
        ApprovalDecision::Reject { reason } => {
            set_thinking(&holly, &session);
            let output = format!(
                "tool `{PROPOSE_PLAN_TOOL}` rejected (plan file: {}): {}",
                resolution.rel_path,
                reason.as_deref().unwrap_or("user")
            );
            seam::reply(&holly, session, request_id, output, true).await;
        }
        // `Stop` (and a closed inbox) unwind silently.
        ApprovalDecision::Stop => {}
    }
}

fn set_thinking(holly: &Holly, session: &SessionId) {
    holly.emit_status(session, AgentState::Thinking);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_has_no_required_array_since_content_and_path_are_mutually_exclusive() {
        let spec = propose_plan_spec();
        assert_eq!(spec.name, PROPOSE_PLAN_TOOL);
        assert!(spec.schema.get("required").is_none());
        assert!(spec.schema["properties"].get("content").is_some());
        assert!(spec.schema["properties"].get("path").is_some());
    }

    /// #560: the schema's `mode` enum must name exactly the two accepted
    /// suggestions — nothing wider, nothing narrower. `parse_suggested_mode`/
    /// `resolve_accept_mode` have their own unit tests in the `accept_mode`
    /// submodule.
    #[test]
    fn spec_mode_enum_is_exactly_build_and_auto() {
        let spec = propose_plan_spec();
        let enum_vals = spec.schema["properties"]["mode"]["enum"]
            .as_array()
            .unwrap();
        assert_eq!(enum_vals, &["build", "auto"]);
    }

    /// ADR-0267: the default text is pinned byte for byte (it rides the
    /// cached prompt prefix); without a served `request_mode` it never names
    /// the tool.
    #[test]
    fn description_names_request_mode_only_when_served() {
        let golden = concat!(
            "Submit the plan for the user's acceptance. Provide exactly one of `content` ",
            "(plan markdown to materialize as a new plan file under .entanglement/plans/) ",
            "or `path` (an existing .md plan file to submit as-is — a file changed by ",
            "someone else since you last read it is refused, re-read it first). Only ",
            "usable in `plan` mode — request it with request_mode if you are not there ",
            "yet. The user approves or rejects; on approval this session's mode switches ",
            "to whichever of `build`/`auto` the user picked at the prompt (a bare accept ",
            "defaults to `auto`) and you continue the same turn implementing the plan ",
            "directly. Optionally suggest which one with `mode` — it only pre-selects ",
            "that option for the user, who always makes the actual choice. On rejection ",
            "you receive their reason and should revise and call propose_plan again.",
        );
        assert_eq!(propose_plan_spec().description, golden);
        assert_eq!(propose_plan_spec_for(true).description, golden);
        let off = propose_plan_spec_for(false);
        assert!(
            !off.description.contains("request_mode"),
            "{}",
            off.description
        );
        assert!(off
            .description
            .contains("Only usable in `plan` mode. The user"));
        assert_eq!(off.schema, propose_plan_spec().schema);
    }
}
