//! The engine actor. [`Holly`] owns a process-wide inbox (`mpsc<InMsg>`) and
//! outbox (`broadcast<OutEvent>`). The supervisor routes inbound messages to
//! per-session tasks (lazily spawned, one per [`SessionId`]).
//!
//! This is the ABI foundation: an embedder holds a (cheaply-cloned) `Holly`,
//! calls [`Holly::send`] with typed [`InMsg`]s and drains
//! [`Holly::subscribe`] for [`OutEvent`]s — no serialization. Every transport
//! (stdio, WS, TUI) is a thin adapter over these two methods.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::{broadcast, mpsc};

use crate::protocol::{InMsg, OutEvent, SessionId, SessionInfo};
use entanglement_provider::ContentPart;

mod agent_catalog;
mod await_live;
mod config;
mod directory;
mod emit;
mod lineage;
mod outlets;
mod routing;
mod seq_cell;
mod seqs;
mod supervisor;
mod unknown_session;
mod wire_policy;

pub use agent_catalog::AgentCatalog;
pub use await_live::LiveError;
pub use config::{
    ConfigError, EngineConfig, FileReverter, SessionModel, SystemPromptResolver, ToolSpecResolver,
    WorkdirResolver,
};
pub(crate) use directory::SessionDirectory;
pub use emit::PersistenceSignal;
use outlets::Outlets;
pub use seq_cell::SeqCell;
pub use seqs::SeqLease;
pub(crate) use seqs::SeqRegistry;
use supervisor::supervisor;
pub use unknown_session::{SessionLoader, UnknownSession};
pub use wire_policy::WirePolicy;

/// Per-session settledness, shared between each session task (which owns the
/// writes, mirroring [`SeqRegistry`]) and the supervisor's idle-TTL sweep
/// (#363). `None` while the session is mid-turn or parked on a tool/approval/
/// question result (`Session::turn.is_some()`); `Some(instant)` records the
/// [`tokio::time::Instant`] it last became settled (`Session::turn` went back
/// to `None`) — using tokio's own clock, not `std::time::Instant`, so the sweep
/// stays test-friendly under a paused/advanced runtime clock. A session absent
/// from the map (not yet reached its first idle point, or already gone) is
/// treated as unsettled — the conservative default that never hibernates a
/// session the sweep can't positively prove is idle.
pub(crate) type ActivityRegistry = Arc<Mutex<HashMap<SessionId, Option<tokio::time::Instant>>>>;

