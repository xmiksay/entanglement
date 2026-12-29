//! Token endpoint operations and the refreshing token source (ADR-0153).
//!
//! Covers the three token-endpoint interactions the flow needs — exchanging an
//! authorization code, refreshing an expired access token, and RFC 7009
//! revocation — plus [`StoredTokenSource`], the [`AccessTokenSource`] the HTTP
//! transport consults on every request.
//!
//! **Never log a token value.** Errors here quote the endpoint and the OAuth
//! `error`/`error_description` fields, never the credential itself.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;

use crate::secret::redact_url;

use super::{AccessTokenSource, StoredAuth, TokenSet, TokenStore};

/// Refresh this many seconds before the recorded expiry, so a token doesn't
/// expire in flight between our check and the server's.
const EXPIRY_SKEW_SECS: u64 = 60;

/// The token endpoint's success response (RFC 6749 §5.1).
#[derive(Debug, Deserialize)]
pub(crate) struct TokenResponse {
    access_token: SecretString,
    #[serde(default)]
    token_type: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    refresh_token: Option<SecretString>,
    #[serde(default)]
    scope: Option<String>,
}

impl TokenResponse {
    /// Fold into a [`TokenSet`], carrying `previous`'s refresh token when the
    /// response omits one — a server that does not rotate refresh tokens simply
    /// leaves the field out, and dropping it would strand the grant.
    pub(crate) fn into_token_set(self, previous: Option<&TokenSet>) -> TokenSet {
        TokenSet {
            access_token: self.access_token,
            refresh_token: self
                .refresh_token
                .or_else(|| previous.and_then(|p| p.refresh_token.clone())),
            token_type: self.token_type.unwrap_or_else(|| "Bearer".to_string()),
            expires_at: self.expires_in.map(|s| now_secs().saturating_add(s)),
            scope: self
                .scope
                .or_else(|| previous.and_then(|p| p.scope.clone())),
        }
    }
}

/// Seconds since the Unix epoch.
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Exchange an authorization code for tokens (RFC 6749 §4.1.3 + PKCE §4.5).
pub async fn exchange_code(
    http: &reqwest::Client,
    token_endpoint: &str,
    client: &super::ClientRegistration,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
    resource: Option<&str>,
) -> Result<TokenSet> {
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", client.client_id.as_str()),
        ("code_verifier", code_verifier),
    ];
    if let Some(r) = resource {
        form.push(("resource", r));
    }
    post_token(
        http,
        token_endpoint,
        client.client_secret.as_ref(),
        &form,
        None,
    )
    .await
}

/// Refresh an access token (RFC 6749 §6).
pub async fn refresh_token(
    http: &reqwest::Client,
    token_endpoint: &str,
    client_id: &str,
    client_secret: Option<&SecretString>,
    previous: &TokenSet,
    resource: Option<&str>,
) -> Result<TokenSet> {
    let Some(refresh) = previous.refresh_token.as_ref().map(|s| s.expose_secret()) else {
        bail!("stored token has no refresh token — re-authorization is required");
    };
    let mut form = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh),
        ("client_id", client_id),
    ];
    if let Some(r) = resource {
        form.push(("resource", r));
    }
    post_token(http, token_endpoint, client_secret, &form, Some(previous)).await
}

/// Refresh `server`'s token inside the store's cross-process exclusive
/// section (#631): only one process at a time may exchange a given refresh
/// token, and a process that loses the race to acquire the section finds the
/// winner's freshly-refreshed token already on disk (re-checked with
/// `EXPIRY_SKEW_SECS` headroom, same as the fast path) and returns it without
/// spending its own exchange.
///
/// Runs on a blocking-pool thread: acquiring the cross-process file lock can
/// block for as long as another process's own exchange takes, and the
/// critical section needs its own tiny nested runtime to make that exchange
/// call, since the lock's synchronous closure can't hold a guard across an
/// `.await`.
pub(crate) async fn refresh_locked(
    server: String,
    store: Arc<dyn TokenStore>,
    http: reqwest::Client,
    force_refresh: bool,
) -> Result<SecretString> {
    tokio::task::spawn_blocking(move || {
        // `key` (not `server`) backs the `&str` argument: `server` itself is
        // moved into the boxed closure below (for its error message), and a
        // reference into a value moved out from under it would not borrow-check.
        let key = server.clone();
        let updated = store.with_exclusive(
            &key,
            Box::new(move |current| {
                let Some(current) = current else {
                    bail!(
                        "no stored token for MCP server `{server}` — run `/mcp connect {server}`"
                    );
                };
                if !force_refresh && !current.tokens.is_expired(EXPIRY_SKEW_SECS) {
                    // Already fresh: either it never expired, or another
                    // process already won the race and refreshed it — either
                    // way there is nothing to exchange.
                    return Ok(current);
                }
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .context("building the refresh runtime")?;
                let refreshed = rt.block_on(refresh_token(
                    &http,
                    &current.token_endpoint,
                    &current.client_id,
                    current.client_secret.as_ref(),
                    &current.tokens,
                    current.resource.as_deref(),
                ))?;
                Ok(StoredAuth {
                    tokens: refreshed,
                    ..current
                })
            }),
        )?;
        Ok(updated.tokens.access_token)
    })
    .await
    .context("refresh task panicked")?
}

