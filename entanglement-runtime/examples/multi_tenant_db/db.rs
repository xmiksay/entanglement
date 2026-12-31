//! The in-memory stand-in for the embedder's database: tenant rows, the
//! session-log table, the grants table, the provider keys and the tenant
//! data a script binding reaches. Every engine seam that touches storage is
//! implemented over it here — `RecordSink`, `SessionLoader`, `GrantStore` —
//! the way a Postgres-backed head implements them over its pool.
//!
//! The rule every seam below follows: the engine calls them on its own hot
//! paths, so they answer from memory and never block. A real `RecordSink`
//! hands each row to a bounded channel + writer task; a real resolver reads
//! a cache the embedder refreshes on its own schedule.

use std::collections::HashMap;
use std::sync::{Mutex, RwLock};

use anyhow::Context;
use async_trait::async_trait;
use entanglement_core::{
    ApprovalScope, InMsg, OutEvent, Permission, SecretString, SessionId, SessionLoader,
};
use entanglement_runtime::persistence::RecordSink;
use entanglement_runtime::policy::GrantStore;
use entanglement_runtime::session_store::{integrity_gap, pair_records, LogPayload, LogRecord};

/// One `tenants` row: everything the session policy and the resolver read.
pub struct TenantRow {
    /// The tenant's permission baseline (a real head stores rules per role).
    pub permission: Permission,
    /// The embedder binding sets its scripts may call.
    pub binding_sets: Vec<String>,
    /// Its own script libraries: `(name, Rune source)`.
    pub libraries: Vec<(String, String)>,
    /// Its MCP servers: `(name, url, bearer token)` — HTTP only.
    pub mcp: Vec<(String, String, SecretString)>,
}

/// One `session_log` row: the root `RecordSink::append` was handed, the
/// record's own session (a sub-agent's records go under their root), an
/// indexed flag for the session's start row, and the record as the JSON a
/// `jsonb` column would hold.
pub struct LogRow {
    pub root: SessionId,
    pub session: SessionId,
    pub starts_session: bool,
    pub record: serde_json::Value,
}

/// One `grants` row — an "always allow" a tenant earned, kept per tenant so
/// it outlives the session it was approved in.
#[derive(PartialEq, Eq)]
struct GrantRow {
    tenant: String,
    tool: String,
    arg: Option<String>,
    mode: String,
}

#[derive(Default)]
pub struct Db {
    pub tenants: RwLock<HashMap<String, TenantRow>>,
    pub log: Mutex<Vec<LogRow>>,
    grants: Mutex<Vec<GrantRow>>,
    /// The tenant data the `kb::` bindings read and write: `(tenant, note)`.
    pub notes: Mutex<Vec<(String, String)>>,
    /// Provider name → API key, as the site's admin stored it.
    pub provider_keys: RwLock<HashMap<String, SecretString>>,
}

/// The `{tenant}:{uuid}` convention: the tenant is the id up to its first
/// `:`, which every sub-agent, successor and fork inherits (ADR-0211).
pub fn tenant_of(session: &SessionId) -> &str {
    session.tenant().unwrap_or(&session.0)
}

impl Db {
    /// The rows stored under `root` (the whole tree's log).
    pub fn rows_under(&self, root: &SessionId) -> usize {
        let log = self.log.lock().expect("log table lock");
        log.iter().filter(|row| &row.root == root).count()
    }

    /// The root whose log holds `id`'s `SessionStarted` — the #1025 lookup:
    /// a sub-agent's records are stored under its root, so its own id is
    /// found through its start row, not by a row keyed by it.
    fn root_of(&self, id: &SessionId) -> Option<SessionId> {
        let log = self.log.lock().expect("log table lock");
        log.iter()
            .find(|row| row.starts_session && &row.session == id)
            .map(|row| row.root.clone())
    }

    /// Decode `root`'s rows, oldest first. A row that fails to decode (a
    /// pre-0.9 `SessionStarted` is `RecordError::Unsupported`) refuses the
    /// whole load rather than resuming a partial history.
    fn records_of(&self, root: &SessionId) -> anyhow::Result<Vec<LogRecord>> {
        let log = self.log.lock().expect("log table lock");
        log.iter()
            .filter(|row| &row.root == root)
            .map(|row| LogRecord::from_value(row.record.clone()).context("decoding a log row"))
            .collect()
    }
}

impl RecordSink for Db {
    fn append(&self, root: &SessionId, record: &LogRecord) -> anyhow::Result<()> {
        let json = serde_json::to_value(record).context("encoding a log record")?;
        self.log.lock().expect("log table lock").push(LogRow {
            root: root.clone(),
            session: record.session.clone(),
            starts_session: matches!(
                &record.payload,
                LogPayload::Out(OutEvent::SessionStarted { session, .. }) if session == &record.session
            ),
            record: json,
        });
        Ok(())
    }
}

#[async_trait]
impl SessionLoader for Db {
    /// `UnknownSession::Resume`'s loader: map `id` (a root or a sub-agent)
    /// to the root holding its start row and hand back that root's whole
    /// log, paired. `None` for an id with no start row — never
    /// `Some(vec![])`, which would start a blank session under it.
    async fn load(&self, id: &SessionId) -> anyhow::Result<Option<Vec<(Option<InMsg>, OutEvent)>>> {
        let Some(root) = self.root_of(id) else {
            return Ok(None);
        };
        let records = self.records_of(&root)?;
        if let Some(dropped) = integrity_gap(&records) {
            anyhow::bail!("the log of {root} lost {dropped} record(s); refusing to resume {id}");
        }
        Ok(Some(pair_records(&records)))
    }
}

#[async_trait]
impl GrantStore for Db {
    fn is_granted(&self, session: &SessionId, tool: &str, arg: Option<&str>, mode: &str) -> bool {
        let wanted = GrantRow {
            tenant: tenant_of(session).to_string(),
            tool: tool.to_string(),
            arg: arg.map(String::from),
            mode: mode.to_string(),
        };
        self.grants.lock().expect("grants lock").contains(&wanted)
    }

    async fn record(
        &self,
        session: &SessionId,
        tool: &str,
        arg: Option<&str>,
        scope: ApprovalScope,
        mode: &str,
    ) {
        // `Once` keeps nothing; this store makes `Session` and `Always`
        // both tenant-wide rows (a real one would expire `Session` rows).
        if scope == ApprovalScope::Once {
            return;
        }
        self.grants.lock().expect("grants lock").push(GrantRow {
            tenant: tenant_of(session).to_string(),
            tool: tool.to_string(),
            arg: arg.map(String::from),
            mode: mode.to_string(),
        });
    }

    fn forget_session(&self, _session: &SessionId) {}
}
