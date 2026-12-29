//! #1004: an MCP server URL may embed a credential in its userinfo, path or
//! query, so a transport error must not echo it — reqwest's own error text
//! ("error sending request for url (…)") included.

use std::collections::HashMap;
use std::time::Duration;

use entanglement_provider::{HttpClient, McpHttpClient, RetryConfig};

#[tokio::test]
async fn a_transport_error_carries_no_path_query_or_userinfo() {
    // A just-released loopback port refuses at once; one attempt with no
    // backoff keeps the test fast.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let http = HttpClient::with_config(RetryConfig {
        max_attempts: 1,
        initial_backoff: Duration::ZERO,
        ..RetryConfig::default()
    })
    .expect("http client");
    let url = format!("http://user:s3cr3t@127.0.0.1:{port}/mcp/tok3n?key=s3cr3t");
    let err = match McpHttpClient::connect("kb", &url, &HashMap::new(), http).await {
        Ok(_) => panic!("a refused port must fail the handshake"),
        Err(e) => e,
    };
    let shown = format!("{err:#} | {err:?}");
    for leak in ["s3cr3t", "tok3n", "user", "/mcp", "key="] {
        assert!(!shown.contains(leak), "{leak} in {shown}");
    }
    assert!(shown.contains("MCP server `kb`"), "{shown}");
}
