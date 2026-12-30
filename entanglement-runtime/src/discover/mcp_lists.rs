//! `list_mcp` and `mcp_tools` (ADR-0226): the MCP half of discovery.
//!
//! Both resolve through the session's MCP scope (#941): a session sees its
//! scope's servers only. `list_mcp` never connects anything — it lists each
//! server with its state and, when connected, its tool names. `mcp_tools(name)`
//! is a read of one server's tool catalog — every tool with its JSON schema
//! and one `mcp {...}` call line, the MCP counterpart of `load_skill` — plus
//! the tool's script name (`mcp::<server>::<tool>`, ADR-0227). MCP has no
//! offline catalog, so the first read of a server connects it for its scope
//! (an implementation detail; the call through `mcp` is what gets graded).

use std::sync::Mutex;

use entanglement_core::{SessionId, ToolSpec};
use serde::Deserialize;
use serde_json::json;

use crate::mcp::tool::{namespaced_tool_name, owning_server};
use crate::mcp::{unknown_server_decline, McpScopes, ServerRow};
use crate::tool_advertising::DeliveredSchemas;
use crate::tools::SharedRegistry;

/// Everything the MCP discovery pair reads, borrowed from the ladder.
pub struct McpSources<'a> {
    pub registry: &'a SharedRegistry,
    pub scopes: Option<&'a McpScopes>,
    pub delivered: &'a Mutex<DeliveredSchemas>,
    /// Whether the executor serves `script` (#1029): off, nothing names a
    /// tool's script spelling.
    pub script: bool,
}

const CALL_HINT: &str =
    "Call a tool by calling the `mcp` tool with {\"server\": \"<server>\", \"tool\": \"<tool>\", \"args\": {...}}; \
     mcp_tools {\"name\": \"<server>\"} shows a server's tools with their schemas";

/// [`CALL_HINT`]'s tail while `script` is served.
const SCRIPT_HINT: &str = "; a script calls mcp::<server>::<tool>(#{...}) instead";

/// `list_mcp`: one line per server of the session's scope.
pub fn list_mcp(src: &McpSources<'_>, session: &SessionId) -> String {
    render_list(
        &src.scopes.map(|s| s.rows(session)).unwrap_or_default(),
        src.script,
    )
}

fn render_list(rows: &[ServerRow], script: bool) -> String {
    if rows.is_empty() {
        return "No MCP servers are configured.".to_string();
    }
    let tail = if script { SCRIPT_HINT } else { "" };
    let mut out = format!("MCP servers — {CALL_HINT}{tail}.");
    for row in rows {
        let description = row
            .description
            .as_deref()
            .map(|d| format!(" — {d}"))
            .unwrap_or_default();
        let state = if row.connected {
            "connected".to_string()
        } else if row.auth_required {
            format!("auth required — the user can run /mcp connect {}", row.name)
        } else {
            "available".to_string()
        };
        out.push_str(&format!("\n  {}{description} [{state}]", row.name));
        let prefix = namespaced_tool_name(&row.name, "");
        if row.connected {
            let short: Vec<&str> = row
                .tools
                .iter()
                .map(|t| t.name.strip_prefix(&prefix).unwrap_or(&t.name))
                .collect();
            out.push_str(&format!("\n    tools: {}", short.join(", ")));
        }
    }
    out
}

#[derive(Deserialize)]
struct NameInput {
    name: String,
}

/// `mcp_tools(name)`: `(reply, is_error)`. Connects the server for the
/// session's scope first if it is not connected yet.
pub async fn mcp_tools(src: &McpSources<'_>, session: &SessionId, input: &str) -> (String, bool) {
    let server = match serde_json::from_str::<NameInput>(input) {
        Ok(NameInput { name }) if !name.is_empty() => name,
        _ => {
            return (
                "mcp_tools expects {\"name\": \"<server>\"} — a server name from list_mcp"
                    .to_string(),
                true,
            )
        }
    };
    let prefix = namespaced_tool_name(&server, "");
    let Some(scopes) = src.scopes else {
        return (unknown_server_decline(&server), true);
    };
    let rows = scopes.rows(session);
    let servers: Vec<String> = rows.iter().map(|r| r.name.clone()).collect();
    let Some(row) = rows.into_iter().find(|r| r.name == server) else {
        return (unknown_server_decline(&server), true);
    };
    let base = src
        .registry
        .read()
        .expect("tool registry lock poisoned")
        .clone();
    let specs = match scopes
        .overlay_registry_for_call(session, base, &prefix)
        .await
    {
        Ok(reg) => owned_specs(reg.specs(), &servers, &server),
        Err(msg) => return (msg, true),
    };
    let mut delivered = src
        .delivered
        .lock()
        .expect("delivered-schema mutex poisoned");
    for spec in &specs {
        delivered.mark(session, &spec.name);
    }
    (
        render_tools(
            &server,
            row.description.as_deref(),
            &specs,
            &prefix,
            src.script.then_some(servers.as_slice()),
        ),
        false,
    )
}

