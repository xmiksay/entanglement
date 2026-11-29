//! Per-user provider context: catalog + API keys (#522, ADR-0147; moved here
//! from the runtime by ADR-0181/ADR-0184, #687).
//!
//! Single-user mode's provider resolution (`skutter`'s `main.rs`) is
//! deliberately process-global: one [`Catalog`], one managed `.env` key file
//! loaded into `std::env` at startup. A multi-user embedder instead gives each
//! [`UserId`] its own catalog overlay + API keys via a [`UserProviderStore`]
//! it implements over its own storage, and wires
//! [`build_user_model_resolver`]'s output onto its engine's `model_resolver`
//! seam in place of the process-global one. Keys never touch `std::env` —
//! they are read straight out of the store and handed to
//! [`crate::resolve_model`]. The runtime crate carries none of this (ADR-0181): the
//! embedder maps its sessions to users itself and hands the finished
//! [`ModelResolver`] in.
//!
//! Rate limits need no per-user plumbing: [`HttpClient`] keys its limiter by
//! `(base_url, sha256(api_key))`, so two users with distinct keys on the same
//! provider get separate limits, and two users sharing one key share that
//! key's limits — which is what the provider enforces.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use crate::catalog::{Catalog, ProviderEntry};
use crate::client::HttpClient;
use crate::llm::{ModelResolver, ResolvedModel, UserId};

/// One user's provider surface: their own [`Catalog`] (same shape as the
/// process-global `providers.yml`, #118 — providers, models, their
/// `limits`) and their own API keys, keyed by the catalog entry's
/// `key_env` name purely as a stable per-provider label (the value is never
/// read from or written to an actual environment variable in multi-user
/// mode).
#[derive(Clone)]
pub struct UserProviderContext {
    pub catalog: Catalog,
    keys: HashMap<String, String>,
}

impl UserProviderContext {
    pub fn new(catalog: Catalog) -> Self {
        Self {
            catalog,
            keys: HashMap::new(),
        }
    }

    /// Register this user's API key for the provider whose catalog entry
    /// declares `key_env` (e.g. `"ZAI_API_KEY"`) — the same label the
    /// single-user `.env` file would use for that provider, reused here only
    /// as a lookup key, never as an actual env var name.
    pub fn with_key(mut self, key_env: impl Into<String>, key: impl Into<String>) -> Self {
        self.keys.insert(key_env.into(), key.into());
        self
    }

    fn key_for(&self, entry: &ProviderEntry) -> Option<&str> {
        entry
            .key_env
            .as_deref()
            .and_then(|k| self.keys.get(k))
            .map(String::as_str)
    }
}

/// Looks up a user's [`UserProviderContext`] — the seam a multi-user embedder
/// implements over its own per-tenant storage (a DB row, a config file, a
/// secrets manager). Called on every model resolution (session start, agent
/// pin rebind, a live model switch), so an implementation backed by I/O
/// should cache.
pub trait UserProviderStore: Send + Sync {
    fn context(&self, user: &UserId) -> Option<UserProviderContext>;
}

/// An in-memory [`UserProviderStore`] — good for tests and small
/// deployments. An embedder with its own per-user database should implement
/// [`UserProviderStore`] directly against it instead of mirroring every
/// user's catalog/keys into this map.
#[derive(Clone, Default)]
pub struct InMemoryUserProviderStore {
    users: Arc<RwLock<HashMap<UserId, UserProviderContext>>>,
}

impl InMemoryUserProviderStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, user: UserId, ctx: UserProviderContext) {
        self.users
            .write()
            .expect("user provider store lock poisoned")
            .insert(user, ctx);
    }
}

impl UserProviderStore for InMemoryUserProviderStore {
    fn context(&self, user: &UserId) -> Option<UserProviderContext> {
        self.users
            .read()
            .expect("user provider store lock poisoned")
            .get(user)
            .cloned()
    }
}

/// Build the [`ModelResolver`] a multi-user engine wires in place of the
/// single-user process-global one: every call looks the resolving session's
/// [`UserId`] up in `store` and resolves against *that user's own* catalog +
/// key. A session with no user (`None` — a single-user-mode session sharing a
/// multi-user engine) or a user absent from `store` is a hard `Err`,
/// surfaced to the head exactly like an unknown provider.
pub fn build_user_model_resolver(
    store: Arc<dyn UserProviderStore>,
    http_client: HttpClient,
) -> ModelResolver {
    Arc::new(move |user, provider, model| {
        let user =
            user.ok_or_else(|| "multi-user model resolution requires a session user".to_string())?;
        let ctx = store
            .context(user)
            .ok_or_else(|| format!("no provider context configured for user `{user}`"))?;
        resolve_for_user(&ctx, &http_client, provider, model)
    })
}

