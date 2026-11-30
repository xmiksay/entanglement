//! The scope's connect side (ADR-0188): the guarded lazy connect and the
//! eviction generation that keeps a connect begun before
//! [`McpScopes::evict_scope`] from caching after it. Split out of
//! `scoped.rs` along the 400-line cap.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};

use super::super::McpTool;
use super::{auth_required_message, usable_servers, McpScope, McpScopes, ScopeServer};
use crate::tools::Tool;

/// Ceiling on a lazy connect (#556): a hung server must not park the
/// calling turn forever.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);

impl McpScopes {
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
        let generation = self.generation(&scope.key);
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

    fn generation(&self, key: &str) -> u64 {
        self.generations
            .lock()
            .expect("scope generation lock poisoned")
            .get(key)
            .copied()
            .unwrap_or_default()
    }

    /// Cache `server` unless its scope was evicted since `generation` was
    /// read; same lock order as `evict_scope` (cache, then generations).
    fn cache_if_current(
        &self,
        cache_key: (String, String),
        generation: u64,
        server: Arc<ScopeServer>,
    ) -> bool {
        let mut cache = self.cache.lock().expect("scope cache lock poisoned");
        if self.generation(&cache_key.0) != generation {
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
        let before = scopes.generation("user-a");
        scopes.evict_scope("user-a");
        assert!(!scopes.cache_if_current(key.clone(), before, dead_server()));
        assert!(scopes.cache.lock().unwrap().is_empty());
        let now = scopes.generation("user-a");
        assert!(scopes.cache_if_current(key, now, dead_server()));
        // Another scope's eviction leaves this one's generation alone.
        scopes.evict_scope("user-b");
        assert_eq!(scopes.generation("user-a"), now);
    }
}