/// The specs whose owning server among `servers` is `server` — by the shared
/// longest-prefix rule, so `gh`'s read never lists (or marks delivered) a
/// `gh__enterprise` server's tools.
fn owned_specs(specs: Vec<ToolSpec>, servers: &[String], server: &str) -> Vec<ToolSpec> {
    let mut owned: Vec<ToolSpec> = specs
        .into_iter()
        .filter(|s| owning_server(servers.iter().map(String::as_str), &s.name) == Some(server))
        .collect();
    owned.sort_by(|a, b| a.name.cmp(&b.name));
    owned
}

/// One server's catalog: per tool its description, its schema, and a call
/// line with a minimal valid `args` — the shape #826 measured at 100 % on
/// every GLM model. `servers` plans each tool's script name; `None` (no
/// `script` served, #1029) lists none.
fn render_tools(
    server: &str,
    description: Option<&str>,
    specs: &[ToolSpec],
    prefix: &str,
    servers: Option<&[String]>,
) -> String {
    let about = description.map(|d| format!(" ({d})")).unwrap_or_default();
    if specs.is_empty() {
        return format!("MCP server `{server}`{about} exposes no tools.");
    }
    let mut out = format!("MCP server `{server}`{about} — tools:");
    let tools: Vec<(String, String)> = specs
        .iter()
        .map(|s| {
            let short = s.name.strip_prefix(prefix).unwrap_or(&s.name);
            (server.to_string(), short.to_string())
        })
        .collect();
    let names = servers.map(|servers| ScriptNames::plan(servers, &tools));
    for spec in specs {
        let tool = spec.name.strip_prefix(prefix).unwrap_or(&spec.name);
        let example = crate::arg_validate::minimal_example(&spec.schema);
        // Spelled out rather than `json!` so the key order reads server,
        // tool, args — serde_json would sort them.
        let call = format!(
            "mcp {{\"server\": {}, \"tool\": {}, \"args\": {example}}}",
            json!(server),
            json!(tool),
        );
        // Signature first, schema second (#826: signature-only listings were
        // the more accurate shape), with the mapped script name (ADR-0227).
        out.push_str(&format!(
            "\n\n- {tool}: {}{}\n  call as: {call}\n  schema: {}",
            spec.description,
            names
                .as_ref()
                .map(|n| n.line(server, tool, &example))
                .unwrap_or_default(),
            spec.schema
        ));
    }
    out
}

/// The `in script:` lines, from the one naming pass script namespaces are
/// registered with — a tool that lost a collision is listed without a script
/// name rather than under one that reaches another tool.
struct ScriptNames(std::collections::HashMap<(String, String), crate::script_ident::ScriptName>);

impl ScriptNames {
    fn plan(servers: &[String], tools: &[(String, String)]) -> Self {
        // The listed server may be missing from `servers` (a race with a
        // removal); it still claims its own segment.
        let mut servers = servers.to_vec();
        servers.extend(tools.first().map(|(s, _)| s.clone()));
        Self(crate::script_ident::plan_mcp(&servers, tools))
    }

