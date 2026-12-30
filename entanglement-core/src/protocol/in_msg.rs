//! Inbound frames: the [`InMsg`] wire enum — the engine protocol only; a
//! head's own frames (e.g. `skutter`'s MCP admin and history queries, #939)
//! live in that head. Constructors and the legacy-content deserializer live in
//! `content.rs`; routing and trust classification in `routing.rs`. Each
//! variant's full contract is in `docs/architecture/protocol/messages.md`.

use entanglement_provider::{ContentPart, GenerationParams, UserId};
use serde::{Deserialize, Serialize};

use super::{ApprovalScope, ModelChoice, OutEvent, SessionId};
use content::de_prompt_content;

mod content;
mod routing;

/// Inbound: harness → engine. One connection multiplexes sessions via
/// [`SessionId`].
///
/// Not `Eq`: [`Resume`][InMsg::Resume] carries [`OutEvent`] records, which are
/// `PartialEq`-only because of the floating-point cost in
/// [`OutEvent::Usage`] (#192).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InMsg {
    /// Feed a new user prompt into the conversation, as multimodal
    /// [`ContentPart`]s (#197, ADR-0064). The legacy text-only `text: "…"`
    /// shape still deserializes so old logs load; build the text-only case
    /// with [`InMsg::prompt`].
    Prompt {
        session: SessionId,
        #[serde(alias = "text", default, deserialize_with = "de_prompt_content")]
        content: Vec<ContentPart>,
    },
    /// Approve a pending tool request (`request_id` from [`OutEvent::ToolRequest`]).
    /// `scope` (#174) is how long the approval lasts, [`ApprovalScope::Once`]
    /// by default. `mode` matters only when approving a `propose_plan` request
    /// (#560, ADR-0207 §7): the mode the approver switches the session into;
    /// `None` is a bare accept the runtime resolves to `"auto"`. Core carries
    /// it opaque — validating it is the runtime's job.
    Approve {
        session: SessionId,
        request_id: String,
        #[serde(default, skip_serializing_if = "ApprovalScope::is_once")]
        scope: ApprovalScope,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
        /// Meaningful only on a `script` launch card (ADR-0228): `true` is
        /// **Run all** — the script's nested calls run force-allowed for this
        /// run (explicit denies still win); `false`, the wire default an
        /// older head sends, is **Ask per command**. Every other approval
        /// ignores it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        run_all: bool,
    },
    /// Reject a pending tool request.
    Reject {
        session: SessionId,
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Result of a runtime-executed tool (`request_id` from
    /// [`OutEvent::ToolExec`]): core parks the turn until it arrives
    /// (ADR-0006/0010). `content` is multimodal (#221); the legacy `output: "…"`
    /// shape still deserializes. `is_error`/`duration_ms` (#636, ADR-0176) and
    /// `exit_code` (#681, ADR-0186) are a structured side channel alongside
    /// `content`'s unchanged text, so a consumer can branch on the outcome
    /// without parsing it; `exit_code` is orthogonal to `is_error` (a nonzero
    /// exit still executed).
    ToolResult {
        session: SessionId,
        request_id: String,
        #[serde(alias = "output", default, deserialize_with = "de_prompt_content")]
        content: Vec<ContentPart>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
    },
    /// Answer a pending `ask_user` call (`request_id` from
    /// [`OutEvent::UserQuestion`]). Consumed by the runtime off the inbound
    /// fan-out, like [`Approve`][InMsg::Approve], never routed to a session
    /// (ADR-0027). `answers` (#488) holds one inner vec per question, in call
    /// order; the legacy single `answer` string still deserializes. Build one
    /// with [`InMsg::answer_question`].
    AnswerQuestion {
        session: SessionId,
        request_id: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        answers: Vec<Vec<String>>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        answer: String,
    },
    /// Cancel the current turn and park the session at idle.
    Stop { session: SessionId },
    /// Enumerate the engine's live sessions; the supervisor answers with one
    /// [`OutEvent::SessionList`] (ADR-0028). `correlation_id` is an opaque token
    /// the reply echoes (#160, ADR-0072).
    ListSessions { correlation_id: String },
    /// Enumerate the open `ask_user` questions (#515), answered by the
    /// runtime's open-question registry with
    /// [`OutEvent::QuestionList`][crate::protocol::OutEvent::QuestionList].
    /// `session` is a result filter, not a routing target —
    /// [`session`][InMsg::session] is `None` for it.
    ListQuestions {
        correlation_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<SessionId>,
    },
    /// Enumerate the outstanding background jobs, scripts and launched
    /// sub-agents (#607, ADR-0161 §6), answered by the runtime's registries
    /// with [`OutEvent::OperationList`][crate::protocol::OutEvent::OperationList].
    /// `session` filters, like [`ListQuestions`][InMsg::ListQuestions]'s.
    ListOperations {
        correlation_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<SessionId>,
    },
    /// Enumerate the tool calls parked awaiting
    /// [`Approve`][InMsg::Approve]/[`Reject`][InMsg::Reject] (#726), answered
    /// by the runtime's parked-decision registry with
    /// [`OutEvent::PendingList`][crate::protocol::OutEvent::PendingList].
    /// `root` filters to that session's live spawn sub-tree.
    ListPending {
        correlation_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root: Option<SessionId>,
    },
    /// Terminate a live session: its task exits and emits
    /// [`OutEvent::SessionEnded`], and the id is tombstoned (ADR-0028).
    /// Distinct from [`Stop`][InMsg::Stop], which only cancels the turn.
    /// Unknown / already-closed ids are a no-op; mint a fresh id
    /// ([`SessionId::new_uuid`]) rather than reusing a closed one.
    CloseSession { session: SessionId },
    /// Evict a live session (and its spawn sub-tree) from memory **without**
    /// tombstoning its id (#318, ADR-0077): a later
    /// [`Holly::resume`][crate::Holly::resume] rebuilds it from the embedder's
    /// log. A mid-stream turn is torn down; its uncommitted round is discarded
    /// exactly as replay drops it. Emits [`OutEvent::SessionHibernated`].
    /// Trusted-only. Unknown ids are a no-op.
    HibernateSession { session: SessionId },
    /// Switch the session's permission **mode** by name (ADR-0207). Core never
    /// evaluates the name — the runtime owns the mode table. Applied
    /// immediately, turn live or not: a mode is only consulted when the next
    /// tool call is graded (#560). Acks with [`OutEvent::ModeChanged`].
    /// Trusted-only by default: a mode carries authority (see
    /// [`wire_allowed`][InMsg::wire_allowed]).
    SetMode { session: SessionId, mode: String },
    /// Switch the session's live model/provider (#218): the runtime's
    /// [`EngineConfig::model_resolver`][crate::EngineConfig] rebuilds the
    /// backend. Acks with [`OutEvent::ModelChanged`]; an unknown provider or a
    /// missing key is an [`OutEvent::Error`]. Deferred while a turn is live.
    SetModel {
        session: SessionId,
        provider: String,
        model: String,
    },
    /// Live-adjust generation knobs (#374, ADR-0094). `overrides` is partial —
    /// a `None` field leaves the value unchanged — merged with
    /// [`GenerationParams::apply_overrides`]. Always acks with the full
    /// effective [`OutEvent::GenerationChanged`]; the merge is also recorded per
    /// agent so a resumed session keeps it. Deferred while a turn is live.
    SetGeneration {
        session: SessionId,
        overrides: GenerationParams,
    },
    /// Set the session's display metadata: a `name` (title) and/or the current
    /// `action`. `None` leaves a field, `Some("")` clears it. Applied
    /// immediately, never deferred; always acks with
    /// [`OutEvent::SessionMetaChanged`]. `if_unset` (#553) applies `name` only
    /// when the session has none yet, so a generated title never overwrites a
    /// user's `/name`.
    SetSessionMeta {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        if_unset: bool,
    },
    /// Run one out-of-band LLM op outside the turn loop (#324, ADR-0082): `op`
    /// is matched by `session::ops::run_oneshot` (`"compact"` today; an
    /// unknown op is an `Error`). `"compact"`'s `args`: `instructions`
    /// (optional steer) and `kept` (optional keep-tail, #397). Deferred while
    /// a turn is live.
    Oneshot {
        session: SessionId,
        op: String,
        #[serde(default)]
        args: serde_json::Value,
    },
    /// The host's typed compaction (#1047, ADR-0274): `Oneshot`'s
    /// `"compact"`, plus a `system_prompt` the successor runs on instead of
    /// the source's. The summary is made under the source's own prompt; the
    /// successor announces its prompt with [`OutEvent::SystemPromptChanged`],
    /// which pins it for every later round and replay. `None` keeps the
    /// source's. Success is the source's `Compacted` then the successor's
    /// `SessionStarted { predecessor }`; a failure is an `Error` + `Done` on
    /// `session`, which stays live and unchanged. Deferred while a turn is
    /// live. Trusted-only: a system prompt is authority.
    Compact {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system_prompt: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kept: Option<u32>,
    },
    /// Revert the file edits this session and its spawn sub-tree made after
    /// user turn `to_turn` (#731, ADR-0212; 1-based, `Some(0)` = all, `None`
    /// = undo the latest turn with edits). Core does no file I/O: it calls
    /// `EngineConfig::file_reverter`, then emits [`OutEvent::FilesReverted`]
    /// and, when anything was restored, appends a user-role note to `Context`.
    /// Deferred while a turn is live. Trusted-only: it writes files.
    RevertFiles {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_turn: Option<u32>,
    },
    /// Fork `session` into a new independent root without compacting (#786,
    /// ADR-0223): a verbatim copy of its `Context`, or of turns `1..=at_turn`,
    /// with the same agent and the live model/generation/mode; the source stays
    /// live. Announced by the fork's `SessionStarted` +
    /// [`OutEvent::SessionForked`]. Deferred while a turn is live, so a fork
    /// starts idle. Trusted-only, like [`Spawn`][InMsg::Spawn].
    ForkSession {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at_turn: Option<u32>,
    },
    /// Change `session`'s working directory (#764, ADR-0224). `dir` is
    /// absolute or relative to the current one; the supervisor validates it
    /// through `EngineConfig::workdir_resolver` on arrival and refuses a bad
    /// one with an `Error`. `approve` is an escape-root approval (ADR-0109)
    /// for a directory outside the root. Deferred while a turn is live; acks
    /// with [`OutEvent::WorkdirChanged`]. Trusted-only.
    SetWorkdir {
        session: SessionId,
        dir: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approve: Option<ApprovalScope>,
    },
    /// Spawn a session running `prompt` under the named `agent` (#60,
    /// ADR-0021). `parent = Some(p)` makes a child sub-agent under `p`;
    /// `parent = None` a root — a `/compact` successor sets `predecessor`
    /// (ADR-0110) to record its source without joining the source's sub-tree.
    /// Trusted-only: the runtime's `agent` tool issues it.
    Spawn {
        session: SessionId,
        #[serde(default)]
        parent: Option<SessionId>,
        /// The session this one succeeds (a `/compact` fork, ADR-0110). Non-live
        /// lineage only — never a spawn edge.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        predecessor: Option<SessionId>,
        agent: String,
        prompt: String,
        /// Owning user for a multi-user deployment (#522, ADR-0147); only read
        /// for a true root spawn — a child or successor inherits its
        /// parent's/predecessor's.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<UserId>,
        /// The model the session starts on (#725), resolved through the
        /// `model_resolver` before the first round; wins over the agent's pin.
        /// Unresolvable **refuses the spawn** with an `Error`, never a silent
        /// default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<ModelChoice>,
        /// The permission mode the session starts in (#763, ADR-0218); wins
        /// over the agent's `default_mode` for a root, clamped to the parent's
        /// for a child ([`EngineConfig::mode_ladder`][crate::EngineConfig::mode_ladder]),
        /// ignored by a compaction successor. A name off a non-empty ladder
        /// refuses the spawn.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
        /// The working directory the session starts in (#764, ADR-0224),
        /// validated like [`SetWorkdir`][InMsg::SetWorkdir]'s `dir` with no
        /// approval; a bad one refuses the spawn. `None` inherits.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workdir: Option<String>,
    },
    /// Resume a session from replayed log records (internal, not serialized).
    /// Shared (`Arc`), since the supervisor fans the same log out on the
    /// inbound bus to every runtime service that learns from it.
    #[serde(skip)]
    Resume {
        session: SessionId,
        records: std::sync::Arc<[(Option<InMsg>, OutEvent)]>,
        /// `session` is a fresh id the log never names, resumed as a copy of
        /// the log's root ([`Holly::resume_copy`][crate::Holly::resume_copy]),
        /// not that session's own log.
        copy: bool,
    },
}

#[cfg(test)]
mod tests;
