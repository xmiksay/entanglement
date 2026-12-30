//! The scope's connect side (ADR-0188): the guarded lazy connect and the
//! eviction generation that keeps a connect begun before
//! [`McpScopes::evict_scope`] from caching after it. Split out of
//! `scoped.rs` along the 400-line cap.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};

use super::super::McpTool;
use entanglement_core::SessionId;

use super::{
    auth_required_message, clash_warnings, usable_servers, McpScope, McpScopes, ScopeServer,
};
use crate::tools::Tool;

/// Ceiling on a lazy connect (#556): a hung server must not park the
/// calling turn forever.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);

impl McpScopes {
    /// Connect every server in the session's scope, concurrently and
    /// best-effort, so `list_mcp` shows their tools before the first prompt.
    /// Returns per-server failures — empty means every server connected.
    /// Optional: `mcp_tools` and a dispatch connect a server lazily anyway.
    pub async fn prewarm(self: &Arc<Self>, session: &SessionId) -> Vec<(String, anyhow::Error)> {
        let Some(scope) = self.scope_of(session) else {
            return Vec::new();
        };
        for warning in clash_warnings(&scope.servers) {
            tracing::warn!("MCP scope `{}`: {warning}", scope.key);
        }
        self.connect_each(scope, |_| true).await
    }

    /// Connect, like [`prewarm`][Self::prewarm], only the servers of a
    /// session's `scope` that `pick` names — a script's launch connects the
    /// servers its text calls, so their `mcp::<server>` namespaces exist
    /// (#941).
    pub(crate) async fn connect_picked(
        self: &Arc<Self>,
        scope: Option<Arc<McpScope>>,
        pick: impl Fn(&str) -> bool,
    ) -> Vec<(String, anyhow::Error)> {
        match scope {
            Some(scope) => self.connect_each(scope, pick).await,
            None => Vec::new(),
        }
    }

    async fn connect_each(
        self: &Arc<Self>,
        scope: Arc<McpScope>,
        pick: impl Fn(&str) -> bool,
    ) -> Vec<(String, anyhow::Error)> {
        let mut pending = tokio::task::JoinSet::new();
        for name in usable_servers(&scope.servers).0 {
            if !pick(name) {
                continue;
            }
            let this = self.clone();
            let scope = scope.clone();
            let name = name.to_string();
            pending.spawn(async move {
                let result = this.ensure_server(&scope, &name).await;
                (name, result)
            });
        }
        let mut failures = Vec::new();
        while let Some(joined) = pending.join_next().await {
            match joined {
                Ok((_, Ok(_))) => {}
                Ok((name, Err(e))) => failures.push((name, e)),
                Err(e) => failures.push(("<join>".to_string(), e.into())),
            }
        }
        failures
    }