    fn line(&self, server: &str, tool: &str, example: &serde_json::Value) -> String {
        match self.0.get(&(server.to_string(), tool.to_string())) {
            Some(crate::script_ident::ScriptName::Path(path)) => format!(
                "\n  in a script: {path}({}).await",
                crate::script_ident::script_literal(example)
            ),
            Some(other) => format!("\n  in a script: {}", other.listing("mcp(...)")),
            None => String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, connected: bool, tools: &[&str]) -> ServerRow {
        ServerRow {
            name: name.into(),
            description: Some(format!("{name} things")),
            transport: "http".into(),
            connected,
            tools: tools
                .iter()
                .map(|t| crate::mcp::ServerTool {
                    name: t.to_string(),
                    description: String::new(),
                })
                .collect(),
            oauth: false,
            auth_required: false,
        }
    }

    #[test]
    fn list_shows_state_and_live_tool_names() {
        let mut locked = row("remote", false, &[]);
        locked.auth_required = true;
        let rows = [
            row("gh", true, &["mcp__gh__search", "mcp__gh__read"]),
            row("kb", false, &[]),
            locked,
            row("new", false, &[]),
        ];
        let out = render_list(&rows, true);
        assert!(
            out.starts_with("MCP servers — Call a tool by calling the `mcp` tool with"),
            "{out}"
        );
        assert!(
            out.contains("gh — gh things [connected]\n    tools: search, read"),
            "{out}"
        );
        assert!(out.contains("kb — kb things [available]"), "{out}");
        assert!(
            !out.contains("kb — kb things [available]\n    tools"),
            "{out}"
        );
        assert!(
            out.contains(
                "remote — remote things [auth required — the user can run /mcp connect remote]"
            ),
            "{out}"
        );
        assert!(out.contains("new — new things [available]"), "{out}");
        assert!(
            !out.contains("new — new things [available]\n    tools"),
            "{out}"
        );
        assert_eq!(render_list(&[], true), "No MCP servers are configured.");
    }

    #[test]
    fn a_servers_read_never_lists_a_nested_named_servers_tools() {
        let specs = ["mcp__gh__search", "mcp__gh__enterprise__audit", "read"]
            .map(|n| ToolSpec::new(n, "d"))
            .to_vec();
        let servers = vec!["gh".to_string(), "gh__enterprise".to_string()];
        let names = |v: Vec<ToolSpec>| v.into_iter().map(|s| s.name).collect::<Vec<_>>();
        assert_eq!(
            names(owned_specs(specs.clone(), &servers, "gh")),
            ["mcp__gh__search"]
        );
        assert_eq!(
            names(owned_specs(specs, &servers, "gh__enterprise")),
            ["mcp__gh__enterprise__audit"]
        );
    }

    #[test]
    fn tools_render_schema_and_a_valid_mcp_call_line() {
        let spec = ToolSpec::with_schema(
            "mcp__gh__search",
            "search issues",
            json!({"type": "object", "properties": {"q": {"type": "string"}}, "required": ["q"]}),
        );
        let out = render_tools("gh", Some("GitHub"), &[spec], "mcp__gh__", Some(&[]));
        assert!(
            out.starts_with("MCP server `gh` (GitHub) — tools:"),
            "{out}"
        );
        assert!(
            out.contains(
                "- search: search issues\n  in a script: mcp::gh::search(#{q: \"example\"}).await"
            ),
            "{out}"
        );
        assert!(
            out.contains(
                r#"call as: mcp {"server": "gh", "tool": "search", "args": {"q":"example"}}"#
            ),
            "{out}"
        );
        assert!(out.contains("\n  schema: {"), "schema comes last: {out}");
        // A reserved-word tool shows its mapped script name (ADR-0227).
        {
            let call = ToolSpec::with_schema("mcp__my-gh__match", "d", json!({"type": "object"}));
            let out = render_tools("my-gh", None, &[call], "mcp__my-gh__", Some(&[]));
            assert!(
                out.contains("in a script: mcp::my_gh::match_(#{}).await"),
                "{out}"
            );
            // A collision lists the loser without a script name, naming the
            // winner — the same plan the script namespaces use.
            let specs = ["delete.item", "delete-item"].map(|t| {
                ToolSpec::with_schema(format!("mcp__s__{t}"), "d", json!({"type": "object"}))
            });
            let out = render_tools("s", None, &specs, "mcp__s__", Some(&["s".to_string()]));
            assert!(
                out.contains("in a script: mcp::s::delete_item(#{}).await"),
                "{out}"
            );
            assert!(
                out.contains(
                    "in a script: no script name (collides with `mcp__s__delete-item`) — use mcp(...)"
                ),
                "{out}"
            );
        }
        assert_eq!(
            render_tools("gh", None, &[], "mcp__gh__", Some(&[])),
            "MCP server `gh` exposes no tools."
        );
    }

    /// #1029: with `script` off neither the roster nor a catalog names a
    /// script spelling.
    #[test]
    fn without_script_nothing_names_a_script() {
        let rows = [row("gh", true, &["mcp__gh__search"])];
        let list = render_list(&rows, false);
        assert!(
            list.contains("shows a server's tools with their schemas."),
            "{list}"
        );
        assert!(!list.contains("a script"), "{list}");
        let spec = ToolSpec::with_schema("mcp__gh__search", "d", json!({"type": "object"}));
        let out = render_tools("gh", None, &[spec], "mcp__gh__", None);
        assert!(out.contains("call as: mcp {"), "{out}");
        assert!(!out.contains("in a script"), "{out}");
    }
}
