# Migration notes — 0.7 → 0.8: secrets (#996)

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
