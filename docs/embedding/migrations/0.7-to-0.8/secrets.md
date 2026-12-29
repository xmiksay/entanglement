# Migration notes — 0.7 → 0.8: secrets (#996, #997)

> Part of the [0.7 → 0.8 migration notes](../0.7-to-0.8.md) of the [embedding guide](../../../embedding.md).

## The OAuth client secret is a `SecretString` (#996)

A secret must never reach a log, a panic or an error message, so every field
carrying an MCP server's OAuth client secret is now a
`secrecy::SecretString` (re-exported as `entanglement_provider::SecretString`
/ `entanglement_core::SecretString`, with the `ExposeSecret` trait beside it).
Its `Debug` prints `[REDACTED]`; the plaintext is reachable only through
`.expose_secret()`.

- **Retyped fields** (`Option<String>` → `Option<SecretString>`):
  `OauthConfig.client_secret`, `ClientRegistration.client_secret`,
  `StoredAuth.client_secret`. A literal `Some("…".into())` still compiles
  (`SecretString: From<&str> + From<String>`); a read such as
  `cfg.client_secret.as_deref()` becomes
  `cfg.client_secret.as_ref().map(|s| s.expose_secret())`.
- **Retyped parameters:** `oauth::token::refresh_token` and
  `oauth::token::revoke` take `client_secret: Option<&SecretString>` (was
  `Option<&str>`).
- **Equality:** `OauthConfig` and `ClientRegistration` keep `PartialEq`, now a
  manual impl that compares the secret's value.
- **Serialization unchanged:** `OauthConfig`, `StoredAuth` and
  `PendingWebAuthorization` still serialize the secret in plaintext — they are
  the persistence shapes of the user's `config.yml`, the token store and the
  web flow's pending entry — so existing files and stored entries load and
  re-save byte-identically. Don't route these structs into a log via `serde`;
  `{:?}` is the safe way to print them.

## Tokens, MCP headers/env and `http_auth` values are `SecretString`s (#997)

The rest of the credentials the engine holds follow the client secret. Map
*keys* (header, variable, cookie names) stay `String` and visible in `{:?}`;
only the values are redacted.

- **Retyped fields:**
  - `TokenSet.access_token`: `String` → `SecretString`;
    `TokenSet.refresh_token`: `Option<String>` → `Option<SecretString>`.
    `TokenSet`'s `Debug` is now derived (still redacting).
  - `mcp::McpServerConfig.headers` / `.env` and the matching
    `mcp::Transport::{Http.headers, Stdio.env}`, plus `skutter`'s
    `McpServerSpec.headers` / `.env`: `HashMap<String, String>` →
    `HashMap<String, SecretString>`.
  - `http_auth::HttpAuthEntry.headers` / `.cookies`:
    `BTreeMap<String, String>` → `BTreeMap<String, SecretString>`.
    `ResolvedAuth` (the send-time, exposed form) keeps its `String`s but its
    `Debug` now prints header names only.
- **Retyped signatures:** `AccessTokenSource::access_token` returns
  `Result<SecretString>` (was `Result<String>`) — an embedder implementing
  it wraps its token with `.into()`; `McpHttpClient::connect{,_authenticated}`
  take `headers: &HashMap<String, SecretString>`.
- **Building one:** `"…".into()` / `String::into()` still works for each
  value (`HashMap::from([("Authorization".to_string(), "Bearer …".into())])`);
  reading one is `.expose_secret()` (bring `ExposeSecret` into scope).
- **Equality:** `McpServerConfig`, `McpServerSpec` and `HttpAuthEntry` keep
  `PartialEq` (and `HttpAuthEntry` `Eq`) as manual impls comparing values.
- **Serialization unchanged:** `TokenSet`, `McpServerConfig` and
  `McpServerSpec` still serialize the plaintext through
  `entanglement_provider::secret::serialize_exposed` (re-exported as
  `entanglement_core::secret`; it now takes any `SecretString`,
  `Option`, `HashMap` or `BTreeMap` of them), so the token store,
  `config.yml` and `McpAdd` frames load and re-save byte-identically. Use the
  same helper for your own persisted struct that holds one.
