//! OAuth 2.1 authentication for MCP servers (ADR-0153/0182/0187).
//!
//! The *mechanism* half of MCP OAuth: everything needed to turn a
//! bare endpoint URL into a bearer token, and to keep that token fresh. The
//! *policy* half — where the token file lives, which endpoints are
//! configured, who is allowed to start a flow, and how the browser gets
//! opened — stays with the consumer (`entanglement-runtime`, or an embedder),
//! which supplies a [`TokenStore`] implementation and drives [`flow`].
//!
//! The shape of one authorization:
//!
//! 1. [`discovery::discover`] resolves the authorization/token/registration
//!    endpoints from RFC 9728 + RFC 8414 metadata (or the user's overrides).
//! 2. [`dcr::register`] mints a `client_id` via RFC 7591 dynamic client
//!    registration when the config supplies none — the common case for remote
//!    MCP servers, which hand out no pre-issued client ids.
//! 3. [`flow::AuthFlow`] generates PKCE, binds a loopback redirect listener,
//!    and hands back the authorization URL for the caller to open — or, for a
//!    web embedder with its own callback endpoint, [`web::WebFlow`] prepares
//!    the same request against the embedder's redirect URI, binding nothing
//!    (#684).
//! 4. [`token::exchange_code`] trades the returned code for a [`TokenSet`],
//!    persisted as a [`StoredAuth`] together with the context needed to refresh
//!    it later without re-running discovery.
//! 5. [`token::StoredTokenSource`] serves that token to the consuming
//!    transport — the MCP HTTP client — refreshing on
//!    expiry or on a forced retry after a `401`.
//!
//! **Secrets never reach the log.** No token, refresh token, client secret, or
//! authorization code is ever `Debug`-printed or traced: the client secret
//! (#996) and the [`TokenSet`] tokens (#997) are [`SecretString`]s end to end,
//! exposed only for HTTP client authentication, the bearer header and the
//! persistence paths through [`crate::secret`].

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::secret;

pub mod dcr;
pub mod device;
pub mod discovery;
pub mod flow;
pub mod loopback;
pub mod pkce;
pub mod token;
pub mod user_store;
pub mod web;

pub use dcr::ClientRegistration;
pub use device::{DeviceFlow, PendingDeviceAuthorization};
pub use discovery::Endpoints;
pub use flow::{AuthFlow, AuthOutcome, PendingAuthorization};
pub use pkce::Pkce;
// Re-exported so an embedder can build an `OauthConfig` (or read a
// `StoredAuth`) without naming `secrecy` itself.
pub use secrecy::{ExposeSecret, SecretString};
pub use token::StoredTokenSource;
pub use user_store::{user_scoped, InMemoryUserTokenStore, UserTokenStore};
pub use web::{PendingWebAuthorization, WebFlow};

/// The optional `oauth:` block on an MCP server's config. Every field is an
/// *override* — with the block present but empty, discovery and dynamic client
/// registration resolve everything. Declared here (not in the runtime): it is
/// data the mechanism defines and the runtime merely parses.
///
/// `Debug` redacts [`client_secret`](Self::client_secret) and shows every URL
/// only by origin (#1004); `Serialize` writes the secret in plaintext on
/// purpose — it exists so skutter can persist the user's own `config.yml` (see
/// `secret::serialize_exposed`).
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OauthConfig {
    /// Skip discovery for the authorization endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_url: Option<String>,
    /// Skip discovery for the token endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_url: Option<String>,
    /// Skip discovery for the RFC 7591 registration endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_url: Option<String>,
    /// Skip discovery for the RFC 8628 device-authorization endpoint (device-code
    /// flow only — `/mcp connect <name> --device-code`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_authorization_url: Option<String>,
    /// A pre-issued client id. Absent ⇒ dynamic client registration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// A pre-issued client secret, for the rare confidential-client server.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "secret::serialize_exposed"
    )]
    pub client_secret: Option<SecretString>,
    /// Scopes to request. Empty ⇒ whatever the metadata advertises.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    /// Pin the loopback redirect port instead of taking an ephemeral one. Needed
    /// only by a server that requires a pre-registered static redirect URI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_port: Option<u16>,
}

