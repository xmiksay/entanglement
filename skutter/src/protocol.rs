//! `skutter`'s protocol extension (#939): the frames only this coding CLI
//! answers — the global MCP roster's admin ops and the session-log history
//! query — kept out of the engine's `InMsg`/`OutEvent`, which core would only
//! have carried through untouched.
//!
//! A [`CodingBus`] is their in-process transport, the twin of `Holly`'s
//! inbox/outbox: a head [`send`][CodingBus::send]s a [`CodingMsg`], the
//! responder that owns the state answers with a [`CodingEvent`]. The wire
//! heads (`pipe`, `serve`) read a frame as either protocol ([`Frame::parse`])
//! and relay both event streams; the kinds never overlap.

use entanglement_core::{InMsg, OutEvent, SessionId};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

mod mcp;

pub use mcp::redact_url;
pub use mcp::{McpAction, McpAuthAction, McpAuthStatus, McpServerSpec, McpServerStatus};

/// Room for a burst of replies before a slow subscriber lags.
const BUS_CAPACITY: usize = 256;

/// Every [`CodingMsg`] `kind` tag — only which parse error [`Frame::parse`]
/// reports depends on it, never where a frame goes.
const CODING_KINDS: &[&str] = &[
    "mcp_list",
    "mcp_add",
    "mcp_remove",
    "mcp_auth",
    "replay_from",
];

/// Inbound: head → `skutter`'s responders.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CodingMsg {
    /// List every registered MCP server (#375) → [`CodingEvent::McpList`].
    McpList { correlation_id: String },
    /// Hot-connect an MCP server in this process (#375) →
    /// [`CodingEvent::McpChanged`]; `config.yml` is rewritten on success.
    /// Trusted-only (ADR-0124): a stdio `config` spawns a local subprocess.
    McpAdd { name: String, config: McpServerSpec },
    /// Disconnect an MCP server and drop its tools (#375) →
    /// [`CodingEvent::McpChanged`]. Trusted-only.
    McpRemove { name: String },
    /// Sign in to, check or drop a server's OAuth credential (ADR-0153) →
    /// [`CodingEvent::McpAuthChanged`]. Trusted-only: a `Connect` opens a
    /// browser and mints a durable credential.
    McpAuth { name: String, action: McpAuthAction },
    /// A late subscriber's history fetch (#160, ADR-0072): every persisted
    /// content event of root log `session` with a `seq` past `after_seq` (`0`
    /// = all) → [`CodingEvent::History`].
    ReplayFrom {
        session: SessionId,
        correlation_id: String,
        after_seq: u64,
    },
}

impl CodingMsg {
    /// Whether an untrusted wire head (`pipe`, `serve`) may forward this
    /// frame: the read-only queries only. An explicit `match`, so a new
    /// variant fails closed until someone decides.
    pub fn wire_allowed(&self) -> bool {
        match self {
            CodingMsg::McpList { .. } | CodingMsg::ReplayFrom { .. } => true,
            CodingMsg::McpAdd { .. } | CodingMsg::McpRemove { .. } | CodingMsg::McpAuth { .. } => {
                false
            }
        }
    }

    /// The serde `kind` tag, for diagnostics.
    pub fn kind(&self) -> &'static str {
        match self {
            CodingMsg::McpList { .. } => "mcp_list",
            CodingMsg::McpAdd { .. } => "mcp_add",
            CodingMsg::McpRemove { .. } => "mcp_remove",
            CodingMsg::McpAuth { .. } => "mcp_auth",
            CodingMsg::ReplayFrom { .. } => "replay_from",
        }
    }
}

/// Outbound: `skutter`'s responders → heads. None carries a `seq`, and none is
/// persisted — they ride the bus, never the engine's outbox the tap logs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CodingEvent {
    /// Every registered MCP server, connected or not (ADR-0226), in reply to
    /// [`CodingMsg::McpList`].
    McpList {
        correlation_id: String,
        servers: Vec<McpServerStatus>,
    },
    /// An MCP server was hot-added or removed. `error` set means the op was
    /// refused or failed and nothing changed — or, after a success, that
    /// saving `config.yml` failed, so the change holds for this process only.
    McpChanged {
        name: String,
        action: McpAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// An OAuth op's progress (ADR-0153): a `Connect` emits twice — the
    /// `authorize_url` while the browser consent is pending, then the outcome.
    McpAuthChanged { status: McpAuthStatus },
    /// `session`'s persisted content events past the requested cursor, in log
    /// order, in reply to [`CodingMsg::ReplayFrom`].
    History {
        correlation_id: String,
        session: SessionId,
        events: Vec<OutEvent>,
    },
}

