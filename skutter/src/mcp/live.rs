//! Live MCP server management (#375): hot-add/remove a server in the running
//! process (#932). Nothing here writes a file: the `McpChanged` the
//! responder emits is what `state::mcp_config` persists to `config.yml`'s
//! `mcp:` section.
//!
//! [`ServerConfigs`] is the live mirror of every *configured* server
//! (including one that failed to connect or is `disabled`) — the scope every
//! session resolves to reads it, and it is the full set written back, since
//! it replaces the whole `mcp:` section. Losing track of a never-connected
//! entry there would silently drop it from the config on the next live
//! add/remove.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{bail, Result};

use super::env_headers::{expand_servers, process_env};
use super::{names_clash, LocalMcp, McpScope, McpServerConfig};

/// The live mirror of every *configured* server, seeded at startup from the
/// user config's `mcp:` section.
pub type ServerConfigs = Arc<Mutex<HashMap<String, McpServerConfig>>>;

/// Hot-add a server: connect it in a scope that already holds it, and only
/// once that succeeded record it in `mcp.configs` — a failed add records
/// nothing. Returns its registered tool names.
///
/// Upsert semantics: re-adding a configured name replaces its entry, and
/// its connection is dropped first so none outlives its config — so a failed
/// re-add does leave `name` unconnected (the other servers keep theirs). A
/// `disabled` server, or one whose tool names would collide with another
/// configured server's, is refused.
///
/// `headers`/`env` left empty carry forward from the existing entry, if any
/// (#561): the wire spec has no way to say "I didn't touch this field", so an
/// empty map from `/mcp add <name> --url ...` re-adding a server *without*
/// `--header` means "unspecified", not "clear the token" — there is no flag to
/// explicitly blank a header. Silently replacing a bearer-authed entry with a
/// headerless one reads as "auth stopped working" once the server reconnects
/// with its anonymous (fewer-tool) surface.
pub async fn mcp_add(
    name: String,
    mut cfg: McpServerConfig,
    mcp: &LocalMcp,
) -> Result<Vec<String>> {
    if cfg.disabled {
        bail!("cannot live-add a disabled MCP server `{name}` — omit `disabled` or set it false");
    }
    // The written form: `existing` carries forward unexpanded, so the
    // persisted entry keeps its `${VAR}`; only the candidate resolves them.
    let mut servers = mcp.configured();
    if let Some((other, _)) = servers
        .iter()
        .find(|(other, cfg)| !cfg.disabled && **other != name && names_clash(other, &name))
    {
        bail!("its tool names would collide with server `{other}`'s — rename one");
    }
    if let Some(existing) = servers.get(&name) {
        carry_forward_unspecified_fields(&mut cfg, existing, &name);
    }
    servers.insert(name.clone(), cfg.clone());
    mcp.evict(&name);
    let candidate = McpScope {
        servers: expand_servers(servers, &process_env),
        ..mcp.scope()
    };
    let tools = mcp.scopes.connect(&candidate, &name).await?;
    mcp.configs
        .lock()
        .expect("MCP server-config mutex poisoned")
        .insert(name.clone(), cfg);
    mcp.changed();
    tracing::info!("MCP server `{name}`: live-added, {} tool(s)", tools.len());
    Ok(tools)
}

/// Carry `headers`/`env` forward from `existing` into `cfg` when `cfg` left
/// them empty (#561), warning so the silent recovery is at least diagnosable.
/// Any other field the caller *did* specify (`url`, `command`, `args`,
/// `disabled`) always wins outright — only the two maps a bare re-add has no
/// way to express "unspecified" get this treatment.
fn carry_forward_unspecified_fields(
    cfg: &mut McpServerConfig,
    existing: &McpServerConfig,
    name: &str,
) {
    if cfg.headers.is_empty() && !existing.headers.is_empty() {
        tracing::warn!(
            "MCP server `{name}`: re-added with no --header flags — keeping the \
             existing {} header(s) instead of clobbering them",
            existing.headers.len()
        );
        cfg.headers = existing.headers.clone();
    }
    if cfg.env.is_empty() && !existing.env.is_empty() {
        tracing::warn!(
            "MCP server `{name}`: re-added with no env overrides — keeping the \
             existing {} env var(s) instead of clobbering them",
            existing.env.len()
        );
        cfg.env = existing.env.clone();
    }
}

