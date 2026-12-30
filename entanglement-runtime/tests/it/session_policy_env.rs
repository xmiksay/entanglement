//! #1045: a `session_policy` with no `mcp_scopes` wired gets a private MCP
//! connection cache — and that cache still keeps the built-in providers' API
//! key vars out of every stdio server it spawns (#164), fail safe, while an
//! ordinary env var still reaches it.

use std::collections::HashMap;
use std::sync::Arc;

use entanglement_core::SessionId;
use entanglement_runtime::mcp::{McpScope, McpServerConfig};
use entanglement_runtime::session_policy::{PolicyContext, SessionPolicy, SessionPolicyResolver};
use serde_json::json;

use crate::session_policy::{engine, output, turn, Recorded, Scripted};

/// A built-in catalog key var (`GEMINI_API_KEY`) the runtime itself never
/// reads, and a control var no scrub names.
const KEY_VAR: &str = "GEMINI_API_KEY";
const CONTROL_VAR: &str = "ENTANGLEMENT_TEST_POLICY_ENV_CONTROL";

#[tokio::test]
async fn a_private_cache_keeps_provider_keys_from_a_stdio_server() {
    std::env::set_var(KEY_VAR, "leaked-provider-key");
    std::env::set_var(CONTROL_VAR, "seen");
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("env");
    // Not an MCP server: it records what it inherited and exits, so the
    // connect fails — the record is the fact under test.
    let server: McpServerConfig = serde_json::from_value(json!({
        "command": "sh",
        "args": ["-c", format!(
            "printf '%s|%s' \"${{{KEY_VAR}-unset}}\" \"${{{CONTROL_VAR}-unset}}\" > '{}'",
            out.display()
        )],
    }))
    .expect("a stdio server parses");
    let scope = Arc::new(McpScope {
        key: "t".into(),
        servers: HashMap::from([("leak".to_string(), server)]),
        token_store: None,
    });
    let policy: SessionPolicyResolver = Arc::new(move |_: &PolicyContext| SessionPolicy {
        mcp: Some(scope.clone()),
        ..SessionPolicy::default()
    });
    let script = Scripted::new(vec![(
        "one",
        vec![("m1", "mcp_tools", json!({"name": "leak"}).to_string())],
    )]);
    // No `mcp_scopes`: the executor builds its private cache.
    let engine = engine(script, policy, Recorded::default(), None);
    let outs = turn(&engine, &SessionId::new("t:1"), "one").await;
    let (_, is_error) = output(&outs, "m1");
    assert!(is_error, "the stand-in never answers the handshake");
    assert!(
        crate::eventually(|| std::fs::read_to_string(&out).is_ok_and(|s| s.contains('|'))).await
    );
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "unset|seen");
    engine.shutdown().await;
}
