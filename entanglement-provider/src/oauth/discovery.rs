//! OAuth metadata discovery for MCP servers (ADR-0153).
//!
//! Two RFCs chained together let a client authenticate against a server it was
//! given nothing but a URL for — which is what makes remote MCP servers usable
//! without hand-pasting endpoints into `config.yml`:
//!
//! 1. **RFC 9728** (protected-resource metadata) — the `401` challenge's
//!    `WWW-Authenticate: Bearer resource_metadata="…"` parameter points at a JSON
//!    document naming the server's authorization server(s). With no challenge to
//!    read, the well-known path is derived from the MCP URL itself.
//! 2. **RFC 8414** (authorization-server metadata) — that issuer's own document
//!    supplies the authorization/token/registration/revocation endpoints.
//!
//! Every step is overridable: a user who sets `authorization_url` + `token_url`
//! in the `oauth:` block short-circuits discovery entirely, which is the escape
//! hatch for a server that publishes no metadata.

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::secret::{redact_url, send_redacted, shown_origin, url_origin};

/// Endpoints resolved for one server — the union of what discovery found and
/// what the user's `oauth:` block overrode. `Debug` shows every URL only by
/// origin (#1004).
#[derive(Clone, PartialEq)]
pub struct Endpoints {
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub registration_endpoint: Option<String>,
    pub revocation_endpoint: Option<String>,
    /// RFC 8628 device-authorization endpoint, when the server supports the
    /// device-code grant (#631).
    pub device_authorization_endpoint: Option<String>,
    /// The `resource` identifier to pass as RFC 8707 `resource` on the
    /// authorization and token requests, when the resource metadata named one.
    pub resource: Option<String>,
    pub scopes_supported: Vec<String>,
}

impl std::fmt::Debug for Endpoints {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let shown = |u: &Option<String>| u.as_deref().map(redact_url);
        f.debug_struct("Endpoints")
            .field(
                "authorization_endpoint",
                &redact_url(&self.authorization_endpoint),
            )
            .field("token_endpoint", &redact_url(&self.token_endpoint))
            .field("registration_endpoint", &shown(&self.registration_endpoint))
            .field("revocation_endpoint", &shown(&self.revocation_endpoint))
            .field(
                "device_authorization_endpoint",
                &shown(&self.device_authorization_endpoint),
            )
            .field("resource", &shown(&self.resource))
            .field("scopes_supported", &self.scopes_supported)
            .finish()
    }
}

/// RFC 9728 protected-resource metadata (only the fields we act on).
#[derive(Debug, Deserialize)]
struct ProtectedResourceMetadata {
    #[serde(default)]
    resource: Option<String>,
    #[serde(default)]
    authorization_servers: Vec<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
}

/// RFC 8414 authorization-server metadata (only the fields we act on).
#[derive(Debug, Deserialize)]
struct AuthServerMetadata {
    authorization_endpoint: String,
    token_endpoint: String,
    #[serde(default)]
    registration_endpoint: Option<String>,
    #[serde(default)]
    revocation_endpoint: Option<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
    #[serde(default)]
    code_challenge_methods_supported: Vec<String>,
    #[serde(default)]
    device_authorization_endpoint: Option<String>,
}

