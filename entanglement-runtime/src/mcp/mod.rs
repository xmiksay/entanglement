//! MCP (Model Context Protocol) client — external tool servers reached
//! through the `mcp(server, tool, args)` envelope (#198, #312, #941).
//!
//! An embedder attaches MCP servers one way only: an [`McpScopes`] over its
//! [`McpScopeResolver`], which maps each session to an [`McpScope`] — a
//! server set in the config `mcp:` shape plus an optional credential slice.
//! A single-user head answers every session with the same scope; a
//! multi-user one answers per user. A session the resolver leaves out sees no
//! MCP server at all.
//!
//! Each server's transport is chosen by its [`McpServerConfig`] (`command`
//! XOR `url`, see [`Transport`]):
//!
//! - stdio — a spawned subprocess speaking JSON-RPC over its stdio (#198).
//! - streamable HTTP — a remote server with per-server auth headers (#312)
//!   and optionally OAuth (ADR-0153); the transport itself lives in `entanglement-provider::mcp`. Credentials come
//!   only through the scope's [`TokenStore`][entanglement_core::TokenStore];
//!   nothing here reads or writes a file.
//!
//! The clients and the per-tool proxy are crate-private: nothing connects at
//! startup, the first `mcp_tools` read or `mcp(...)` call on a server
//! connects it for its scope, and a connect failure is a tool error, never
//! an engine failure. MCP tool schemas are never advertised — `mcp_tools`
//! delivers them as a tool result (ADR-0226).

use std::collections::HashMap;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use crate::tool_names;

// Via core's re-export (ADR-0053), not `entanglement_provider` directly —
// that dep is optional (`provider` feature) and absent from the lean build.
use entanglement_core::secret;
pub use entanglement_core::{OauthConfig, SecretString};

mod client;
#[path = "connect.rs"]
mod connect_impl;
mod memory;
mod result;
pub mod scoped;
mod stdio;
pub(crate) mod tool;

use client::{McpClient, McpToolDef};
pub use connect_impl::transport_label;
pub use memory::InMemoryTokenStore;
pub use scoped::{
    clash_warnings, usable_server_names, McpScope, McpScopeResolver, McpScopes, ServerRow,
    ServerTool,
};
pub(crate) use scoped::{server_name_of, unknown_server_decline};
pub use tool::names_clash;
pub(crate) use tool::McpTool;

/// One external MCP server, deserialized straight from the user config's `mcp:`
/// map. The transport is chosen by which of `command` (stdio subprocess) XOR
/// `url` (streamable HTTP) is present; supplying both, or neither, is a config
/// error caught by [`transport`][Self::transport]. `deny_unknown_fields` makes a
/// typo'd key a loud error, matching every other config section. `Serialize`
/// (#375) lets a head write a live server change straight back to its config
/// (`skutter` rewrites `config.yml`'s `mcp:` section) — the wire shape stays
/// whatever a hand-edited file already used, field-for-field.
///
/// `env` and `headers` values are credentials (API keys, auth headers), held as
/// [`SecretString`] (#997): `Debug` shows only their names, and the plaintext
/// is exposed only when spawning the process / building the request — and by
/// `Serialize`, which exists to persist the user's own `config.yml`. `url`
/// may embed one too, so `Debug` shows it only by origin (#1004).
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    /// stdio transport: executable to spawn (looked up on `PATH`).
    #[serde(default)]
    pub command: Option<String>,
    /// Arguments passed to the command (stdio transport only).
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables for the server process (stdio transport only).
    #[serde(default, serialize_with = "secret::serialize_exposed")]
    pub env: HashMap<String, SecretString>,
    /// HTTP transport: the streamable-HTTP endpoint (e.g. `https://example.com/mcp`).
    #[serde(default)]
    pub url: Option<String>,
    /// Static request headers for the HTTP transport (e.g. `Authorization`).
    /// Sent verbatim: nothing in the library expands a `${VAR}` here (#1124,
    /// ADR-0276) — a head that offers env references resolves them first.
    #[serde(default, serialize_with = "secret::serialize_exposed")]
    pub headers: HashMap<String, SecretString>,
    /// OAuth for the HTTP transport (ADR-0153). Present (even empty) ⇒ this
    /// server authenticates with a browser-obtained bearer token from the
    /// scope's [`TokenStore`][entanglement_core::TokenStore] instead of a
    /// static header; every field inside
    /// is an override on what metadata discovery and dynamic client registration
    /// resolve on their own. Absent ⇒ pre-ADR-0153 behavior exactly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<OauthConfig>,
    /// The one explicit opt-out (ADR-0226): a disabled server is never listed
    /// or connected. Every other server in a scope is available.
    #[serde(default)]
    pub disabled: bool,
    /// One line `list_mcp` shows for this server (ADR-0226).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Config-side capability hint (#426): raw (un-namespaced) tool name → capability
    /// (`read`/`write`/`call`), the same names `tool_names::CAPABILITIES` defines.
    /// An MCP tool's `tools/list` response carries no such hint of its own, so a
    /// profile's bare `read: allow` otherwise never reaches an MCP-provided
    /// read-only tool — it falls through as an ungrouped literal name
    /// (`mcp__<server>__<tool>`). Annotating it here lets
    /// [`capability_index`] fold it into that fan-out. Speculative: a name with
    /// no matching registered tool is simply inert, so this can be set ahead of
    /// (or survive across) the server actually connecting.
    #[serde(default)]
    pub capabilities: HashMap<String, String>,
}

