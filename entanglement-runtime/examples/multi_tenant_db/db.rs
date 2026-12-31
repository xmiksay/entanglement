//! The in-memory stand-in for the embedder's database: tenant rows, the
//! session-log table, the provider keys and the tenant data a script binding
//! reaches. The storage seams are implemented over it — `RecordSink` and
//! `SessionLoader` here, `GrantStore` in `grants.rs` — the way a
//! Postgres-backed head implements them over its pool.
//!
//! The rule every seam below follows: the engine calls them on its own hot
//! paths, so they answer from memory and never block. A real `RecordSink`
//! hands each row to a bounded channel + writer task; a real resolver reads
//! a cache the embedder refreshes on its own schedule.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};

use anyhow::Context;
use async_trait::async_trait;
use entanglement_core::{
    InMsg, OutEvent, PermissionProfile, SecretString, SessionId, SessionLoader, UserId,
};
use entanglement_runtime::persistence::RecordSink;
use entanglement_runtime::session_store::{integrity_gap, pair_records, LogPayload, LogRecord};

/// One `tenants` row: everything the session policy and the resolver read.
pub struct TenantRow {
    /// The tenant's rules: a default plus per-tool rules (a real head stores
    /// them per role).
    pub permission: PermissionProfile,
    /// The embedder binding sets its scripts may call.
    pub binding_sets: Vec<String>,
    /// Its own script libraries: `(name, Rune source)`.
    pub libraries: Vec<(String, String)>,
    /// Its MCP servers: `(name, url, bearer token)` — HTTP only. Tenant
    /// data: the session policy refuses a value it cannot pass on verbatim
    /// (`policy::http_server`, #1124).
    pub mcp: Vec<(String, String, SecretString)>,
}

/// One `session_log` row: the root `RecordSink::append` was handed, the
/// record's own session (a sub-agent's records go under their root), the
/// indexed columns of a session's start row, and the record as the JSON a
/// `jsonb` column would hold.
pub struct LogRow {
    pub root: SessionId,
    pub session: SessionId,
    pub start: Option<StartRow>,
    pub record: serde_json::Value,
}

/// The columns a `SessionStarted` row is indexed by.
pub struct StartRow {
    /// Its owning user — the head's ownership check for an evicted id.
    pub user: Option<UserId>,
    /// The root this one succeeds (a compaction's successor root), which
    /// makes that predecessor not resumable.
    pub succeeds: Option<SessionId>,
}

#[derive(Default)]
pub struct Db {
    pub tenants: RwLock<HashMap<String, TenantRow>>,
    pub log: Mutex<Vec<LogRow>>,
    /// How often the `SessionLoader` ran — the example checks a resume
    /// really went through it.
    pub loads: AtomicUsize,
    /// The tenant data the `kb::` bindings read and write: `(tenant, note)`.
    pub notes: Mutex<Vec<(String, String)>>,
    /// What `kb::publish` put on a tenant's site: `(tenant, text)`.
    pub published: Mutex<Vec<(String, String)>>,
    /// Provider name → API key, as the site's admin stored it.
    pub provider_keys: RwLock<HashMap<String, SecretString>>,
    /// Principals (`{tenant}:{user}`) logged out: their frames are refused
    /// and their sessions resolve no MCP scope and no bindings.
    pub logged_out: RwLock<HashSet<String>>,
}

/// The `{tenant}:{uuid}` convention: the tenant is the id up to its first
/// `:`, which every sub-agent, successor and fork inherits (ADR-0211). An id
/// without one belongs to no tenant: every seam below denies it.
pub fn tenant_of(session: &SessionId) -> Option<&str> {
    session.tenant().filter(|tenant| !tenant.is_empty())
}

impl Db {
    /// The rows stored under `root` (the whole tree's log).
    pub fn rows_under(&self, root: &SessionId) -> usize {
        let log = self.log.lock().expect("log table lock");
        log.iter().filter(|row| &row.root == root).count()
    }

    /// The last record stored under `root`, decoded.
    pub fn last_record(&self, root: &SessionId) -> anyhow::Result<Option<LogRecord>> {
        Ok(self.records_of(root)?.pop())
    }