// Hand-written only because `SecretString` has no `PartialEq`. Both sides are
// destructured without `..` so a new field is a compile error here instead of
// being silently left out of the comparison.
impl PartialEq for OauthConfig {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            authorization_url,
            token_url,
            registration_url,
            device_authorization_url,
            client_id,
            client_secret,
            scopes,
            redirect_port,
        } = self;
        let Self {
            authorization_url: o_authorization_url,
            token_url: o_token_url,
            registration_url: o_registration_url,
            device_authorization_url: o_device_authorization_url,
            client_id: o_client_id,
            client_secret: o_client_secret,
            scopes: o_scopes,
            redirect_port: o_redirect_port,
        } = other;
        authorization_url == o_authorization_url
            && token_url == o_token_url
            && registration_url == o_registration_url
            && device_authorization_url == o_device_authorization_url
            && client_id == o_client_id
            && secret::same(client_secret, o_client_secret)
            && scopes == o_scopes
            && redirect_port == o_redirect_port
    }
}

/// An optional URL shown only by origin (#1004).
fn shown(url: &Option<String>) -> Option<String> {
    url.as_deref().map(secret::redact_url)
}

impl std::fmt::Debug for OauthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OauthConfig")
            .field("authorization_url", &shown(&self.authorization_url))
            .field("token_url", &shown(&self.token_url))
            .field("registration_url", &shown(&self.registration_url))
            .field(
                "device_authorization_url",
                &shown(&self.device_authorization_url),
            )
            .field("client_id", &self.client_id)
            .field("client_secret", &self.client_secret)
            .field("scopes", &self.scopes)
            .field("redirect_port", &self.redirect_port)
            .finish()
    }
}

/// An OAuth credential set for one server.
///
/// Both tokens are [`SecretString`]s (#997), so the derived `Debug` redacts
/// them — a token set is routinely carried inside error contexts and structs
/// that *are* logged. `Serialize` writes them in plaintext on purpose: it is
/// the token store's on-disk shape.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenSet {
    #[serde(serialize_with = "secret::serialize_exposed")]
    pub access_token: SecretString,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "secret::serialize_exposed"
    )]
    pub refresh_token: Option<SecretString>,
    #[serde(default = "default_token_type")]
    pub token_type: String,
    /// Unix seconds at which the access token expires. `None` ⇒ the server gave
    /// no lifetime, so the token is used until it is rejected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

fn default_token_type() -> String {
    "Bearer".to_string()
}

impl TokenSet {
    /// Has the access token expired, allowing `skew` seconds of headroom? A
    /// token with no recorded expiry is never considered expired — the only
    /// signal for it is the server's own `401`.
    pub fn is_expired(&self, skew: u64) -> bool {
        match self.expires_at {
            Some(at) => token::now_secs().saturating_add(skew) >= at,
            None => false,
        }
    }
}

/// Everything persisted for one authenticated server: the credential plus the
/// context needed to refresh it. Storing the resolved endpoints and client id
/// alongside the token is what lets a *startup* connect skip discovery and
/// registration entirely — those run only during an explicit `/mcp connect`.
///
/// `Debug` prints no secret: the client secret and both tokens are
/// [`SecretString`]s, and the endpoints show only by origin (#1004).
#[derive(Clone, Serialize, Deserialize)]
pub struct StoredAuth {
    pub client_id: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "secret::serialize_exposed"
    )]
    pub client_secret: Option<SecretString>,
    pub token_endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revocation_endpoint: Option<String>,
    /// RFC 8707 resource indicator, echoed on refresh when the server used one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    pub tokens: TokenSet,
}