fn resolve_for_user(
    ctx: &UserProviderContext,
    http_client: &HttpClient,
    provider: &str,
    model: &str,
) -> Result<ResolvedModel, String> {
    let entry = ctx
        .catalog
        .provider(provider)
        .ok_or_else(|| format!("unknown provider `{provider}` for this user"))?;
    crate::resolve_model(entry, model, ctx.key_for(entry), http_client).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        catalog::{ModelEntry, Wire},
        client::test_http_client,
    };

    fn zai_catalog(rpm: Option<u32>) -> Catalog {
        let limits = crate::RateLimits {
            rpm,
            ..crate::RateLimits::default()
        };
        Catalog {
            providers: vec![ProviderEntry {
                name: "zai".into(),
                wire: Wire::Openai,
                base_url: None,
                key_env: Some("ZAI_API_KEY".into()),
                limits,
                prompt_cache_key: Some(false),
                thinking_control: None,
                default_model: "glm-5.2".into(),
                models: vec![ModelEntry {
                    id: "glm-5.2".into(),
                    display_name: None,
                    context_window: Some(128_000),
                    supports_thinking: Some(false),
                    supports_vision: Some(false),
                    supports_temperature: Some(true),
                    default_temperature: None,
                    max_output_tokens: None,
                    thinking_budget_tokens: None,
                    thinking_style: None,
                    thinking_format: None,
                    replay_thinking: None,
                    default_reasoning_effort: None,
                    effort_tiers: None,
                    thinking_required: Some(false),
                    pricing: None,
                    limits: crate::RateLimits::default(),
                }],
            }],
        }
    }

    #[test]
    fn resolver_errors_without_a_user() {
        let store: Arc<dyn UserProviderStore> = Arc::new(InMemoryUserProviderStore::new());
        let resolver = build_user_model_resolver(store, test_http_client());
        let err = resolver(None, "zai", "glm-5.2").err().unwrap();
        assert!(err.contains("session user"));
    }

    #[test]
    fn resolver_errors_for_an_unregistered_user() {
        let store: Arc<dyn UserProviderStore> = Arc::new(InMemoryUserProviderStore::new());
        let resolver = build_user_model_resolver(store, test_http_client());
        let user = UserId::new("alice");
        let err = resolver(Some(&user), "zai", "glm-5.2").err().unwrap();
        assert!(err.contains("alice"));
    }

    #[test]
    fn resolver_resolves_against_the_users_own_catalog_and_key() {
        let store = InMemoryUserProviderStore::new();
        let alice = UserId::new("alice");
        store.set(
            alice.clone(),
            UserProviderContext::new(zai_catalog(Some(7))).with_key("ZAI_API_KEY", "alice-key"),
        );
        let store: Arc<dyn UserProviderStore> = Arc::new(store);
        let resolver = build_user_model_resolver(store, test_http_client());
        let resolved = resolver(Some(&alice), "zai", "glm-5.2").expect("resolves");
        assert_eq!(resolved.provider, "zai");
        assert_eq!(resolved.model, "glm-5.2");
        assert_eq!(resolved.context_window, Some(128_000));
    }

    #[test]
    fn two_users_resolve_independently_even_with_the_same_provider_name() {
        let store = InMemoryUserProviderStore::new();
        let alice = UserId::new("alice");
        let bob = UserId::new("bob");
        store.set(
            alice.clone(),
            UserProviderContext::new(zai_catalog(Some(5))).with_key("ZAI_API_KEY", "alice-key"),
        );
        // Bob has no `zai` in his catalog at all — a distinct provider surface.
        store.set(
            bob.clone(),
            UserProviderContext::new(Catalog { providers: vec![] }),
        );
        let store: Arc<dyn UserProviderStore> = Arc::new(store);
        let resolver = build_user_model_resolver(store, test_http_client());

        assert!(resolver(Some(&alice), "zai", "glm-5.2").is_ok());
        let err = resolver(Some(&bob), "zai", "glm-5.2").err().unwrap();
        assert!(err.contains("unknown provider"));
    }

    #[test]
    fn two_users_sharing_one_literal_key_both_resolve() {
        // Two users configured with the *same* literal key on the same
        // provider both resolve; they share that key's endpoint limiter.
        let store = InMemoryUserProviderStore::new();
        let alice = UserId::new("alice");
        let bob = UserId::new("bob");
        store.set(
            alice.clone(),
            UserProviderContext::new(zai_catalog(Some(5))).with_key("ZAI_API_KEY", "shared-key"),
        );
        store.set(
            bob.clone(),
            UserProviderContext::new(zai_catalog(Some(2))).with_key("ZAI_API_KEY", "shared-key"),
        );
        let store: Arc<dyn UserProviderStore> = Arc::new(store);
        let resolver = build_user_model_resolver(store, test_http_client());

        assert!(resolver(Some(&alice), "zai", "glm-5.2").is_ok());
        assert!(resolver(Some(&bob), "zai", "glm-5.2").is_ok());
    }
}
