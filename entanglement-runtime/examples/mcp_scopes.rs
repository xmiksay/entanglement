//! Attaching an MCP server through [`McpScopes`] — the one MCP attach route
//! (#941): a resolver maps each session to its scope (a server set in the
//! config `mcp:` shape plus a credential slice), and the executor connects a
//! scope's server lazily on first use.
//!
//! Gated `required-features = ["mcp-http"]` (Cargo.toml) since the HTTP
//! transport is compiled out of the lean build the other examples target; the
//! feature is on by default, so `make lint`'s `clippy --all-targets` compiles
//! this on every change even with no server to connect to.
//!
//! Set `MCP_HTTP_URL` (and optionally `MCP_HTTP_TOKEN`) to connect a real
//! server and list its tools; with neither set the example exits cleanly.
//!
//! Run with `MCP_HTTP_URL=https://example.com/mcp cargo run -p
//! entanglement-runtime --example mcp_scopes --features mcp-http`.

use std::collections::HashMap;
use std::sync::Arc;

use entanglement_core::SessionId;
use entanglement_provider::HttpClient;
use entanglement_runtime::mcp::{McpScope, McpScopes, McpServerConfig};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let Ok(url) = std::env::var("MCP_HTTP_URL") else {
        println!(
            "MCP_HTTP_URL not set — skipping the live connect. Set it (and \
             optionally MCP_HTTP_TOKEN) to list a real server's tools."
        );
        return Ok(());
    };

    // Per-tenant auth: a real embedder reads each user's token (or a
    // `user_scoped` credential slice) from its own store in the resolver.
    let mut headers = HashMap::new();
    if let Ok(token) = std::env::var("MCP_HTTP_TOKEN") {
        headers.insert("Authorization".to_string(), format!("Bearer {token}"));
    }
    let server = McpServerConfig {
        command: None,
        args: vec![],
        env: HashMap::new(),
        url: Some(url),
        headers,
        oauth: None,
        disabled: false,
        description: Some("the example server".into()),
        capabilities: HashMap::new(),
    };

    // One scope for every session — a single-user head; a multi-user one
    // looks the session's user up in its own in-memory map here.
    let scopes = McpScopes::new(
        Arc::new(move |_session| {
            Some(McpScope {
                key: "example-user".into(),
                servers: HashMap::from([("example".to_string(), server.clone())]),
                token_store: None,
            })
        }),
        HttpClient::new()?,
        Vec::new(),
    );
    // Hand `scopes` to `ToolExecutor::builder(..).mcp_scopes(scopes)`; here we
    // connect eagerly and print what `list_mcp` would show.
    let session = SessionId::new("example");
    for (name, err) in scopes.prewarm(&session).await {
        println!("server `{name}` failed to connect: {err:#}");
    }
    for row in scopes.rows(&session) {
        println!("{} ({}): {:?}", row.name, row.transport, row.tools);
    }
    Ok(())
}