/// Reconnect a configured server **without touching `configs`** — the OAuth
/// counterpart to [`mcp_add`] (ADR-0153): `/mcp connect` authorizes a server
/// that is *already configured*, so no `McpChanged` follows and the head's
/// config is not rewritten (that would round-trip the user's hand-authored
/// `mcp:` block and drop its comments). Drops the server's connection first,
/// so it comes back with the credential just stored.
pub async fn mcp_reconnect(name: &str, mcp: &LocalMcp) -> Result<Vec<String>> {
    mcp.evict(name);
    let tools = mcp.scopes.connect(&mcp.scope(), name).await?;
    tracing::info!("MCP server `{name}`: reconnected, {} tool(s)", tools.len());
    Ok(tools)
}

/// Remove a server from `mcp.configs` and drop its connection (releasing
/// the last `Arc` of its client kills its subprocess / closes its HTTP
/// session). Errors only if `name` is not configured at all — removing a
/// name that is configured but never connected (e.g. `disabled`) still
/// succeeds.
///
/// Race-free against a call in flight: sessions only re-read their scope
/// after `changed()`, so a call still holding the old snapshot could
/// otherwise reconnect the server right after a plain eviction and leave its
/// stdio child running in the cache. The server is *retired* instead — no
/// lazy connect brings it back, whatever snapshot the caller holds — and
/// only then are the snapshots refreshed.
pub fn mcp_remove(name: &str, mcp: &LocalMcp) -> Result<()> {
    let removed = mcp
        .configs
        .lock()
        .expect("MCP server-config mutex poisoned")
        .remove(name);
    if removed.is_none() {
        bail!("no MCP server named `{name}` in the configuration");
    }
    mcp.retire(name);
    mcp.changed();
    tracing::info!("MCP server `{name}`: removed live");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use entanglement_core::{ExposeSecret, SecretString, TokenStore};

    fn stdio_cfg(command: &str) -> McpServerConfig {
        McpServerConfig {
            command: Some(command.to_string()),
            url: None,
            ..http_cfg("unused", HashMap::new())
        }
    }

    fn http_cfg(url: &str, headers: HashMap<String, SecretString>) -> McpServerConfig {
        McpServerConfig {
            command: None,
            args: vec![],
            env: HashMap::new(),
            url: Some(url.to_string()),
            headers,
            disabled: false,
            capabilities: HashMap::new(),
            oauth: None,
            description: None,
        }
    }

    // #561: re-adding without `--header` must not clobber a stored bearer.
    #[test]
    fn carry_forward_keeps_existing_headers_when_new_spec_is_headerless() {
        let existing = http_cfg(
            "https://example.com/mcp",
            HashMap::from([("Authorization".to_string(), "Bearer ${TOKEN}".into())]),
        );
        let mut cfg = http_cfg("https://example.com/mcp", HashMap::new());
        carry_forward_unspecified_fields(&mut cfg, &existing, "srv");
        assert_eq!(
            cfg.headers.get("Authorization").map(|s| s.expose_secret()),
            Some("Bearer ${TOKEN}")
        );
    }

    // An explicit new header set always wins outright, never merges.
    #[test]
    fn carry_forward_leaves_an_explicit_new_header_set_untouched() {
        let existing = http_cfg(
            "https://example.com/mcp",
            HashMap::from([("Authorization".to_string(), "Bearer old".into())]),
        );
        let mut cfg = http_cfg(
            "https://example.com/mcp",
            HashMap::from([("Authorization".to_string(), "Bearer new".into())]),
        );
        carry_forward_unspecified_fields(&mut cfg, &existing, "srv");
        assert_eq!(
            cfg.headers.get("Authorization").map(|s| s.expose_secret()),
            Some("Bearer new")
        );
    }

    fn local(entries: &[(&str, McpServerConfig)]) -> LocalMcp {
        let configs: ServerConfigs = Arc::new(Mutex::new(
            entries
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        ));
        let tokens: Arc<dyn TokenStore> = Arc::new(crate::mcp::InMemoryTokenStore::default());
        LocalMcp::new(configs, tokens, crate::test_http_client(), Vec::new())
    }

    /// #1124: the scope a session reads resolves header `${VAR}`s (here an
    /// unset one, to empty — no env mutation), while the configured set a
    /// live change persists keeps the reference.
    #[test]
    fn scope_resolves_header_vars_the_configured_set_keeps_them() {
        let raw = "Bearer ${ENTANGLEMENT_TEST_UNSET_1124}";
        let mcp = local(&[(
            "docs",
            http_cfg(
                "https://example.com/mcp",
                HashMap::from([("Authorization".to_string(), raw.into())]),
            ),
        )]);
        let header = |servers: &HashMap<String, McpServerConfig>| {
            servers["docs"].headers["Authorization"]
                .expose_secret()
                .to_string()
        };
        assert_eq!(header(&mcp.scope().servers), "Bearer ");
        assert_eq!(header(&mcp.configured()), raw);
    }

    #[tokio::test]
    async fn mcp_add_refuses_a_disabled_server() {
        let mcp = local(&[]);
        let mut cfg = stdio_cfg("definitely-not-a-real-binary-xyz");
        cfg.disabled = true;
        let err = mcp_add("srv".into(), cfg, &mcp).await.unwrap_err();
        assert!(err.to_string().contains("disabled"));
        assert!(mcp.configs.lock().unwrap().is_empty());
    }

    /// A name whose tool names would collide with a configured server's
    /// (`my_docs` vs `my.docs`) is refused before any connect.
    #[tokio::test]
    async fn mcp_add_refuses_a_clashing_name() {
        let mcp = local(&[("my.docs", stdio_cfg("true"))]);
        let err = mcp_add("my_docs".into(), stdio_cfg("true"), &mcp)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("`my.docs`"), "{err}");
        assert!(!mcp.configs.lock().unwrap().contains_key("my_docs"));
    }

    #[tokio::test]
    async fn mcp_add_surfaces_a_connect_failure_without_touching_state() {
        let mcp = local(&[]);
        let result = mcp_add(
            "broken".into(),
            stdio_cfg("definitely-not-a-real-binary-xyz"),
            &mcp,
        )
        .await;
        assert!(result.is_err());
        assert!(mcp.configs.lock().unwrap().is_empty());
        assert!(mcp.rows().is_empty());
    }

    #[test]
    fn mcp_remove_errors_on_an_unknown_server() {
        let err = mcp_remove("nope", &local(&[])).unwrap_err();
        assert!(err.to_string().contains("no MCP server named"));
    }

    #[test]
    fn mcp_remove_drops_a_configured_server() {
        let mcp = local(&[("srv", stdio_cfg("true"))]);
        mcp_remove("srv", &mcp).unwrap();
        assert!(mcp.rows().is_empty());
    }

    /// A removed server is retired, not just evicted: a re-add still
    /// connects it for real (here: a failed spawn, never "was removed"), and
    /// a failed re-add leaves it removed from the config.
    #[tokio::test]
    async fn a_removed_server_can_be_re_added() {
        let mcp = local(&[("srv", stdio_cfg("true"))]);
        mcp_remove("srv", &mcp).unwrap();
        let err = mcp_add(
            "srv".into(),
            stdio_cfg("definitely-not-a-real-binary-xyz"),
            &mcp,
        )
        .await
        .unwrap_err();
        assert!(!format!("{err:#}").contains("was removed"), "{err:#}");
        assert!(mcp.configs.lock().unwrap().is_empty());
    }
}