    /// Connect `name` for `scope` if it isn't cached yet — a double-checked
    /// critical section keyed by `(scope key, server)`.
    pub(super) async fn ensure_server(
        &self,
        scope: &McpScope,
        name: &str,
    ) -> Result<Arc<ScopeServer>> {
        let cache_key = (scope.key.clone(), name.to_string());
        if let Some(server) = self
            .cache
            .lock()
            .expect("scope cache lock poisoned")
            .get(&cache_key)
        {
            return Ok(server.clone());
        }
        let guard = {
            let mut connecting = self
                .connecting
                .lock()
                .expect("scope connect-guard lock poisoned");
            connecting.entry(cache_key.clone()).or_default().clone()
        };
        let _permit = guard.lock().await;
        // Re-check under the guard — a concurrent first call may have won.
        let already = self
            .cache
            .lock()
            .expect("scope cache lock poisoned")
            .get(&cache_key)
            .cloned();
        if let Some(server) = already {
            return Ok(server);
        }
        // Read before the retirement check: a retirement landing after this
        // read also bumps the generation, so the connect cannot cache.
        let generation = self.generation(&scope.key, name);
        if self.retired(&scope.key, name) {
            bail!("MCP server `{name}` was removed");
        }
        let usable = usable_servers(&scope.servers).0.contains(&name);
        let Some(cfg) = scope.servers.get(name).filter(|_| usable) else {
            bail!("scope has no MCP server named `{name}`");
        };
        // An OAuth server with no stored credential for this scope fails
        // *before* the connect — attempting it would only produce a 401, and
        // the clean auth-required error is what the embedder keys its
        // authorization flow off.
        if cfg.oauth.is_some() {
            let stored = match &scope.token_store {
                None => None,
                Some(store) => store
                    .load(name)
                    .with_context(|| format!("loading the stored credential for `{name}`"))?,
            };
            if stored.is_none() {
                bail!(auth_required_message(name));
            }
        }
        let (client, defs) = tokio::time::timeout(
            CONNECT_TIMEOUT,
            super::super::connect_impl::connect_client(
                name,
                cfg,
                &self.secret_env,
                &self.http,
                scope.token_store.clone(),
            ),
        )
        .await
        .map_err(|_| anyhow::anyhow!("connecting MCP server `{name}` timed out"))??;
        let tools: Vec<Arc<dyn Tool>> = defs
            .into_iter()
            .map(|def| {
                Arc::new(McpTool::new(client.clone(), name, def, &cfg.capabilities))
                    as Arc<dyn Tool>
            })
            .collect();
        let server = Arc::new(ScopeServer {
            tools,
            _client: client,
        });
        if !self.cache_if_current(cache_key, generation, server.clone()) {
            bail!(
                "MCP scope `{}` was evicted while `{name}` was connecting",
                scope.key
            );
        }
        tracing::info!(
            "MCP server `{name}`: connected for scope `{}`, {} tool(s)",
            scope.key,
            server.tools.len()
        );
        Ok(server)
    }

    /// Remove `server` from scope `key` for good (a head's live remove):
    /// drop its connection and refuse every later lazy connect, so a call
    /// still holding a scope read before the removal can never reconnect it
    /// — nor leave a stdio child running in the cache. A connect already
    /// under way fails to cache (the eviction bumps its generation) and its
    /// client, the child with it, is dropped. Only an explicit
    /// [`Self::connect`] of a scope that lists `server` again lifts it.
    pub fn retire_server(&self, key: &str, server: &str) {
        // Marked before the eviction bumps the generation — see
        // `ensure_server`'s read order.
        self.generations
            .lock()
            .expect("scope generation lock poisoned")
            .entry(key.to_string())
            .or_default()
            .retired
            .insert(server.to_string());
        self.evict_server(key, server);
    }

    /// Lift `server`'s retirement in scope `key`; `true` if it was retired.
    pub(super) fn unretire(&self, key: &str, server: &str) -> bool {
        self.generations
            .lock()
            .expect("scope generation lock poisoned")
            .get_mut(key)
            .is_some_and(|g| g.retired.remove(server))
    }

    fn retired(&self, key: &str, server: &str) -> bool {
        self.generations
            .lock()
            .expect("scope generation lock poisoned")
            .get(key)
            .is_some_and(|g| g.retired.contains(server))
    }

    /// `(scope, server)` eviction counts for `server` in scope `key`.
    fn generation(&self, key: &str, server: &str) -> (u64, u64) {
        self.generations
            .lock()
            .expect("scope generation lock poisoned")
            .get(key)
            .map(|g| (g.scope, g.servers.get(server).copied().unwrap_or_default()))
            .unwrap_or_default()
    }

