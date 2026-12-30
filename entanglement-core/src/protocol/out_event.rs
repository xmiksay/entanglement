//! Outbound events: the [`OutEvent`] wire enum — the engine protocol only; a
//! head's own replies (e.g. `skutter`'s MCP admin and history, #939) live in
//! that head. Its small companion types live in `parts.rs`; the
//! `session`/`seq` accessors in `accessors.rs`. Each variant's full contract
//! is in `docs/architecture/protocol/messages.md`.

use entanglement_provider::{ContentPart, GenerationParams, Message, UserId};
use serde::{Deserialize, Serialize};

#[cfg(doc)]
use super::InMsg;
use super::{
    AgentState, ApprovalOutcome, ApprovalScope, CardReason, FileChangeKind, OperationInfo,
    PendingApproval, PendingQuestion, Questions, RevertSkip, SessionId, SessionInfo,
};

mod accessors;
mod parts;

pub use parts::{CompactionMode, ToolEnvelope, UsagePurpose};

/// Outbound: engine → harness, cloned through a `broadcast` channel. Content
/// variants carry a per-session `seq` ([`seq`][OutEvent::seq]). Not `Eq`:
/// [`Usage::cost_usd`][OutEvent::Usage] is an `f64` (#192).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutEvent {
    /// Session started (lifecycle event, no `seq`).
    SessionStarted {
        session: SessionId,
        parent: Option<SessionId>,
        /// The session this one succeeds (a `/compact` fork, ADR-0110).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        predecessor: Option<SessionId>,
        /// Spelled `profile` before ADR-0207; the alias keeps 0.6.0 logs loading (#720).
        #[serde(alias = "profile")]
        agent: String,
        model: Option<String>,
        root: bool,
        ts: u64,
        /// Owning user in a multi-user deployment (#522), persisted for replay.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<UserId>,
    },
    /// Session ended (lifecycle event, no `seq`).
    SessionEnded { session: SessionId, ts: u64 },
    /// Session evicted from memory but **not** tombstoned, in reply to
    /// [`InMsg::HibernateSession`] (#318, ADR-0077); the id stays resumable.
    SessionHibernated { session: SessionId, ts: u64 },
    /// Every live session, in reply to [`InMsg::ListSessions`] (ADR-0028);
    /// `correlation_id` echoes the request (#160, ADR-0072).
    SessionList {
        correlation_id: String,
        sessions: Vec<SessionInfo>,
    },
    /// Every open `ask_user` question, in reply to [`InMsg::ListQuestions`]
    /// (#515); answered by the runtime's open-question registry.
    QuestionList {
        correlation_id: String,
        questions: Vec<PendingQuestion>,
    },
    /// Every outstanding background job, script and launched sub-agent, in
    /// reply to [`InMsg::ListOperations`] (#607, ADR-0161 §6).
    OperationList {
        correlation_id: String,
        operations: Vec<OperationInfo>,
    },
    /// Every tool call parked awaiting approval, in reply to
    /// [`InMsg::ListPending`] (#726).
    PendingList {
        correlation_id: String,
        approvals: Vec<PendingApproval>,
    },
    /// An LLM endpoint's throttle posture changed (#517, ADR-0141, #552) —
    /// engine-global, emitted only on a transition. `retry_in_ms` (a 429
    /// cool-down) and `pacing_in_ms` (an `rpm`/`tpm` window) are never both
    /// `Some`; `shared_leases` is `None` when cross-process sharing is off.
    Throttle {
        endpoint: String,
        throttled: bool,
        in_flight: usize,
        cap: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_in_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pacing_in_ms: Option<u64>,
        #[serde(default)]
        waiters: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shared_leases: Option<usize>,
    },
    /// The persistence tap could not append to `root`'s log (#767): once per
    /// outage; engine-global (`root` is data), so never persisted.
    PersistenceDegraded { root: SessionId, error: String },
    /// `root`'s log is writable again (#767): the gap tombstone recording
    /// `lost` records landed.
    PersistenceRecovered { root: SessionId, lost: u64 },
    /// Lifecycle state change (point-in-time, no `seq`).
    Status {
        session: SessionId,
        state: AgentState,
    },
    /// The session's agent profile (point-in-time, no `seq`) — identity only;
    /// authority is the mode ([`ModeChanged`][OutEvent::ModeChanged], ADR-0207).
    AgentChanged { session: SessionId, agent: String },
    /// The session's permission mode — an opaque name core never evaluates —
    /// in reply to [`InMsg::SetMode`] and once at session start (ADR-0207).
    ModeChanged { session: SessionId, mode: String },
    /// The session's validated absolute working directory (#764, ADR-0224),
    /// in reply to [`InMsg::SetWorkdir`] and at start/resume.
    WorkdirChanged { session: SessionId, dir: String },
    /// The session moved under a new spawn `parent` — its parent compacted
    /// and the live sub-agent follows the successor (ADR-0234).
    ParentChanged {
        session: SessionId,
        parent: SessionId,
    },
    /// The session's model/provider, in reply to [`InMsg::SetModel`] (#218)
    /// or a session-start pin; replay re-applies it.
    ModelChanged {
        session: SessionId,
        provider: String,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_window: Option<usize>,
    },
    /// The session's **full** effective generation knobs, in reply to
    /// [`InMsg::SetGeneration`] (#374, ADR-0094) or a session-start overlay.
    GenerationChanged {
        session: SessionId,
        generation: GenerationParams,
    },
    /// The session's full merged display metadata, in reply to
    /// [`InMsg::SetSessionMeta`]; not mirrored into [`SessionInfo`].
    SessionMetaChanged {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action: Option<String>,
    },
    /// The agent's plan (markdown snapshot) from a `propose_plan` call (#513,
    /// ADR-0145); `path` is the root-relative plan file.
    Plan {
        session: SessionId,
        seq: u64,
        content: String,
        #[serde(default)]
        path: String,
    },
    /// Incremental assistant text.
    TextDelta {
        session: SessionId,
        seq: u64,
        text: String,
    },
    /// Incremental reasoning/thinking text.
    ReasoningDelta {
        session: SessionId,
        seq: u64,
        text: String,
    },
    /// Incremental tool-call argument fragment (#194), display-only; replay
    /// rebuilds from the [`ToolCall`][OutEvent::ToolCall].
    ToolCallDelta {
        session: SessionId,
        seq: u64,
        request_id: String,
        tool: String,
        delta: String,
    },
    /// A tool call, before execution (display-only); distinct from the
    /// approval [`ToolRequest`][OutEvent::ToolRequest].
    ToolCall {
        session: SessionId,
        seq: u64,
        request_id: String,
        tool: String,
        input: String,
        /// The call's opaque provider metadata (e.g. a Gemini thought
        /// signature), so replay rebuilds the call the provider signed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_meta: Option<serde_json::Value>,
        /// The call as the model emitted it when core unwrapped an `mcp`
        /// envelope (ADR-0226); `tool`/`input` then name the inner call.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        envelope: Option<ToolEnvelope>,
    },
    /// The runtime parked a tool call on approval (permission `Ask`).
    ToolRequest {
        session: SessionId,
        seq: u64,
        request_id: String,
        tool: String,
        input: String,
        /// Why this card is not an ordinary `Ask` (ADR-0230).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<CardReason>,
        /// The [`ApprovalScope`]s an `Approve` honors (ADR-0230); empty only
        /// from a pre-ADR-0230 producer — offer `Once` alone.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        scopes: Vec<ApprovalScope>,
        /// Parked by a background script's nested call (ADR-0237): it outlives
        /// the turn, so a head keeps it until answered or stopped.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        detached: bool,
    },
    /// A [`ToolRequest`][OutEvent::ToolRequest] card left the runtime's
    /// pending registry (ADR-0240), on the card's home session.
    ApprovalResolved {
        session: SessionId,
        seq: u64,
        request_id: String,
        outcome: ApprovalOutcome,
    },
    /// Core asks the runtime to execute a cleared tool call; the runtime
    /// replies with [`InMsg::ToolResult`]. Only `ToolExec` drives execution,
    /// so a denied tool never runs (ADR-0006/0010).
    ToolExec {
        session: SessionId,
        seq: u64,
        request_id: String,
        tool: String,
        input: String,
        /// The emitting session's active agent (#156), for gating.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        agent: String,
        /// As on [`ToolCall`][OutEvent::ToolCall] (ADR-0226).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        envelope: Option<ToolEnvelope>,
        /// The session's absolute working directory (#764, ADR-0224).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workdir: Option<String>,
    },
    /// One `ask_user` call's questions (#488); a head answers once with
    /// [`InMsg::AnswerQuestion`]. `questions` flattens onto the wire so a
    /// legacy single-question log still deserializes.
    UserQuestion {
        session: SessionId,
        seq: u64,
        request_id: String,
        #[serde(flatten)]
        questions: Questions,
    },
    /// Result of an executed, denied or built-in tool: `output` is display
    /// text, `content` the multimodal result for faithful replay (#221); the
    /// rest mirrors [`InMsg::ToolResult`]'s side channel (ADR-0176/0186).
    ToolOutput {
        session: SessionId,
        seq: u64,
        request_id: String,
        tool: String,
        output: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        content: Vec<ContentPart>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        /// As on [`ToolCall`][OutEvent::ToolCall] (ADR-0226).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        envelope: Option<ToolEnvelope>,
    },
    /// The session's task outline (markdown snapshot) from `update_tasks` (#231).
    TaskList {
        session: SessionId,
        seq: u64,
        content: String,
    },
    /// Token usage + cost for one model round-trip (#192, ADR-0054), per-round
    /// deltas; `input_tokens` is the uncached prompt portion.
    Usage {
        session: SessionId,
        seq: u64,
        input_tokens: u64,
        output_tokens: u64,
        cached_input_tokens: u64,
        cache_write_tokens: u64,
        cost_usd: Option<f64>,
        #[serde(default)]
        purpose: UsagePurpose,
    },
    /// Recoverable error surfaced to the UI; the engine stays alive.
    Error {
        session: SessionId,
        seq: u64,
        message: String,
    },
    /// Turn finished cleanly. Heads waiting on a one-shot turn exit on this.
    Done { session: SessionId, seq: u64 },
    /// This session was compacted into a successor and is retired (ADR-0205:
    /// every compaction forks; replay folds nothing). `auto`/`mode` name the
    /// path — manual `/compact`, overflow auto-summary, or the prune-only
    /// fallback; `kept` trailing messages ride verbatim in `summary` (#397).
    Compacted {
        session: SessionId,
        seq: u64,
        summary: String,
        #[serde(default)]
        kept: u64,
        #[serde(default)]
        auto: bool,
        #[serde(default)]
        mode: CompactionMode,
    },
    /// A tool's file write (audit record, #202): SHA-256 of the
    /// after-content, not the bytes, since it fans out to every head.
    FileChange {
        session: SessionId,
        seq: u64,
        path: String,
        change_kind: FileChangeKind,
        hash: String,
    },
    /// A bound plan file changed on disk out of band (#627, ADR-0145).
    PlanChanged {
        session: SessionId,
        seq: u64,
        path: String,
        hash: String,
    },
    /// The outcome of an [`InMsg::RevertFiles`] (#731, ADR-0212); replay
    /// re-appends the same `Context` note, never touching the filesystem.
    FilesReverted {
        session: SessionId,
        seq: u64,
        to_turn: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        restored: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        skipped: Vec<RevertSkip>,
    },
    /// This session is a non-compacting fork of `forked_from` (#786,
    /// ADR-0223); `context` is the verbatim history replay reseeds it from.
    SessionForked {
        session: SessionId,
        seq: u64,
        forked_from: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at_turn: Option<u32>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        context: Vec<Message>,
    },
    /// The active skill changed (#400); a notice only. `allowed_tools` is
    /// vestigial (ADR-0194): always `None`.
    SkillActive {
        session: SessionId,
        seq: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skill_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_tools: Option<Vec<String>>,
    },
    /// The runtime re-resolved the session's policy snapshot to a new
    /// `fingerprint` (#1045, ADR-0270): a digest, never the content.
    PolicyChanged {
        session: SessionId,
        seq: u64,
        fingerprint: String,
    },
    /// An ambiguous LLM stop triggered a bounded in-place retry with `nudge`
    /// (ADR-0118); persisted so replay rebuilds the exact round boundary.
    AmbiguousRetry {
        session: SessionId,
        seq: u64,
        nudge: String,
    },
    /// An extended-thinking block (ADR-0160): the persistence rail;
    /// [`ReasoningDelta`][OutEvent::ReasoningDelta] is the display one.
    ReasoningBlock {
        session: SessionId,
        seq: u64,
        part: ContentPart,
    },
    /// One binding call of a running `script` run (#821, ADR-0233), **live
    /// only** ([`is_live_only`][OutEvent::is_live_only]); a run's first 50
    /// only. `args` is a bounded, credential-free summary.
    NestedCall {
        session: SessionId,
        parent_request_id: String,
        index: u64,
        tool: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        args: String,
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
    },
    /// The calls of a `script` run past the [`NestedCall`][OutEvent::NestedCall]
    /// cap, once at the script's end (#821, ADR-0233). Live only.
    NestedCallSummary {
        session: SessionId,
        parent_request_id: String,
        suppressed: u64,
        errors: u64,
    },
}

#[cfg(test)]
mod tests;