impl std::fmt::Debug for StoredAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredAuth")
            .field("client_id", &self.client_id)
            .field("client_secret", &self.client_secret)
            .field("token_endpoint", &secret::redact_url(&self.token_endpoint))
            .field("revocation_endpoint", &shown(&self.revocation_endpoint))
            .field("resource", &shown(&self.resource))
            .field("tokens", &self.tokens)
            .finish()
    }
}

/// Persistence for [`StoredAuth`], implemented by the runtime over a managed
/// file. Synchronous: the backing store is a small local file, and keeping the
/// trait sync spares every implementor an async-trait indirection.
pub trait TokenStore: Send + Sync {
    /// A name for this store that is stable across processes (a file
    /// path, a table and tenant), so a session policy's fingerprint can tell
    /// a swapped store apart without reading it. `None` (the default): the
    /// policy counts the store by its in-memory address instead.
    fn identity(&self) -> Option<String> {
        None
    }

    fn load(&self, server: &str) -> Result<Option<StoredAuth>>;
    fn save(&self, server: &str, auth: &StoredAuth) -> Result<()>;
    fn delete(&self, server: &str) -> Result<()>;

    /// Run `f` inside a single cross-process critical section scoped to
    /// `server`'s credential: `f` is handed whatever is currently stored (or
    /// `None`), and returns the [`StoredAuth`] to persist. This is what lets a
    /// token *refresh* — not just the eventual file write — be serialized across
    /// `skutter` processes: a loser that acquires the section second sees the
    /// winner's already-refreshed token via its `current` argument and can skip
    /// its own exchange entirely, closing the race ADR-0153 accepted for v1
    /// (#631).
    ///
    /// The default just chains `load` then `save` with no additional locking —
    /// correct for an embedder whose `TokenStore` isn't shared across processes.
    fn with_exclusive(
        &self,
        server: &str,
        f: Box<dyn FnOnce(Option<StoredAuth>) -> Result<StoredAuth> + '_>,
    ) -> Result<StoredAuth> {
        let current = self.load(server)?;
        let updated = f(current)?;
        self.save(server, &updated)?;
        Ok(updated)
    }
}

/// Supplies a bearer token to the HTTP transport, refreshing it as needed.
/// `force_refresh` is set when the transport retries after a `401`.
#[async_trait]
pub trait AccessTokenSource: Send + Sync {
    async fn access_token(&self, force_refresh: bool) -> Result<SecretString>;
}

/// The error a transport returns when a request needs authorization it doesn't
/// have. Distinct from a generic transport failure so the runtime can report
/// "needs auth" (and prompt for `/mcp connect`) instead of "server unreachable".
#[derive(Debug, thiserror::Error)]
#[error("MCP server `{server}` requires authorization")]
pub struct AuthRequired {
    pub server: String,
    /// The RFC 9728 `resource_metadata` pointer from the `WWW-Authenticate`
    /// challenge, when the server sent one — the discovery starting point.
    pub resource_metadata: Option<String>,
}

/// The HTTP client every auth operation uses. Built here — not handed in — so
/// the runtime drives OAuth without naming `reqwest` (ADR-0153). These are
/// short, infrequent requests to a handful of endpoints, so they want none of
/// the LLM client's pooling/retry machinery.
pub(crate) fn http_client() -> Result<reqwest::Client> {
    crate::client::client_builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .context("failed to build the OAuth HTTP client")
}

/// Send a request to an OAuth `endpoint`, which may embed a credential
/// (#1004): an error names it only by origin.
pub(crate) async fn send_post(
    req: reqwest::RequestBuilder,
    endpoint: &str,
) -> Result<reqwest::Response> {
    secret::send_redacted(req, &secret::redact_url(endpoint)).await
}

