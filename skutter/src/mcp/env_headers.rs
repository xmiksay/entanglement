//! `${VAR}` references in an `mcp:` server's HTTP header values, resolved
//! from `skutter`'s own environment (the shell plus its managed `.env`) so a
//! token never has to sit in `config.yml` in the clear (#312).
//!
//! `skutter`'s, not the library's (#1124, ADR-0276): the provider sends a
//! header value verbatim, since an embedder may build one from tenant data.
//! Every server here was configured by the local user — the user/project
//! `config.yml` layers or a TUI `/mcp add` (the MCP admin frames are refused
//! on the `pipe`/`serve` wire) — so the expansion is the user's consent.
//!
//! Resolved per scope read, never stored back: [`super::ServerConfigs`]
//! keeps the `${VAR}` form, which is what a live add/remove persists.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

use entanglement_core::{ExposeSecret, SecretString};
use entanglement_runtime::mcp::McpServerConfig;

/// `servers` with every header value's `${VAR}` resolved through `env`.
pub fn expand_servers(
    mut servers: HashMap<String, McpServerConfig>,
    env: &impl Fn(&str) -> Option<String>,
) -> HashMap<String, McpServerConfig> {
    for (name, cfg) in &mut servers {
        for value in cfg.headers.values_mut() {
            if value.expose_secret().contains("${") {
                *value = SecretString::from(expand_with(name, value.expose_secret(), env));
            }
        }
    }
    servers
}

/// The process env lookup `skutter` resolves with.
pub fn process_env(var: &str) -> Option<String> {
    std::env::var(var).ok()
}

/// Expand `${VAR}` references in `input`. An unset variable expands to an
/// empty string (with a warning naming the server and variable, never a
/// value — once per pair, since every scope read re-expands) so a missing token yields an obviously-broken auth header rather
/// than a literal `${VAR}` on the wire.
fn expand_with(server: &str, input: &str, env: &impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            // Unterminated `${` — emit the remainder verbatim.
            out.push_str(&rest[start..]);
            return out;
        };
        let var = &after[..end];
        match env(var) {
            Some(v) => out.push_str(&v),
            None => warn_unset(server, var),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn warn_unset(server: &str, var: &str) {
    // Bounded by the configured header references, so it never needs pruning.
    static WARNED: Mutex<Option<HashSet<(String, String)>>> = Mutex::new(None);
    let mut warned = WARNED.lock().unwrap_or_else(PoisonError::into_inner);
    if warned
        .get_or_insert_with(HashSet::new)
        .insert((server.to_string(), var.to_string()))
    {
        tracing::warn!("MCP server `{server}`: a header references unset env var `{var}`");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token_env(var: &str) -> Option<String> {
        (var == "TOKEN").then(|| "secret".to_string())
    }

    fn expand(input: &str) -> String {
        expand_with("srv", input, &token_env)
    }

    #[test]
    fn expands_present_env_var() {
        assert_eq!(expand("Bearer ${TOKEN}"), "Bearer secret");
    }

    #[test]
    fn unset_env_var_expands_empty() {
        assert_eq!(expand("Bearer ${MISSING}"), "Bearer ");
    }

    #[test]
    fn literal_without_vars_is_unchanged() {
        assert_eq!(expand("Bearer static-token"), "Bearer static-token");
    }

    #[test]
    fn unterminated_brace_is_verbatim() {
        assert_eq!(expand("a${b"), "a${b");
    }

    #[test]
    fn several_references_expand_in_place() {
        assert_eq!(expand("${TOKEN}:${TOKEN}"), "secret:secret");
    }

    /// The `mcp:` map from `config.yml`: header values resolve, everything
    /// else (an stdio `env:` value, the url) is left as written.
    #[test]
    fn config_mcp_header_is_expanded() {
        let servers: HashMap<String, McpServerConfig> = serde_yaml::from_str(
            "docs:\n  url: https://mcp.example/${TOKEN}\n  headers:\n    Authorization: \"Bearer ${TOKEN}\"\n    X-Static: plain\n\
             local:\n  command: srv\n  env:\n    KEY: \"${TOKEN}\"\n",
        )
        .unwrap();
        let out = expand_servers(servers, &token_env);
        let docs = &out["docs"];
        assert_eq!(
            docs.headers["Authorization"].expose_secret(),
            "Bearer secret"
        );
        assert_eq!(docs.headers["X-Static"].expose_secret(), "plain");
        assert_eq!(docs.url.as_deref(), Some("https://mcp.example/${TOKEN}"));
        assert_eq!(out["local"].env["KEY"].expose_secret(), "${TOKEN}");
    }
}