/// Why [`Holly::send_from_wire`] refused an untrusted wire frame (#155).
#[derive(Debug, thiserror::Error)]
pub enum WireError {
    /// A trusted-only variant (`tool_result`, `spawn`, `set_mode`, …) arrived
    /// from a wire head and the engine's [`WirePolicy`] does not admit it
    /// ([`EngineConfig::wire_policy`]). The variant's `kind` tag is carried
    /// for diagnostics.
    #[error("privileged frame `{0}` refused from wire head (runtime-authored only)")]
    Privileged(&'static str),
    /// The engine inbox is closed (the actor stopped).
    #[error("engine inbox closed")]
    Closed,
}

const INBOX_CAPACITY: usize = 256;
const OUTBOX_CAPACITY: usize = 1024;
/// Bound on a per-session command channel (also the supervisor's routing cap).
const SESSION_CMD_CAPACITY: usize = 64;
/// Bound on the session→supervisor fork channel (ADR-0205). A session forks at
/// most once (it is retired immediately after), so this only ever holds frames
/// from distinct sessions compacting at the same moment.
const FORK_CAPACITY: usize = 64;
/// How many non-blocking `try_send` attempts the supervisor makes before it
/// sheds a command destined for a saturated session (ADR-0028). Yielding
/// between attempts lets a merely-behind session drain; a genuinely stalled one
/// sheds after the last attempt rather than blocking routing to other sessions.
const ROUTE_ATTEMPTS: usize = 8;
/// Profile a new session starts under (ADR-0207 stage 6a collapsed the
/// three-persona-plus-two roster to `general`/`plan`/`debug`; `general` is
/// the default worker persona, formerly named `build`). Public so a head
/// synthesizing its own trusted `Spawn` (the authenticated wire head,
/// ADR-0174) names the same profile the lazy-`Prompt` path resolves, instead
/// of a hardcoded string that could drift.
pub const DEFAULT_AGENT: &str = "general";
/// Permission mode a new session starts under (ADR-0207): authority is a
/// second, independent axis from the agent, so this deliberately shares no
/// definition with [`DEFAULT_AGENT`] — it only happens to share a spelling
/// with the *former* default agent name because `skutter`'s four-mode table
/// names its ordinary interactive posture `build` too. Core carries this name
/// opaquely; it validates against nothing, since the mode table lives in the
/// runtime.
pub const DEFAULT_MODE: &str = "build";

/// Handle to the running engine. Cheap to clone; the actor task lives until
/// [`shutdown`][Holly::shutdown] or until all clones drop (the inbox closes).
#[derive(Clone)]
pub struct Holly {
    inbox: mpsc::Sender<InMsg>,
    /// The outbox plus the fan-out of every inbound [`InMsg`] (lets e.g. the
    /// tool executor observe `Approve`/`Reject`/`Stop`, ADR-0010, #59).
    outlets: Arc<Outlets>,
    /// Shared per-session seq counters (#157) — see [`SeqRegistry`].
    seqs: SeqRegistry,
    /// The supervisor's live-session directory, read by
    /// [`session_info`][Self::session_info] (ADR-0211).
    directory: SessionDirectory,
    /// What [`send_from_wire`][Self::send_from_wire] admits (#937).
    wire_policy: Arc<WirePolicy>,
}

impl Holly {
    /// Spawn the engine actor with `cfg` and return a handle.
    pub fn spawn(cfg: EngineConfig) -> Self {
        let (inbox, rx) = mpsc::channel::<InMsg>(INBOX_CAPACITY);
        let (events, _) = broadcast::channel::<OutEvent>(OUTBOX_CAPACITY);
        let (inbound, _) = broadcast::channel::<InMsg>(INBOX_CAPACITY);
        let seqs = SeqRegistry::default();
        let activity: ActivityRegistry = Arc::new(Mutex::new(HashMap::new()));
        let directory = SessionDirectory::default();
        let wire_policy = Arc::new(cfg.wire_policy.clone());
        let (supervisor_events, supervisor_inbound) = (events.clone(), inbound.clone());
        let supervisor_seqs = seqs.clone();
        let supervisor_directory = directory.clone();
        let (outlets, shutdown) = Outlets::new(events, inbound);
        outlets.set_supervisor(tokio::spawn(async move {
            supervisor(
                rx,
                supervisor_events,
                supervisor_inbound,
                supervisor_seqs,
                activity,
                supervisor_directory,
                cfg,
                shutdown,
            )
            .await
        }));
        Self {
            inbox,
            outlets: Arc::new(outlets),
            seqs,
            directory,
            wire_policy,
        }
    }

    /// Stop every session and the supervisor, closing both broadcasts however
    /// many clones are still alive (#700). Afterwards `send` fails and a fresh
    /// subscription is already closed. Idempotent.
    pub async fn shutdown(&self) {
        if let Some(supervisor) = self.outlets.close() {
            let _ = supervisor.await;
        }
    }

    /// The engine's own record of `session` — owning `user`, `parent`,
    /// compaction `predecessor`, `agent`, whether it is a `root` — read
    /// synchronously from the supervisor's directory (ADR-0211), so an
    /// ownership check never races a broadcast watcher.
    ///
    /// `Some` from the moment the supervisor registers the session (before its
    /// `SessionStarted` is broadcast) until it processes the session's
    /// `CloseSession` or hibernation; `None` for an unknown, closed or
    /// hibernated id. Resuming a hibernated session (explicitly, or through
    /// the unknown-session policy, ADR-0210) restores the same lineage and
    /// user from its log.
    ///
    /// This window is **not** [`is_live`][Self::is_live]'s: `session_info` turns
    /// `Some` earlier (at supervisor registration, before the session task
    /// starts and registers its seq counter) and `None` earlier (when the
    /// supervisor processes the close/hibernate, while `is_live` stays `true`
    /// until the task retires and emits `SessionEnded`/`SessionHibernated`).
    /// Don't combine the two assuming they agree.
    ///
    /// Event routing should key on the id's tenant prefix
    /// instead ([`mint_id`][crate::mint_id] keeps it across the lineage): a
    /// session's own trailing events such as `SessionEnded` arrive after its
    /// entry is gone.
    pub fn session_info(&self, session: &SessionId) -> Option<SessionInfo> {
        self.directory.get(session)
    }

    /// Push an [`InMsg`] into the engine — the **privileged in-process** entry
    /// point. An in-process embedder (a head, the runtime tool executor) holds a
    /// `Holly` and is trusted to author any frame, including the runtime-only
    /// [`ToolResult`][InMsg::ToolResult]/[`Spawn`][InMsg::Spawn]. A head relaying
    /// **untrusted wire bytes** must use [`send_from_wire`][Self::send_from_wire]
    /// instead, which enforces the engine's [`WirePolicy`] (#155, #937).
    // The raw tokio `SendError<InMsg>` is the deliberate return type: it carries
    // the rejected frame back to an embedder that may want to re-route it.
    // Boxing it (clippy 1.98's `result_large_err` suggestion) would churn the
    // public API of every head for a size no caller ever moves in bulk.
    #[allow(clippy::result_large_err)]
    pub async fn send(&self, msg: InMsg) -> Result<(), mpsc::error::SendError<InMsg>> {
        self.inbox.send(msg).await
    }