/// Best-effort RFC 7009 revocation. A server that rejects the request still
/// leaves the caller free to drop the token locally — the caller decides.
pub async fn revoke(
    http: &reqwest::Client,
    revocation_endpoint: &str,
    client_id: &str,
    client_secret: Option<&SecretString>,
    token: &str,
    token_type_hint: &str,
) -> Result<()> {
    let form = vec![
        ("token", token),
        ("token_type_hint", token_type_hint),
        ("client_id", client_id),
    ];
    let mut req = http.post(revocation_endpoint).form(&form);
    if let Some(secret) = client_secret {
        req = req.basic_auth(client_id, Some(secret.expose_secret()));
    }
    let resp = req
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("POST {}", redact_url(revocation_endpoint)))?;
    if !resp.status().is_success() {
        bail!("revocation endpoint returned HTTP {}", resp.status());
    }
    Ok(())
}

/// `POST` a form to the token endpoint and parse the result, mapping an OAuth
/// error body to a readable message.
async fn post_token(
    http: &reqwest::Client,
    token_endpoint: &str,
    client_secret: Option<&SecretString>,
    form: &[(&str, &str)],
    previous: Option<&TokenSet>,
) -> Result<TokenSet> {
    let mut req = http.post(token_endpoint).form(form);
    if let Some(secret) = client_secret {
        // A confidential client authenticates with HTTP Basic (RFC 6749 §2.3.1).
        let client_id = form
            .iter()
            .find(|(k, _)| *k == "client_id")
            .map(|(_, v)| *v)
            .unwrap_or_default();
        req = req.basic_auth(client_id, Some(secret.expose_secret()));
    }
    let resp = req
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("POST {}", redact_url(token_endpoint)))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!(
            "token endpoint returned HTTP {status}: {}",
            oauth_error(&body)
        );
    }
    let parsed: TokenResponse = serde_json::from_str(&body).with_context(|| {
        format!(
            "parsing the token response from {}",
            redact_url(token_endpoint)
        )
    })?;
    Ok(parsed.into_token_set(previous))
}