impl CodingEvent {
    /// The reply to an MCP add/remove; `error` set means nothing changed (or,
    /// after a success, that saving `config.yml` failed).
    pub fn mcp_changed(name: String, action: McpAction, error: Option<String>) -> Self {
        CodingEvent::McpChanged {
            name,
            action,
            error,
        }
    }
}

/// One inbound wire frame of a `skutter` head: the engine protocol or the
/// coding extension.
#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    Engine(InMsg),
    Coding(CodingMsg),
}

impl Frame {
    /// Parse one JSON frame — as an [`InMsg`], else as a [`CodingMsg`]. A
    /// frame neither accepts reports the error of the protocol its `kind`
    /// names, so a malformed coding frame is not blamed on the engine.
    pub fn parse(text: &str) -> Result<Frame, serde_json::Error> {
        let engine = match serde_json::from_str::<InMsg>(text) {
            Ok(msg) => return Ok(Frame::Engine(msg)),
            Err(engine) => engine,
        };
        match serde_json::from_str::<CodingMsg>(text) {
            Ok(msg) => Ok(Frame::Coding(msg)),
            Err(coding) if names_coding_kind(text) => Err(coding),
            Err(_) => Err(engine),
        }
    }
}

/// Whether `text`'s `kind` tag is one of [`CODING_KINDS`].
fn names_coding_kind(text: &str) -> bool {
    #[derive(Deserialize)]
    struct Tag<'a> {
        #[serde(borrow)]
        kind: std::borrow::Cow<'a, str>,
    }
    serde_json::from_str::<Tag>(text).is_ok_and(|tag| CODING_KINDS.contains(&tag.kind.as_ref()))
}

/// The in-process transport for the coding extension. Cheap to clone; every
/// clone shares the same two channels.
#[derive(Debug, Clone)]
pub struct CodingBus {
    inbound: broadcast::Sender<CodingMsg>,
    events: broadcast::Sender<CodingEvent>,
}

impl Default for CodingBus {
    fn default() -> Self {
        Self {
            inbound: broadcast::channel(BUS_CAPACITY).0,
            events: broadcast::channel(BUS_CAPACITY).0,
        }
    }
}

impl CodingBus {
    /// Hand `msg` to every responder. Fire-and-forget like a wire frame: with
    /// no responder running (a test, a head with none) it is dropped.
    pub fn send(&self, msg: CodingMsg) {
        let _ = self.inbound.send(msg);
    }

    /// What a responder listens on.
    pub fn subscribe_inbound(&self) -> broadcast::Receiver<CodingMsg> {
        self.inbound.subscribe()
    }

    /// Broadcast a reply to every head subscribed.
    pub fn emit(&self, event: CodingEvent) {
        let _ = self.events.send(event);
    }

    /// A responder's handle for its replies. It keeps no channel open, so a
    /// responder holding only this and an inbound receiver ends once every
    /// `CodingBus` is dropped.
    pub fn replies(&self) -> Replies {
        Replies(self.events.downgrade())
    }

    /// What a head listens on, beside `Holly::subscribe`.
    pub fn subscribe(&self) -> broadcast::Receiver<CodingEvent> {
        self.events.subscribe()
    }
}

/// See [`CodingBus::replies`].
#[derive(Debug, Clone)]
pub struct Replies(broadcast::WeakSender<CodingEvent>);

impl Replies {
    /// Broadcast a reply; a no-op once the bus is gone (no head can hear it).
    pub fn emit(&self, event: CodingEvent) {
        if let Some(events) = self.0.upgrade() {
            let _ = events.send(event);
        }
    }
}

#[cfg(test)]
mod tests;
