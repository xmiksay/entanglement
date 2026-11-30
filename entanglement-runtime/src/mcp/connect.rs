//! Server connect machinery: `connect_client`, the one connect a scope's
//! lazy connect funnels through, and the small OAuth/transport-label helpers
//! it needs. No startup connect exists (ADR-0226). Split out of `mcp/mod.rs`
//! along the 400-line file cap (#559).

use std::sync::Arc;

use anyhow::Result;

use super::{McpClient, McpServerConfig, McpToolDef};

/// `"stdio"` or `"http"`, the transport label a server listing reports —
/// meaningful only after [`McpServerConfig::transport`] has already
/// validated the XOR, so it just reads back which field was set.
pub fn transport_label(cfg: &McpServerConfig) -> String {
    if cfg.command.is_some() {
        "stdio"
    } else {
        "http"
    }
    .to_string()
}

/// The two network-I/O awaits (connect + `tools/list`), holding no lock.
/// `http` (#559) is forwarded to the HTTP transport so its traffic rides the
/// shared endpoint pool. `token_store` is the scope's credential slice an
/// `oauth:` server's bearer comes from (#684); `None` connects without a
/// bearer.
pub(crate) async fn connect_client(
    name: &str,
    cfg: &McpServerConfig,
    secret_env: &[String],
    http: &entanglement_core::HttpClient,
    #[cfg_attr(not(feature = "mcp-http"), allow(unused_variables))] token_store: Option<
        Arc<dyn entanglement_core::TokenStore>,
    >,
) -> Result<(Arc<McpClient>, Vec<McpToolDef>)> {
    #[cfg(feature = "mcp-http")]
    let client = McpClient::connect_with_auth(
        name,
        cfg,
        secret_env,
        oauth_token_source(name, cfg, token_store),
        http,
    )
    .await?;
    #[cfg(not(feature = "mcp-http"))]
    let client = McpClient::connect(name, cfg, secret_env, http).await?;
    let defs = client.list_tools().await?;
    Ok((client, defs))
}

/// The OAuth bearer source for a server that declares an `oauth:` block
/// (ADR-0153), or `None` for one authenticated by static headers (or not at
/// all) — in which case the transport behaves exactly as it did pre-ADR-0153.
#[cfg(feature = "mcp-http")]
fn oauth_token_source(
    name: &str,
    cfg: &McpServerConfig,
    store: Option<Arc<dyn entanglement_core::TokenStore>>,
) -> Option<Arc<dyn entanglement_core::AccessTokenSource>> {
    cfg.oauth.as_ref()?;
    Some(Arc::new(entanglement_core::StoredTokenSource::new(
        name, store?,
    )))
}