/// The standard OAuth error-body shape (RFC 6749 §5.2), shared by
/// [`oauth_error`] and [`oauth_error_code`].
#[derive(Deserialize)]
struct ErrorBody {
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

/// Render an OAuth error body (RFC 6749 §5.2) as `error: description`, falling
/// back to the raw body when it isn't the standard shape. Token values never
/// appear in an error body, so this is safe to surface.
pub(crate) fn oauth_error(body: &str) -> String {
    match serde_json::from_str::<ErrorBody>(body) {
        Ok(e) => match e.error_description {
            Some(d) => format!("{}: {d}", e.error),
            None => e.error,
        },
        Err(_) => body.chars().take(200).collect(),
    }
}

/// The bare `error` field of an OAuth error body, or `None` when the body
/// doesn't parse as that shape at all. This is what lets the RFC 8628
/// device-poll loop (#631) distinguish the soft `authorization_pending`/
/// `slow_down` codes (keep polling) from every other error (terminal) without
/// re-deriving OAuth-error-body parsing.
pub(crate) fn oauth_error_code(body: &str) -> Option<String> {
    serde_json::from_str::<ErrorBody>(body)
        .ok()
        .map(|e| e.error)
}

/// The [`AccessTokenSource`] the HTTP transport uses: reads the persisted token
/// for one server and refreshes it when expired (or when the transport forces a
/// refresh after a `401`).
///
/// Refreshes are serialized per source by an async mutex so two concurrent MCP
/// requests in *this* process can't both spend a single-use rotating refresh
/// token without even reaching the store — that would mean redundant
/// `spawn_blocking` + nested-runtime hops for what's already guaranteed
/// in-process. Across *processes*, the exchange itself (not just the write) is
/// now serialized too, through [`TokenStore::with_exclusive`]: a loser that
/// acquires the store's cross-process section second sees the winner's
/// already-refreshed token and returns it instead of spending its own exchange
/// (#631, closing the race this doc used to accept for v1).
pub struct StoredTokenSource {
    server: String,
    store: Arc<dyn TokenStore>,
    // A build failure is kept, not raised, so `new` stays infallible and the
    // error surfaces at the refresh that actually needs the client.
    http: Result<reqwest::Client, String>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl StoredTokenSource {
    /// Everything but the server name is read back out of the store on each
    /// call, so a token another process refreshed (or a re-`connect` that
    /// re-registered the client) is picked up without rebuilding the source.
    ///
    /// The HTTP client is built here rather than passed in: the runtime supplies
    /// policy (which store, which server) and this crate owns every network
    /// detail, so the head never has to name `reqwest` (ADR-0153).
    pub fn new(server: impl Into<String>, store: Arc<dyn TokenStore>) -> Self {
        Self {
            server: server.into(),
            store,
            http: super::http_client().map_err(|e| format!("{e:#}")),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }
}

#[async_trait]
impl AccessTokenSource for StoredTokenSource {
    async fn access_token(&self, force_refresh: bool) -> Result<SecretString> {
        let _guard = self.refresh_lock.lock().await;
        let current = self
            .store
            .load(&self.server)
            .with_context(|| format!("reading the stored token for `{}`", self.server))?;
        let Some(current) = current else {
            bail!(
                "no stored token for MCP server `{}` — run `/mcp connect {}`",
                self.server,
                self.server
            );
        };
        if !force_refresh && !current.tokens.is_expired(EXPIRY_SKEW_SECS) {
            return Ok(current.tokens.access_token);
        }
        let http = self.http.clone().map_err(anyhow::Error::msg)?;
        refresh_locked(self.server.clone(), self.store.clone(), http, force_refresh)
            .await
            .with_context(|| format!("refreshing the token for `{}`", self.server))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_without_refresh_token_keeps_the_previous_one() {
        let previous = TokenSet {
            access_token: "old".into(),
            refresh_token: Some("keep-me".into()),
            token_type: "Bearer".into(),
            expires_at: Some(0),
            scope: Some("read".into()),
        };
        let resp = TokenResponse {
            access_token: "new".into(),
            token_type: None,
            expires_in: Some(3600),
            refresh_token: None,
            scope: None,
        };
        let got = resp.into_token_set(Some(&previous));
        assert_eq!(got.access_token.expose_secret(), "new");
        assert_eq!(
            got.refresh_token.as_ref().map(|s| s.expose_secret()),
            Some("keep-me")
        );
        assert_eq!(got.scope.as_deref(), Some("read"));
        // Defaults to Bearer when the server omits the type.
        assert_eq!(got.token_type, "Bearer");
        assert!(got.expires_at.unwrap() > now_secs());
    }

    #[test]
    fn rotated_refresh_token_replaces_the_previous_one() {
        let previous = TokenSet {
            access_token: "old".into(),
            refresh_token: Some("old-refresh".into()),
            token_type: "Bearer".into(),
            expires_at: None,
            scope: None,
        };
        let resp = TokenResponse {
            access_token: "new".into(),
            token_type: Some("Bearer".into()),
            expires_in: None,
            refresh_token: Some("new-refresh".into()),
            scope: None,
        };
        let got = resp.into_token_set(Some(&previous));
        assert_eq!(
            got.refresh_token.as_ref().map(|s| s.expose_secret()),
            Some("new-refresh")
        );
        // No `expires_in` → no recorded expiry → never treated as expired.
        assert!(got.expires_at.is_none());
        assert!(!got.is_expired(60));
    }

    #[test]
    fn oauth_error_renders_the_standard_shape() {
        assert_eq!(
            oauth_error(r#"{"error":"invalid_grant","error_description":"expired"}"#),
            "invalid_grant: expired"
        );
        assert_eq!(
            oauth_error(r#"{"error":"invalid_client"}"#),
            "invalid_client"
        );
        // Non-standard bodies fall back to a bounded excerpt.
        assert_eq!(oauth_error("<html>boom</html>"), "<html>boom</html>");
    }

    #[test]
    fn oauth_error_code_extracts_the_bare_error_field() {
        assert_eq!(
            oauth_error_code(r#"{"error":"authorization_pending"}"#).as_deref(),
            Some("authorization_pending")
        );
        assert_eq!(
            oauth_error_code(r#"{"error":"slow_down","error_description":"chill"}"#).as_deref(),
            Some("slow_down")
        );
        // A non-standard body parses as neither `error` nor `None` silently —
        // it must be `None`, not an empty string or a panic.
        assert_eq!(oauth_error_code("<html>boom</html>"), None);
    }

    #[tokio::test]
    async fn refresh_without_a_refresh_token_is_a_clear_error() {
        let set = TokenSet {
            access_token: "a".into(),
            refresh_token: None,
            token_type: "Bearer".into(),
            expires_at: Some(0),
            scope: None,
        };
        let err = refresh_token(
            &crate::client::client_builder().build().unwrap(),
            "https://as.example/token",
            "cid",
            None,
            &set,
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("no refresh token"));
    }
}