    /// Relay an [`InMsg`] **deserialized from an untrusted wire head** (stdio
    /// `pipe`, WebSocket `serve`), enforcing the trusted/untrusted frame
    /// split (#155). A trusted-only variant the engine's [`WirePolicy`] does
    /// not admit ([`EngineConfig::wire_policy`]; by default every variant
    /// [`InMsg::wire_allowed`] refuses) is **refused**, not routed — a forged
    /// `ToolResult` would resolve a parked turn on `request_id` alone
    /// (bypassing execution + permission) and a forged `Spawn` would bypass
    /// the tool path's spawn-refusal gate. Admitted frames pass through to
    /// [`send`][Self::send]. The runtime's own executor never calls this;
    /// it holds the privileged handle and uses
    /// [`submit_tool_result`][Self::submit_tool_result].
    pub async fn send_from_wire(&self, msg: InMsg) -> Result<(), WireError> {
        if !self.wire_policy.admits(&msg) {
            let err = WireError::Privileged(msg.variant_name());
            tracing::warn!(variant = msg.variant_name(), %err, "refused InMsg from wire head");
            return Err(err);
        }
        self.inbox.send(msg).await.map_err(|_| WireError::Closed)
    }

    /// Submit a tool result over the **privileged in-process handle** (#155). This
    /// is the sanctioned path for the runtime tool executor to fold a completed
    /// `ToolExec` round-trip back into the parked turn — kept distinct from the
    /// untrusted [`send_from_wire`][Self::send_from_wire] path so a `ToolResult`
    /// is never forgeable off the wire. A thin wrapper over the privileged
    /// [`send`][Self::send]; the executor holds a `Holly`, so it is trusted.
    /// `is_error`/`duration_ms` (#636, ADR-0176) are the structured side channel
    /// — whether the call was denied/masked/refused/errored, and how long
    /// execution took — carried alongside `content`'s text. `exit_code` (#681,
    /// ADR-0186) extends it with a process-running tool's numeric exit status
    /// (`None` for every non-process tool and for a signal-killed process).
    #[allow(clippy::result_large_err)] // see `send` — the raw SendError is deliberate
    pub async fn submit_tool_result(
        &self,
        session: SessionId,
        request_id: String,
        content: Vec<ContentPart>,
        is_error: bool,
        duration_ms: Option<u64>,
        exit_code: Option<i32>,
    ) -> Result<(), mpsc::error::SendError<InMsg>> {
        self.send(InMsg::ToolResult {
            session,
            request_id,
            content,
            is_error,
            duration_ms,
            exit_code,
        })
        .await
    }

    /// Whether `session` has a running task: `true` from its
    /// [`SessionStarted`][OutEvent::SessionStarted] through its
    /// [`SessionEnded`][OutEvent::SessionEnded]/[`SessionHibernated`][OutEvent::SessionHibernated].
    /// A cheap synchronous read of the engine's own registry, so an embedder
    /// need not mirror liveness by folding the broadcast. Advisory only: a
    /// message already in the inbox may change the answer before it is routed —
    /// use [`EngineConfig::unknown_session`] to decide what a message to a
    /// non-live id does, rather than check-then-send (ADR-0210).
    ///
    /// A task started for an id whose hibernated task is still tearing down
    /// waits before it registers (ADR-0244), so this reads `false` from the
    /// old task's retire until the new one's `SessionStarted`, which can span
    /// the whole teardown, although the supervisor already routes to the new
    /// task and lists it. A task that panicked never retires, so its id reads
    /// `true` until the next task under it starts.
    pub fn is_live(&self, session: &SessionId) -> bool {
        // Only a running task counts: a retired session's kept seq cell
        // (ADR-0239, ADR-0244) never makes it live.
        self.seqs.is_live(session)
    }

    /// Subscribe to the outbound event stream (every session, fan-out).
    pub fn subscribe(&self) -> broadcast::Receiver<OutEvent> {
        self.outlets.subscribe()
    }