/// Report on a server's stored authorization, refreshing an expired token when
/// a refresh token is available.
///
/// This is `/mcp check`: it answers "would a request work right now?" without
/// opening a browser. A refresh that succeeds is persisted, so a `check` also
/// repairs a merely-stale token. Takes an `Arc` (rather than `&dyn TokenStore`)
/// because the refresh runs through [`token::refresh_locked`], which hands the
/// store off to a `spawn_blocking` task (#631).
pub async fn check(store: std::sync::Arc<dyn TokenStore>, server: &str) -> Result<AuthOutcome> {
    let Some(current) = store.load(server)? else {
        return Ok(AuthOutcome::NotAuthorized);
    };
    if !current.tokens.is_expired(0) {
        return Ok(AuthOutcome::AlreadyValid);
    }
    let http = http_client()?;
    token::refresh_locked(server.to_string(), store, http, false)
        .await
        .with_context(|| format!("refreshing the stored token for `{server}`"))?;
    Ok(AuthOutcome::Refreshed)
}

/// Drop a server's stored authorization, revoking it upstream first when the
/// authorization server advertised a revocation endpoint (RFC 7009).
///
/// Revocation is best-effort by design: if it fails, the local credential is
/// still deleted. Leaving a token on disk because the server was unreachable
/// would be the worse outcome.
pub async fn disconnect(store: &dyn TokenStore, server: &str) -> Result<AuthOutcome> {
    let Some(current) = store.load(server)? else {
        return Ok(AuthOutcome::NotAuthorized);
    };
    if let Some(endpoint) = current.revocation_endpoint.as_deref() {
        // Revoke the refresh token when present: revoking the grant root takes
        // the access token with it on a conforming server.
        let (token_value, hint) = match current.tokens.refresh_token.as_ref() {
            Some(rt) => (rt.expose_secret(), "refresh_token"),
            None => (current.tokens.access_token.expose_secret(), "access_token"),
        };
        let revoked = match http_client() {
            Ok(http) => {
                token::revoke(
                    &http,
                    endpoint,
                    &current.client_id,
                    current.client_secret.as_ref(),
                    token_value,
                    hint,
                )
                .await
            }
            Err(e) => Err(e),
        };
        if let Err(e) = revoked {
            tracing::warn!("could not revoke the token for MCP server `{server}`: {e:#}");
        }
    }
    store.delete(server)?;
    Ok(AuthOutcome::Disconnected)
}

/// Does this error chain carry an [`AuthRequired`]? The runtime uses this to
/// classify a failed connect as "needs auth" rather than a transport fault.
pub fn is_auth_required(err: &anyhow::Error) -> bool {
    err.chain().any(|e| e.is::<AuthRequired>())
}