/// The resolved transport for one server — the `command` XOR `url` choice made
/// concrete, carrying only the fields that transport uses.
pub enum Transport {
    /// Spawn a subprocess and speak JSON-RPC over its stdio.
    Stdio {
        command: String,
        args: Vec<String>,
        env: HashMap<String, SecretString>,
    },
    /// `POST` JSON-RPC to a remote streamable-HTTP endpoint.
    Http {
        url: String,
        headers: HashMap<String, SecretString>,
    },
}

// Hand-written only because `SecretString` has no `PartialEq` (skutter's
// "skip the save if unchanged" needs value equality). Both sides are
// destructured without `..` so a new field is a compile error here.
impl PartialEq for McpServerConfig {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            command,
            args,
            env,
            url,
            headers,
            oauth,
            disabled,
            description,
            capabilities,
        } = self;
        let Self {
            command: o_command,
            args: o_args,
            env: o_env,
            url: o_url,
            headers: o_headers,
            oauth: o_oauth,
            disabled: o_disabled,
            description: o_description,
            capabilities: o_capabilities,
        } = other;
        command == o_command
            && args == o_args
            && secret::same(env, o_env)
            && url == o_url
            && secret::same(headers, o_headers)
            && oauth == o_oauth
            && disabled == o_disabled
            && description == o_description
            && capabilities == o_capabilities
    }
}

impl std::fmt::Debug for McpServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServerConfig")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &self.env)
            .field("url", &self.url.as_deref().map(secret::redact_url))
            .field("headers", &self.headers)
            .field("oauth", &self.oauth)
            .field("disabled", &self.disabled)
            .field("description", &self.description)
            .field("capabilities", &self.capabilities)
            .finish()
    }
}

impl McpServerConfig {
    /// Resolve the transport, enforcing the `command` XOR `url` rule.
    pub fn transport(&self) -> Result<Transport> {
        match (self.command.as_deref(), self.url.as_deref()) {
            (Some(command), None) => Ok(Transport::Stdio {
                command: command.to_string(),
                args: self.args.clone(),
                env: self.env.clone(),
            }),
            (None, Some(url)) => Ok(Transport::Http {
                url: url.to_string(),
                headers: self.headers.clone(),
            }),
            (Some(_), Some(_)) => {
                bail!("MCP server sets both `command` and `url` — pick one transport")
            }
            (None, None) => bail!("MCP server sets neither `command` nor `url`"),
        }
    }
}

/// Capability name (`read`/`write`/`call`) → the namespaced MCP tool names
/// (`mcp__<server>__<tool>`) annotated with it across every configured server
/// (#426); the capability names are validated against
/// `tool_names::CAPABILITIES`.
pub type McpCapabilityIndex = HashMap<String, Vec<String>>;