    /// Pin `session`'s seq counter while detached work runs for it (#891,
    /// ADR-0244). A retired session's counter (ADR-0239) is otherwise
    /// evicted once enough other sessions retire, after which
    /// [`emit_for_session`][Self::emit_for_session] mints the seq-`0`
    /// sentinel. While the returned [`SeqLease`] lives the counter stays,
    /// across a hibernate, a resume or an end. Take it while the session is
    /// live and drop it when the work ends; an id that never started gets a
    /// lease that pins nothing.
    pub fn seq_lease(&self, session: &SessionId) -> SeqLease {
        self.seqs.lease(session)
    }

    /// Subscribe to the inbound [`InMsg`] fan-out. Every message sent through
    /// [`send`][Self::send] is cloned here before the supervisor routes it, so a
    /// runtime service (e.g. the tool executor) can react to `Approve`/`Reject`/
    /// `Stop` without the engine having to interpret them.
    pub fn subscribe_inbound(&self) -> broadcast::Receiver<InMsg> {
        self.outlets.subscribe_inbound()
    }

    /// Resume `root_id` from its replayed `(Option<InMsg>, OutEvent)` log
    /// records: the supervisor rebuilds the session state and spawns a task
    /// seeded from it. Returns `root_id`.
    ///
    /// A compacted-away session is not resumable (ADR-0243). The supervisor
    /// refuses one when this process has seen its successor or `records`
    /// start it (a sub-agent's successor shares its root log), so an
    /// embedder resuming a root from its own store must refuse an id that a
    /// later root's `SessionStarted.predecessor` names, and resume that
    /// successor instead.
    ///
    /// `records` must be `root_id`'s own log: one that starts it (a
    /// sub-agent's is its root's whole log, #1025), or an empty one (a
    /// blank session). A log that starts others but never `root_id`, or a
    /// non-empty one that starts nobody (a pre-0.9 log, or one that lost its
    /// start row, #1027), is refused with an `Error`; to resume a log into a
    /// fresh id, use [`resume_copy`][Self::resume_copy].
    #[allow(clippy::result_large_err)] // see `send` — the raw SendError is deliberate
    pub async fn resume(
        &self,
        root_id: SessionId,
        records: impl Into<Arc<[(Option<InMsg>, OutEvent)]>>,
    ) -> Result<SessionId, mpsc::error::SendError<InMsg>> {
        self.send_resume(root_id, records, false).await
    }

    /// Resume a **copy** of the log's root into `new_id`, an id the log
    /// never names: the way to resume a truncated prefix into a fresh id
    /// (`resumable_prefix`). The copy is a root with the log root's
    /// conversation, agent and user, no `predecessor`, and none of its
    /// sub-agents. Refused with an `Error` when non-empty `records` start
    /// no root (#1027), when they name `new_id`, or for an id this engine
    /// has already seen (live, hibernated, ended or known as a sub-agent).
    /// Returns `new_id`.
    ///
    /// `records` is an `Arc` slice (a `Vec` converts), so resuming several
    /// ids from one log shares it instead of copying it per call.
    #[allow(clippy::result_large_err)] // see `send` — the raw SendError is deliberate
    pub async fn resume_copy(
        &self,
        new_id: SessionId,
        records: impl Into<Arc<[(Option<InMsg>, OutEvent)]>>,
    ) -> Result<SessionId, mpsc::error::SendError<InMsg>> {
        self.send_resume(new_id, records, true).await
    }

    #[allow(clippy::result_large_err)] // see `send` — the raw SendError is deliberate
    async fn send_resume(
        &self,
        session: SessionId,
        records: impl Into<Arc<[(Option<InMsg>, OutEvent)]>>,
        copy: bool,
    ) -> Result<SessionId, mpsc::error::SendError<InMsg>> {
        self.inbox
            .send(InMsg::Resume {
                session: session.clone(),
                records: records.into(),
                copy,
            })
            .await?;
        Ok(session)
    }

    /// Hibernate a session: evict its in-memory state without tombstoning the id
    /// (#318, ADR-0077). Tears down the session task and its sub-tree, releasing
    /// each [`Context`][crate::context::Context], but leaves the id **resumable**
    /// — a later [`resume`][Self::resume] rebuilds it from the embedder's event
    /// log. The **privileged in-process** control for a long-lived embedder to cap
    /// memory across many sessions; it is trusted-only (not wire-allowed), so a
    /// wire head cannot evict another session. A thin wrapper over the privileged
    /// [`send`][Self::send]. Emits [`OutEvent::SessionHibernated`]; an unknown id
    /// is a no-op.
    #[allow(clippy::result_large_err)] // see `send` — the raw SendError is deliberate
    pub async fn hibernate(&self, session: SessionId) -> Result<(), mpsc::error::SendError<InMsg>> {
        self.send(InMsg::HibernateSession { session }).await
    }
}