    /// Cache `server` unless its scope or the server itself was evicted
    /// since `generation` was read; same lock order as the evictions (cache,
    /// then generations).
    fn cache_if_current(
        &self,
        cache_key: (String, String),
        generation: (u64, u64),
        server: Arc<ScopeServer>,
    ) -> bool {
        let mut cache = self.cache.lock().expect("scope cache lock poisoned");
        if self.generation(&cache_key.0, &cache_key.1) != generation {
            return false;
        }
        cache.insert(cache_key, server);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dead_server() -> Arc<ScopeServer> {
        Arc::new(ScopeServer {
            tools: Vec::new(),
            _client: super::super::super::tool::dead_client(),
        })
    }

    /// A connect that began before `evict_scope` never re-inserts the
    /// evicted user's connection.
    #[tokio::test]
    async fn a_connect_begun_before_an_eviction_is_not_cached() {
        let scopes = McpScopes::new(Arc::new(|_| None), crate::test_http_client(), Vec::new());
        let key = ("user-a".to_string(), "kb".to_string());
        let before = scopes.generation("user-a", "kb");
        scopes.evict_scope("user-a");
        assert!(!scopes.cache_if_current(key.clone(), before, dead_server()));
        assert!(scopes.cache.lock().unwrap().is_empty());
        let now = scopes.generation("user-a", "kb");
        assert!(scopes.cache_if_current(key, now, dead_server()));
        // Another scope's eviction leaves this one's generation alone.
        scopes.evict_scope("user-b");
        assert_eq!(scopes.generation("user-a", "kb"), now);
    }

    /// A removed server is never reconnected by a caller still holding a
    /// scope that lists it: a lazy connect is refused before any spawn, one
    /// already under way cannot cache, and only an explicit re-add's
    /// `connect` lifts it (a failed one leaves it removed).
    #[tokio::test]
    async fn a_retired_server_is_never_reconnected_lazily() {
        let scopes = McpScopes::new(Arc::new(|_| None), crate::test_http_client(), Vec::new());
        let cfg: super::super::McpServerConfig = serde_json::from_value(
            serde_json::json!({ "command": "definitely-not-a-real-binary-xyz" }),
        )
        .unwrap();
        let stale = McpScope {
            key: "k".into(),
            servers: std::collections::HashMap::from([("srv".to_string(), cfg)]),
            token_store: None,
        };
        let in_flight = scopes.generation("k", "srv");
        scopes.retire_server("k", "srv");
        let refused = scopes.ensure_server(&stale, "srv").await.err().unwrap();
        assert!(refused.to_string().contains("was removed"), "{refused:#}");
        let key = ("k".to_string(), "srv".to_string());
        assert!(!scopes.cache_if_current(key, in_flight, dead_server()));
        assert!(scopes.cache.lock().unwrap().is_empty());

        // A re-add connects for real (here: fails to spawn) ...
        let failed = scopes.connect(&stale, "srv").await.unwrap_err();
        assert!(!failed.to_string().contains("was removed"), "{failed:#}");
        // ... and, having failed, leaves it removed.
        let refused = scopes.ensure_server(&stale, "srv").await.err().unwrap();
        assert!(refused.to_string().contains("was removed"), "{refused:#}");
        // Another scope's same-named server is untouched.
        let other = McpScope {
            key: "other".into(),
            ..stale.clone()
        };
        let err = scopes.ensure_server(&other, "srv").await.err().unwrap();
        assert!(!err.to_string().contains("was removed"), "{err:#}");
    }

    /// One server's eviction drops only its own connection and fails only
    /// its own in-flight connect.
    #[tokio::test]
    async fn a_server_eviction_leaves_the_scopes_other_servers() {
        let scopes = McpScopes::new(Arc::new(|_| None), crate::test_http_client(), Vec::new());
        let key = |s: &str| ("user-a".to_string(), s.to_string());
        let (kb, gh) = (
            scopes.generation("user-a", "kb"),
            scopes.generation("user-a", "gh"),
        );
        assert!(scopes.cache_if_current(key("kb"), kb, dead_server()));
        scopes.evict_server("user-a", "gh");
        assert!(!scopes.cache_if_current(key("gh"), gh, dead_server()));
        assert_eq!(scopes.generation("user-a", "kb"), kb);
        scopes.evict_server("user-a", "kb");
        assert!(scopes.cache.lock().unwrap().is_empty());
    }
}