/// Build the [`McpCapabilityIndex`] from every server's `capabilities`
/// annotation in the given map (`servers` is typically `user_config.mcp`). An
/// unknown capability name is a loud config error, matching every other
/// `deny_unknown_fields` section — a typo'd capability should never silently
/// grade as an ungrouped literal tool. Does not require the server to
/// actually be connected: the resulting rules are resolved by tool *name*, so
/// an entry naming a tool the server doesn't (yet, or ever) expose is simply
/// inert.
pub fn capability_index(servers: &HashMap<String, McpServerConfig>) -> Result<McpCapabilityIndex> {
    let mut index: McpCapabilityIndex = HashMap::new();
    for (server, cfg) in servers {
        for (tool, capability) in &cfg.capabilities {
            if !tool_names::is_capability_name(capability) {
                bail!(
                    "MCP server `{server}` capability hint for tool `{tool}`: unknown \
                     capability `{capability}` (expected `read`, `write`, or `call`)"
                );
            }
            index
                .entry(capability.clone())
                .or_default()
                .push(tool::namespaced_tool_name(server, tool));
        }
    }
    for members in index.values_mut() {
        members.sort();
    }
    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use entanglement_core::ExposeSecret;

    #[test]
    fn parses_a_stdio_block() {
        let yaml = r#"
command: npx
args: ["-y", "@modelcontextprotocol/server-everything"]
env:
  FOO: bar
"#;
        let cfg: McpServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(cfg.command.as_deref(), Some("npx"));
        assert_eq!(
            cfg.args,
            vec!["-y", "@modelcontextprotocol/server-everything"]
        );
        assert_eq!(cfg.env.get("FOO").map(|s| s.expose_secret()), Some("bar"));
        assert!(!cfg.disabled);
        assert!(matches!(cfg.transport().unwrap(), Transport::Stdio { .. }));
    }

    #[test]
    fn parses_an_http_block() {
        let yaml = r#"
url: https://example.com/mcp
headers:
  Authorization: "Bearer xyz"
"#;
        let cfg: McpServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(cfg.url.as_deref(), Some("https://example.com/mcp"));
        match cfg.transport().unwrap() {
            Transport::Http { url, headers } => {
                assert_eq!(url, "https://example.com/mcp");
                assert_eq!(
                    headers.get("Authorization").map(|s| s.expose_secret()),
                    Some("Bearer xyz")
                );
            }
            _ => panic!("expected HTTP transport"),
        }
    }

    /// #1004: `Debug` shows the URL by origin and no header value.
    #[test]
    fn debug_redacts_the_url_and_header_values() {
        let yaml = "url: https://u:s3cr3t@srv.example/mcp/tok3n?k=s3cr3t\n\
                    headers: {Authorization: Bearer xyz}\n";
        let cfg: McpServerConfig = serde_yaml::from_str(yaml).unwrap();
        let shown = format!("{cfg:?}");
        for leak in ["s3cr3t", "tok3n", "/mcp", "xyz"] {
            assert!(!shown.contains(leak), "{leak} in {shown}");
        }
        assert!(shown.contains("https://srv.example"), "{shown}");
        assert!(shown.contains("Authorization"), "{shown}");
    }

    #[test]
    fn command_only_block_defaults_the_rest() {
        let cfg: McpServerConfig = serde_yaml::from_str("command: my-server").unwrap();
        assert!(cfg.args.is_empty());
        assert!(cfg.env.is_empty());
        assert!(!cfg.disabled);
    }

    #[test]
    fn both_transports_is_an_error() {
        let cfg: McpServerConfig =
            serde_yaml::from_str("command: x\nurl: https://example.com/mcp").unwrap();
        assert!(cfg.transport().is_err());
    }

    #[test]
    fn neither_transport_is_an_error() {
        let cfg: McpServerConfig = serde_yaml::from_str("disabled: false").unwrap();
        assert!(cfg.transport().is_err());
    }

    /// The `oauth.client_secret` a server config carries must never reach a
    /// log through `{:?}` of the whole config (#996).
    #[test]
    fn debug_redacts_the_oauth_client_secret() {
        let yaml = "url: https://example.com/mcp\noauth:\n  client_secret: s3cr3t-996\n";
        let cfg: McpServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(cfg.oauth.as_ref().unwrap().client_secret.is_some());
        assert!(!format!("{cfg:?}").contains("s3cr3t-996"));
        assert!(!format!("{cfg:#?}").contains("s3cr3t-996"));
    }

    /// Header and env *values* are credentials; their names stay visible for
    /// debugging (#997).
    #[test]
    fn debug_redacts_header_and_env_values() {
        let yaml = "url: https://example.com/mcp\nheaders:\n  Authorization: Bearer tok-997\n\
                    env:\n  API_KEY: key-997\n";
        let cfg: McpServerConfig = serde_yaml::from_str(yaml).unwrap();
        for rendered in [format!("{cfg:?}"), format!("{cfg:#?}")] {
            assert!(!rendered.contains("tok-997"), "{rendered}");
            assert!(!rendered.contains("key-997"), "{rendered}");
            assert!(rendered.contains("Authorization"), "{rendered}");
            assert!(rendered.contains("API_KEY"), "{rendered}");
        }
    }

    /// skutter rewrites `config.yml`'s `mcp:` section from this struct: the
    /// header/env values must come back byte-identical, not redacted.
    #[test]
    fn yaml_round_trip_keeps_header_and_env_values() {
        let yaml = "command: srv\nargs: []\nenv:\n  API_KEY: key-997\nurl: null\n\
                    headers:\n  X-Token: ${TOKEN}\ndisabled: false\ncapabilities: {}\n";
        let cfg: McpServerConfig = serde_yaml::from_str(yaml).unwrap();
        let written = serde_yaml::to_string(&cfg).unwrap();
        assert_eq!(written, yaml);
        let back: McpServerConfig = serde_yaml::from_str(&written).unwrap();
        assert_eq!(back, cfg);
    }

    #[test]
    fn equality_compares_header_and_env_values() {
        let with = |header: &str, env: &str| McpServerConfig {
            headers: [("X-Token".to_string(), header.into())].into(),
            env: [("KEY".to_string(), env.into())].into(),
            ..serde_yaml::from_str("command: srv").unwrap()
        };
        assert_eq!(with("a", "b"), with("a", "b"));
        assert_ne!(with("a", "b"), with("x", "b"));
        assert_ne!(with("a", "b"), with("a", "x"));
    }

    #[test]
    fn unknown_field_is_a_loud_error() {
        assert!(serde_yaml::from_str::<McpServerConfig>("command: x\ntyop: 1").is_err());
    }
}