/// The [`AuthRequired`] in an error chain, if any — carries the discovery hint.
pub fn auth_required_of(err: &anyhow::Error) -> Option<&AuthRequired> {
    err.chain().find_map(|e| e.downcast_ref::<AuthRequired>())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(expires_at: Option<u64>) -> TokenSet {
        TokenSet {
            access_token: "at".into(),
            refresh_token: Some("rt".into()),
            token_type: "Bearer".into(),
            expires_at,
            scope: None,
        }
    }

    #[test]
    fn expiry_honours_the_skew_and_the_absent_case() {
        let now = token::now_secs();
        // Already past → expired.
        assert!(token(Some(now.saturating_sub(1))).is_expired(0));
        // Inside the skew window → treated as expired so we refresh early.
        assert!(token(Some(now + 30)).is_expired(60));
        // Comfortably ahead → still valid.
        assert!(!token(Some(now + 3600)).is_expired(60));
        // No recorded lifetime → never proactively expired.
        assert!(!token(None).is_expired(60));
    }

    #[test]
    fn debug_impls_redact_every_secret() {
        let auth = StoredAuth {
            client_id: "public-id".into(),
            client_secret: Some("SECRET".into()),
            token_endpoint: "https://u:pw@as.example/token?k=tok3n".into(),
            revocation_endpoint: Some("https://as.example/revoke/tok3n".into()),
            resource: Some("https://mcp.example/srv/tok3n".into()),
            tokens: token(Some(1)),
        };
        let rendered = format!("{auth:?}");
        assert!(!rendered.contains("SECRET"));
        // #1004: endpoints by origin only.
        for leak in ["tok3n", "u:pw", "/token", "/revoke", "/srv"] {
            assert!(!rendered.contains(leak), "{leak} in {rendered}");
        }
        assert!(!rendered.contains("\"at\"") && !rendered.contains("\"rt\""));
        assert!(rendered.contains("[REDACTED]"));
        // Non-secret context stays visible for debugging.
        assert!(rendered.contains("public-id"));
        assert!(rendered.contains("as.example"));
    }

    #[test]
    fn token_set_debug_redacts_both_tokens() {
        let set = TokenSet {
            access_token: "ACCESS-997".into(),
            refresh_token: Some("REFRESH-997".into()),
            ..token(None)
        };
        for rendered in [format!("{set:?}"), format!("{set:#?}")] {
            assert!(!rendered.contains("ACCESS-997"), "{rendered}");
            assert!(!rendered.contains("REFRESH-997"), "{rendered}");
            assert!(rendered.contains("Bearer"), "{rendered}");
        }
    }

    #[test]
    fn auth_required_is_detected_through_a_context_chain() {
        let err = anyhow::Error::new(AuthRequired {
            server: "s".into(),
            resource_metadata: Some("https://ex/meta".into()),
        })
        .context("connecting")
        .context("startup");
        assert!(is_auth_required(&err));
        assert_eq!(
            auth_required_of(&err).unwrap().resource_metadata.as_deref(),
            Some("https://ex/meta")
        );

        let other = anyhow::anyhow!("connection refused").context("startup");
        assert!(!is_auth_required(&other));
        assert!(auth_required_of(&other).is_none());
    }

    #[test]
    fn token_set_deserializes_with_defaults() {
        let t: TokenSet = serde_json::from_str(r#"{"access_token":"a"}"#).unwrap();
        assert_eq!(t.token_type, "Bearer");
        assert!(t.refresh_token.is_none());
        assert!(t.expires_at.is_none());
    }

    #[test]
    fn oauth_config_debug_redacts_the_client_secret() {
        let cfg = OauthConfig {
            client_id: Some("public-id".into()),
            client_secret: Some("SECRET-996".into()),
            authorization_url: Some("https://u:pw@as.example/authorize/tok3n".into()),
            token_url: Some("https://as.example/token?k=tok3n".into()),
            ..OauthConfig::default()
        };
        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("SECRET-996"), "{rendered}");
        // #1004: URLs by origin only.
        for leak in ["tok3n", "u:pw", "/authorize", "/token"] {
            assert!(!rendered.contains(leak), "{leak} in {rendered}");
        }
        assert!(rendered.contains("https://as.example"), "{rendered}");
        assert!(rendered.contains("REDACTED"), "{rendered}");
        assert!(rendered.contains("public-id"), "{rendered}");
        // Pretty `{:#?}` takes a different formatter path — pin it too.
        assert!(!format!("{cfg:#?}").contains("SECRET-996"));
    }

    /// skutter rewrites the user's `config.yml` from the typed config on a live
    /// `/mcp add`/remove: a redacted (or dropped) secret on that path would
    /// silently destroy the user's credential.
    #[test]
    fn oauth_config_yaml_round_trip_keeps_the_client_secret() {
        let yaml = "client_id: cid\nclient_secret: s3cr3t\nscopes:\n- read\n";
        let cfg: OauthConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(
            cfg.client_secret.as_ref().map(|s| s.expose_secret()),
            Some("s3cr3t")
        );
        let written = serde_yaml::to_string(&cfg).unwrap();
        assert_eq!(written, yaml);
        let back: OauthConfig = serde_yaml::from_str(&written).unwrap();
        assert_eq!(back, cfg);
        // Absent stays absent rather than becoming an explicit `null`.
        let bare = OauthConfig::default();
        assert_eq!(serde_yaml::to_string(&bare).unwrap().trim(), "{}");
    }

    #[test]
    fn oauth_config_equality_compares_the_secret_value() {
        let with = |s: &str| OauthConfig {
            client_secret: Some(s.into()),
            ..OauthConfig::default()
        };
        assert_eq!(with("a"), with("a"));
        assert_ne!(with("a"), with("b"));
        assert_ne!(with("a"), OauthConfig::default());
    }

    /// The token store's on-disk shape predates `SecretString`: an existing
    /// file must load, and re-save byte-identically, so upgrading never
    /// invalidates a stored credential.
    #[test]
    fn stored_auth_on_disk_shape_is_unchanged() {
        let on_disk = r#"{"client_id":"cid","client_secret":"s3cr3t","token_endpoint":"https://as.example/token","tokens":{"access_token":"at","refresh_token":"rt","token_type":"Bearer","expires_at":1}}"#;
        let auth: StoredAuth = serde_json::from_str(on_disk).unwrap();
        assert_eq!(
            auth.client_secret.as_ref().map(|s| s.expose_secret()),
            Some("s3cr3t")
        );
        assert_eq!(serde_json::to_string(&auth).unwrap(), on_disk);

        let public = r#"{"client_id":"cid","token_endpoint":"https://as.example/token","tokens":{"access_token":"at","token_type":"Bearer"}}"#;
        let auth: StoredAuth = serde_json::from_str(public).unwrap();
        assert!(auth.client_secret.is_none());
        assert_eq!(serde_json::to_string(&auth).unwrap(), public);
    }

    #[test]
    fn oauth_config_rejects_unknown_keys() {
        assert!(serde_yaml::from_str::<OauthConfig>("client_id: abc").is_ok());
        assert!(serde_yaml::from_str::<OauthConfig>("clientid: abc").is_err());
    }

    /// A minimal in-memory [`TokenStore`] with no override of `with_exclusive`,
    /// so calling it exercises the trait's default chain-`load`-then-`save`
    /// path.
    struct FakeStore(std::sync::Mutex<std::collections::HashMap<String, StoredAuth>>);

    impl TokenStore for FakeStore {
        fn load(&self, server: &str) -> Result<Option<StoredAuth>> {
            Ok(self.0.lock().unwrap().get(server).cloned())
        }
        fn save(&self, server: &str, auth: &StoredAuth) -> Result<()> {
            self.0
                .lock()
                .unwrap()
                .insert(server.to_string(), auth.clone());
            Ok(())
        }
        fn delete(&self, server: &str) -> Result<()> {
            self.0.lock().unwrap().remove(server);
            Ok(())
        }
    }

    #[test]
    fn default_with_exclusive_loads_calls_f_and_persists_the_result() {
        let store = FakeStore(std::sync::Mutex::new(std::collections::HashMap::new()));
        // No stored credential yet — `f` must see `None`.
        let result = store
            .with_exclusive(
                "srv",
                Box::new(|current| {
                    assert!(current.is_none());
                    Ok(StoredAuth {
                        client_id: "cid".into(),
                        client_secret: None,
                        token_endpoint: "https://as.example/token".into(),
                        revocation_endpoint: None,
                        resource: None,
                        tokens: token(Some(1)),
                    })
                }),
            )
            .unwrap();
        assert_eq!(result.client_id, "cid");
        // The default impl persisted it via `save`.
        assert_eq!(store.load("srv").unwrap().unwrap().client_id, "cid");

        // A second call must see what the first one just persisted.
        let result2 = store
            .with_exclusive(
                "srv",
                Box::new(|current| {
                    let mut current = current.expect("must see the first call's write");
                    current.client_id = "cid-2".into();
                    Ok(current)
                }),
            )
            .unwrap();
        assert_eq!(result2.client_id, "cid-2");
        assert_eq!(store.load("srv").unwrap().unwrap().client_id, "cid-2");
    }
}