    /// The root whose log holds `id`'s `SessionStarted` — the #1025 lookup:
    /// a sub-agent's records are stored under its root, so its own id is
    /// found through its start row, not by a row keyed by it.
    fn root_of(&self, id: &SessionId) -> Option<SessionId> {
        let log = self.log.lock().expect("log table lock");
        log.iter()
            .find(|row| row.start.is_some() && &row.session == id)
            .map(|row| row.root.clone())
    }

    /// The user owning `id`, from its start row — or, for a sub-agent
    /// started without one, its root's (a child inherits its root's user).
    pub fn owner_of(&self, id: &SessionId) -> Option<UserId> {
        let root = self.root_of(id)?;
        let log = self.log.lock().expect("log table lock");
        let user_of = |session: &SessionId| {
            log.iter()
                // The start row, not the first: the tap may write records it
                // held for the session ahead of its `SessionStarted`.
                .find(|row| row.start.is_some() && &row.session == session)
                .and_then(|row| row.start.as_ref()?.user.clone())
        };
        user_of(id).or_else(|| user_of(&root))
    }

    pub fn is_logged_out(&self, principal: &str) -> bool {
        let logged_out = self.logged_out.read().expect("logged_out lock");
        logged_out.contains(principal)
    }

    /// The root a later root succeeds `id` with, if `id` was compacted away.
    fn successor_of(&self, id: &SessionId) -> Option<SessionId> {
        let log = self.log.lock().expect("log table lock");
        log.iter()
            .find(|row| row.start.as_ref().and_then(|s| s.succeeds.as_ref()) == Some(id))
            .map(|row| row.session.clone())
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
            start: match &record.payload {
                LogPayload::Out(OutEvent::SessionStarted {
                    session,
                    predecessor,
                    root,
                    user,
                    ..
                }) if session == &record.session => Some(StartRow {
                    user: user.clone(),
                    // A sub-agent's successor starts in the same root log,
                    // where core refuses its predecessor by itself.
                    succeeds: predecessor.clone().filter(|_| *root),
                }),
                _ => None,
            },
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
    /// `Some(vec![])`, which would start a blank session under it. `Err` for
    /// a compacted-away root: its successor starts in another root's log,
    /// which core never sees from this one.
    async fn load(&self, id: &SessionId) -> anyhow::Result<Option<Vec<(Option<InMsg>, OutEvent)>>> {
        self.loads.fetch_add(1, Ordering::Relaxed);
        let Some(root) = self.root_of(id) else {
            return Ok(None);
        };
        if let Some(successor) = self.successor_of(id) {
            anyhow::bail!("{id} was compacted away into {successor}; resume that instead");
        }
        let records = self.records_of(&root)?;
        if let Some(dropped) = integrity_gap(&records) {
            anyhow::bail!("the log of {root} lost {dropped} record(s); refusing to resume {id}");
        }
        Ok(Some(pair_records(&records)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started(
        db: &Db,
        root: &str,
        id: &str,
        predecessor: Option<&str>,
        user: Option<&str>,
    ) -> SessionId {
        let (root, id) = (SessionId::new(root), SessionId::new(id));
        let event = OutEvent::SessionStarted {
            session: id.clone(),
            parent: (root != id).then(|| root.clone()),
            predecessor: predecessor.map(SessionId::new),
            agent: "general".into(),
            mode: "build".into(),
            model: None,
            root: root == id,
            ts: 0,
            user: user.map(UserId::new),
        };
        let record = LogRecord::new(id.clone(), LogPayload::Out(event));
        db.append(&root, &record).expect("append");
        id
    }

    #[tokio::test]
    async fn a_compacted_away_root_is_refused() {
        let db = Db::default();
        let old = started(&db, "acme:old", "acme:old", None, Some("alice"));
        started(&db, "acme:new", "acme:new", Some("acme:old"), Some("alice"));
        let err = db.load(&old).await.expect_err("compacted away");
        assert!(err.to_string().contains("acme:new"), "{err}");
        assert!(db.load(&SessionId::new("acme:new")).await.is_ok());
        assert!(db
            .load(&SessionId::new("acme:none"))
            .await
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_child_without_a_user_is_owned_by_its_root_user() {
        let db = Db::default();
        started(&db, "acme:r", "acme:r", None, Some("alice"));
        let child = started(&db, "acme:r", "acme:c", None, None);
        assert_eq!(db.owner_of(&child), Some(UserId::new("alice")));
        assert_eq!(db.owner_of(&SessionId::new("acme:x")), None);
    }
}