/// Resolve every endpoint needed to authorize against `mcp_url`.
///
/// `resource_metadata_hint` is the `resource_metadata` parameter lifted from a
/// `401` challenge, when one was seen. Discovery is skipped entirely when the
/// caller already supplies both an authorization and a token endpoint.
pub async fn discover(
    http: &reqwest::Client,
    mcp_url: &str,
    resource_metadata_hint: Option<&str>,
    override_authorization: Option<&str>,
    override_token: Option<&str>,
    override_registration: Option<&str>,
    override_device_authorization: Option<&str>,
) -> Result<Endpoints> {
    // Fully-overridden: no network calls at all.
    if let (Some(auth), Some(token)) = (override_authorization, override_token) {
        return Ok(Endpoints {
            authorization_endpoint: auth.to_string(),
            token_endpoint: token.to_string(),
            registration_endpoint: override_registration.map(str::to_string),
            revocation_endpoint: None,
            resource: None,
            scopes_supported: Vec::new(),
            device_authorization_endpoint: override_device_authorization.map(str::to_string),
        });
    }

    let mcp = Base::parse(mcp_url);
    let resource_meta = fetch_resource_metadata(http, mcp.as_ref(), resource_metadata_hint).await;
    let (issuers, resource, resource_scopes) = match resource_meta {
        Some(m) => {
            if m.authorization_servers.is_empty() {
                bail!("protected-resource metadata names no authorization server");
            }
            let issuers = m
                .authorization_servers
                .iter()
                .map(|s| {
                    Base::parse(s).with_context(|| {
                        format!(
                            "authorization server `{}` is not an absolute URL with a host",
                            redact_url(s)
                        )
                    })
                })
                .collect();
            (issuers, m.resource, m.scopes_supported)
        }
        // No protected-resource document: many deployments still serve AS
        // metadata at the MCP server's own origin, so try that as the issuer.
        None => {
            let origin = mcp
                .as_ref()
                .map(Base::origin_only)
                .context("the server URL is not an absolute URL with a host")?;
            (vec![Ok(origin)], None, Vec::new())
        }
    };

    // A fetch error says more than an unparseable entry, so a parse error
    // never overwrites one (nor an earlier parse error).
    let mut last_err: Option<anyhow::Error> = None;
    for issuer in issuers {
        let issuer = match issuer {
            Ok(issuer) => issuer,
            Err(e) => {
                last_err.get_or_insert(e);
                continue;
            }
        };
        match fetch_as_metadata(http, &issuer).await {
            Ok(meta) => {
                if !meta.code_challenge_methods_supported.is_empty()
                    && !meta
                        .code_challenge_methods_supported
                        .iter()
                        .any(|m| m == super::pkce::Pkce::method())
                {
                    bail!(
                        "authorization server `{}` does not support PKCE S256 \
                         (advertises {:?})",
                        issuer.shown,
                        meta.code_challenge_methods_supported
                    );
                }
                let scopes = if resource_scopes.is_empty() {
                    meta.scopes_supported
                } else {
                    resource_scopes
                };
                return Ok(Endpoints {
                    authorization_endpoint: override_authorization
                        .map(str::to_string)
                        .unwrap_or(meta.authorization_endpoint),
                    token_endpoint: override_token
                        .map(str::to_string)
                        .unwrap_or(meta.token_endpoint),
                    registration_endpoint: override_registration
                        .map(str::to_string)
                        .or(meta.registration_endpoint),
                    revocation_endpoint: meta.revocation_endpoint,
                    resource,
                    scopes_supported: scopes,
                    device_authorization_endpoint: override_device_authorization
                        .map(str::to_string)
                        .or(meta.device_authorization_endpoint),
                });
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no authorization-server metadata found")))
}

/// Fetch the RFC 9728 document, preferring the `401` challenge's pointer and
/// falling back to the well-known paths derived from the MCP URL. Returns `None`
/// when nothing is published — not an error, since the AS-at-origin fallback is
/// still worth trying.
async fn fetch_resource_metadata(
    http: &reqwest::Client,
    mcp: Option<&Base>,
    hint: Option<&str>,
) -> Option<ProtectedResourceMetadata> {
    let mut candidates: Vec<String> = hint.map(str::to_string).into_iter().collect();
    if let Some(mcp) = mcp {
        candidates.extend(
            mcp.well_known("oauth-protected-resource")
                .into_iter()
                .map(|(url, _)| url),
        );
    }
    for url in candidates {
        if let Ok(resp) = http.get(&url).send().await {
            if resp.status().is_success() {
                if let Ok(meta) = resp.json::<ProtectedResourceMetadata>().await {
                    return Some(meta);
                }
            }
        }
    }
    None
}

/// Fetch RFC 8414 authorization-server metadata for `issuer`, trying the
/// OAuth well-known path and then the OpenID Connect one.
async fn fetch_as_metadata(http: &reqwest::Client, issuer: &Base) -> Result<AuthServerMetadata> {
    let mut candidates = issuer.well_known("oauth-authorization-server");
    candidates.extend(issuer.well_known("openid-configuration"));
    let mut last = None;
    for (url, shown) in &candidates {
        let err = match send_redacted(http.get(url), shown).await {
            Ok(resp) if resp.status().is_success() => match resp.json::<AuthServerMetadata>().await
            {
                Ok(meta) => return Ok(meta),
                Err(e) => anyhow::Error::new(e.without_url())
                    .context(format!("parsing metadata from {shown}")),
            },
            Ok(resp) => anyhow::anyhow!("metadata at {shown} returned HTTP {}", resp.status()),
            Err(e) => e,
        };
        last = Some(err);
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("no metadata candidates for `{}`", issuer.shown)))
}

/// A server or issuer URL parsed once into what discovery builds on.
///
/// `origin` is `scheme://host[:port]` as `url::Url` parses it — the host the
/// transport would reach anyway — with userinfo dropped on purpose (#1004): no
/// OAuth metadata endpoint (RFC 8414/9728) authenticates with URL credentials,
/// and reqwest would turn `user:tok@` into a `Basic` header sent to every
/// well-known URL — and, as the issuer fallback, on to whatever authorization
/// server that names. `shown` is the display form ([`redact_url`]'s rule), and
/// all `Debug` prints.
#[derive(Clone)]
struct Base {
    origin: String,
    /// The URL path without its trailing `/`; may embed a token, so it is
    /// requested but never shown.
    path: String,
    shown: String,
}

impl std::fmt::Debug for Base {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Base").field(&self.shown).finish()
    }
}

impl Base {
    fn parse(url: &str) -> Option<Self> {
        let parsed = url::Url::parse(url).ok()?;
        let origin = url_origin(&parsed)?;
        Some(Self {
            path: parsed.path().trim_end_matches('/').to_string(),
            shown: shown_origin(url, &origin),
            origin,
        })
    }

    /// The AS-at-origin issuer fallback: the same origin with no path.
    fn origin_only(&self) -> Self {
        Self {
            path: String::new(),
            ..self.clone()
        }
    }

    /// The well-known `(url, shown)` pairs to try for `suffix`, per RFC 8414
    /// §3.1 / RFC 9728 §3.1: the path-aware form (`/.well-known/<suffix><path>`,
    /// shown as `…/<suffix>[/…]`) first, then the plain origin form. No path
    /// yields just the latter.
    fn well_known(&self, suffix: &str) -> Vec<(String, String)> {
        let (origin, path, shown) = (&self.origin, &self.path, &self.shown);
        let plain = format!("/.well-known/{suffix}");
        let mut out = Vec::new();
        if !path.is_empty() {
            out.push((
                format!("{origin}{plain}{path}"),
                format!("{shown}{plain}[/…]"),
            ));
        }
        out.push((format!("{origin}{plain}"), format!("{shown}{plain}")));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin_of(url: &str) -> Option<String> {
        Base::parse(url).map(|b| b.origin)
    }

    fn well_known_urls(base: &str, suffix: &str) -> Vec<String> {
        Base::parse(base)
            .map(|b| b.well_known(suffix).into_iter().map(|(u, _)| u).collect())
            .unwrap_or_default()
    }

    #[test]
    fn origin_strips_path_query_and_fragment() {
        assert_eq!(
            origin_of("https://ex.com:8443/mcp?x=1#y").unwrap(),
            "https://ex.com:8443"
        );
        assert_eq!(
            origin_of("http://localhost/a/b").unwrap(),
            "http://localhost"
        );
        assert_eq!(origin_of("https://ex.com").unwrap(), "https://ex.com");
    }

    #[test]
    fn origin_rejects_a_non_absolute_url() {
        assert!(origin_of("/mcp").is_none());
        assert!(origin_of("https://").is_none());
        assert!(origin_of("user:s3cr3t@ex.com/mcp").is_none());
        assert!(origin_of("https://u:s3/cr3t@ex.com").is_none());
    }

    /// #1004: URL credentials never reach the discovery origin or the
    /// well-known requests built on it.
    #[test]
    fn origin_and_its_candidates_never_carry_userinfo() {
        for (url, want) in [
            ("https://user:s3cr3t@ex.com/mcp", "https://ex.com"),
            (
                "https://s3cr3t@ex.com:8443/mcp?k=v#f",
                "https://ex.com:8443",
            ),
            ("http://user:s3cr3t@[::1]:9000/mcp", "http://[::1]:9000"),
        ] {
            assert_eq!(origin_of(url).unwrap(), want, "{url}");
            for candidate in well_known_urls(url, "oauth-authorization-server") {
                assert!(!candidate.contains("s3cr3t"), "{candidate}");
                assert!(candidate.starts_with(want), "{candidate}");
            }
        }
    }

    /// An `@` in an MCP URL's path or query is ambiguous only for display:
    /// discovery uses the host the transport reaches anyway.
    #[test]
    fn an_at_in_the_path_or_query_still_discovers() {
        assert_eq!(
            well_known_urls("https://host/@owner/mcp", "oauth-protected-resource"),
            vec![
                "https://host/.well-known/oauth-protected-resource/@owner/mcp".to_string(),
                "https://host/.well-known/oauth-protected-resource".to_string(),
            ]
        );
        assert_eq!(
            well_known_urls("https://host/mcp?user=a@b.com", "oauth-protected-resource"),
            vec![
                "https://host/.well-known/oauth-protected-resource/mcp".to_string(),
                "https://host/.well-known/oauth-protected-resource".to_string(),
            ]
        );
        for url in ["https://host/@owner/mcp", "https://host/mcp?user=a@b.com"] {
            let base = Base::parse(url).unwrap();
            assert_eq!(base.origin, "https://host", "{url}");
            assert_eq!(base.origin_only().well_known("x").len(), 1, "{url}");
        }
        assert_eq!(
            Base::parse("https://host/@owner/mcp").unwrap().shown,
            "https://host"
        );
        assert_eq!(
            Base::parse("https://host/mcp?user=a@b.com").unwrap().shown,
            "<unparseable url>"
        );
    }

    /// An ambiguous URL is discovered on its parsed host but never shown by it.
    #[test]
    fn an_ambiguous_url_is_shown_as_the_placeholder() {
        let base = Base::parse("https://admin:4711/s3cr3t@host/mcp").unwrap();
        assert_eq!(base.origin, "https://admin:4711");
        for (_, shown) in base.well_known("openid-configuration") {
            assert!(
                shown.starts_with("<unparseable url>/.well-known/"),
                "{shown}"
            );
            assert!(
                !shown.contains("admin") && !shown.contains("s3cr3t"),
                "{shown}"
            );
        }
    }

    #[test]
    fn well_known_path_ignores_query_and_fragment() {
        let plain = vec!["https://ex.com/.well-known/openid-configuration".to_string()];
        assert_eq!(
            well_known_urls("https://ex.com?next=/a", "openid-configuration"),
            plain
        );
        assert_eq!(
            well_known_urls("https://ex.com/#/a", "openid-configuration"),
            plain
        );
        assert_eq!(
            well_known_urls("https://ex.com/mcp/v1/?a=b", "openid-configuration")[0],
            "https://ex.com/.well-known/openid-configuration/mcp/v1"
        );
    }

    #[test]
    fn well_known_tries_path_aware_form_first() {
        let got = Base::parse("https://ex.com/mcp")
            .unwrap()
            .well_known("oauth-protected-resource");
        assert_eq!(
            got,
            vec![
                (
                    "https://ex.com/.well-known/oauth-protected-resource/mcp".to_string(),
                    "https://ex.com/.well-known/oauth-protected-resource[/…]".to_string(),
                ),
                (
                    "https://ex.com/.well-known/oauth-protected-resource".to_string(),
                    "https://ex.com/.well-known/oauth-protected-resource".to_string(),
                ),
            ]
        );
    }

    #[test]
    fn well_known_for_a_bare_origin_is_just_the_plain_form() {
        assert_eq!(
            well_known_urls("https://ex.com", "openid-configuration"),
            vec!["https://ex.com/.well-known/openid-configuration".to_string()]
        );
    }

    /// The fetch errors name the candidate by origin and well-known suffix
    /// only: its path (the MCP URL's) may embed a token.
    #[tokio::test]
    async fn as_metadata_errors_name_only_the_origin_and_suffix() {
        let http = super::super::http_client().unwrap();
        // A just-released loopback port refuses at once, so every candidate
        // fails fast with a transport error.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let issuer = format!("http://user:s3cr3t@127.0.0.1:{port}/tok3n/mcp?k=s3cr3t");
        let issuer = Base::parse(&issuer).unwrap();
        let err = fetch_as_metadata(&http, &issuer).await.unwrap_err();
        let shown = format!("{err:#}");
        for leak in ["s3cr3t", "tok3n", "user", "/mcp"] {
            assert!(!shown.contains(leak), "{leak} in {shown}");
        }
        // The last candidate tried is the plain OpenID one.
        assert!(
            shown.contains(&format!(
                "http://127.0.0.1:{port}/.well-known/openid-configuration"
            )),
            "{shown}"
        );
    }

    /// #1004: neither `Debug` shows a path, query or userinfo.
    #[test]
    fn debug_shows_endpoints_only_by_origin() {
        let url = |p: &str| format!("https://u:s3cr3t@as.example/{p}/tok3n?k=s3cr3t");
        let endpoints = Endpoints {
            authorization_endpoint: url("authorize"),
            token_endpoint: url("token"),
            registration_endpoint: Some(url("register")),
            revocation_endpoint: Some(url("revoke")),
            device_authorization_endpoint: Some(url("device")),
            resource: Some(url("mcp")),
            scopes_supported: vec!["read".into()],
        };
        let base = Base::parse(&url("mcp")).unwrap();
        for shown in [format!("{endpoints:?}"), format!("{base:?}")] {
            for leak in ["s3cr3t", "tok3n", "u:", "/mcp", "/token"] {
                assert!(!shown.contains(leak), "{leak} in {shown}");
            }
            assert!(shown.contains("https://as.example"), "{shown}");
        }
    }

    #[tokio::test]
    async fn full_override_short_circuits_discovery() {
        // An unroutable base URL proves no network call is attempted.
        let http = crate::client::client_builder().build().unwrap();
        let got = discover(
            &http,
            "https://192.0.2.1/mcp",
            None,
            Some("https://as.example/authorize"),
            Some("https://as.example/token"),
            Some("https://as.example/register"),
            Some("https://as.example/device"),
        )
        .await
        .unwrap();
        assert_eq!(got.authorization_endpoint, "https://as.example/authorize");
        assert_eq!(got.token_endpoint, "https://as.example/token");
        assert_eq!(
            got.registration_endpoint.as_deref(),
            Some("https://as.example/register")
        );
        assert_eq!(
            got.device_authorization_endpoint.as_deref(),
            Some("https://as.example/device"),
            "the device-authorization override (#631, RFC 8628) must round-trip \
             through the short-circuit path exactly like `registration_url`"
        );
    }

    /// The short-circuit path with no device-authorization override set at
    /// all: the field must stay `None` rather than defaulting to something,
    /// since `DeviceFlow::begin` uses its absence to report a clear error.
    #[tokio::test]
    async fn full_override_with_no_device_authorization_leaves_it_none() {
        let http = crate::client::client_builder().build().unwrap();
        let got = discover(
            &http,
            "https://192.0.2.1/mcp",
            None,
            Some("https://as.example/authorize"),
            Some("https://as.example/token"),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(got.device_authorization_endpoint.is_none());
    }

    #[test]
    fn auth_server_metadata_parses_the_device_authorization_endpoint() {
        // Exercises the discovered-path plumbing (the `meta.device_authorization_endpoint`
        // side of the `.or(...)` in `discover`) without a network mock: proves
        // the RFC 8414 field actually deserializes off the wire shape a real
        // authorization server would send.
        let meta: AuthServerMetadata = serde_json::from_str(
            r#"{
                "authorization_endpoint": "https://as.example/authorize",
                "token_endpoint": "https://as.example/token",
                "device_authorization_endpoint": "https://as.example/device"
            }"#,
        )
        .unwrap();
        assert_eq!(
            meta.device_authorization_endpoint.as_deref(),
            Some("https://as.example/device")
        );
    }

    #[test]
    fn auth_server_metadata_defaults_device_authorization_endpoint_to_none() {
        let meta: AuthServerMetadata = serde_json::from_str(
            r#"{
                "authorization_endpoint": "https://as.example/authorize",
                "token_endpoint": "https://as.example/token"
            }"#,
        )
        .unwrap();
        assert!(meta.device_authorization_endpoint.is_none());
    }
}
