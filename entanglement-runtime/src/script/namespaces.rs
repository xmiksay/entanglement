//! The per-run generated namespaces (ADR-0227, async since #1019):
//! `mcp::<server>::<tool>(#{…}).await` for every MCP tool the session can
//! see, host `<ns>::<fn>(#{…}).await` namespaces, and the `skill::<skill>`
//! modules every skill's `lib.rn` becomes ([`skill_source`]). Generated from
//! the session's MCP scope
//! at launch — a server's tools are there once it is connected (the launch
//! connects the servers the script names, [`super::mcp_launch`]; `mcp_tools`
//! or an `mcp(...)` call connects one too); each MCP call is graded under its
//! real registered `mcp__<server>__<tool>` name at the seam. Names come from
//! the shared [`plan_mcp`]/
//! [`plan_skills`] pass the listings use too, so a colliding (skipped) entry
//! is never listed under a name that reaches another tool.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use rune::runtime::Value;
use rune::{ContextError, Module};

use crate::host_ns::ScriptBinding;
use crate::script_ident::{plan_mcp, plan_skills, script_ident, ScriptName};
use crate::skills::SkillRegistry;
use crate::tool_runner::Dispatcher;

use super::bridge::Bridge;
use super::failure::Error;
use super::value::to_json;

/// One MCP tool a script may call.
#[derive(Clone)]
pub(super) struct McpEntry {
    /// The server's configured name.
    server: String,
    /// The tool's registered short name (what `mcp_tools` lists).
    tool: String,
    /// `mcp__<server>__<tool>` — what the seam grades and runs.
    registered: String,
}

/// Every server the session can see plus the MCP tools it can call: its
/// scope's connected servers' tools.
pub(super) struct McpView {
    pub(super) servers: Vec<String>,
    entries: Vec<McpEntry>,
}

impl McpView {
    /// Whether a connected server's tools sit under `mcp::<seg>`.
    pub(super) fn connected_segment(&self, seg: &str) -> bool {
        self.entries.iter().any(|e| script_ident(&e.server) == seg)
    }

    /// `servers` with these `(server, tool)` entries.
    #[cfg(test)]
    pub(super) fn for_test_tools(servers: &[&str], tools: &[(&str, &str)]) -> Self {
        let mut servers: Vec<String> = servers.iter().map(|s| s.to_string()).collect();
        servers.dedup();
        McpView {
            servers,
            entries: tools
                .iter()
                .map(|(s, t)| McpEntry {
                    server: s.to_string(),
                    tool: t.to_string(),
                    registered: entanglement_core::mcp_tool_name(s, t),
                })
                .collect(),
        }
    }

    /// `servers`, of which `connected` hold one tool `t` each.
    #[cfg(test)]
    pub(super) fn for_test(servers: &[&str], connected: &[&str]) -> Self {
        McpView {
            servers: servers.iter().map(|s| s.to_string()).collect(),
            entries: connected
                .iter()
                .map(|s| McpEntry {
                    server: s.to_string(),
                    tool: "t".into(),
                    registered: entanglement_core::mcp_tool_name(s, "t"),
                })
                .collect(),
        }
    }
}

pub(super) fn mcp_entries(d: &Dispatcher) -> McpView {
    entries_from(
        d.mcp_scopes
            .as_ref()
            .map(|s| s.rows(&d.session))
            .unwrap_or_default(),
    )
}

/// [`mcp_entries`] over explicit rows.
fn entries_from(rows: Vec<crate::mcp::ServerRow>) -> McpView {
    let servers = rows.iter().map(|r| r.name.clone()).collect();
    let mut out = Vec::new();
    for row in rows {
        let prefix = entanglement_core::mcp_tool_name(&row.name, "");
        for registered in row.tools.iter().map(|t| &t.name) {
            let tool = registered.strip_prefix(&prefix).unwrap_or(registered);
            out.push(McpEntry {
                registered: registered.clone(),
                server: row.name.clone(),
                tool: tool.to_string(),
            });
        }
    }
    McpView {
        servers,
        entries: out,
    }
}

/// One function in a host namespace.
#[derive(Clone)]
pub(super) struct HostEntry {
    /// The namespace name (e.g. `infra`).
    pub ns: String,
    /// The function name (e.g. `page_edit`).
    pub fn_name: String,
    /// The registered backing tool (e.g. `invoke`).
    pub tool: String,
}

/// The `mcp::<server>` and host `<ns>` modules of one run. Each function
/// takes one argument map — Rune has no overloading, so an argument-less
/// tool is called with `#{}`. `taken` holds the tool bindings' paths: a
/// host function whose path one of them (or an earlier host function —
/// `page-edit` and `page_edit` meet at one identifier) already claims is
/// skipped with a warning, as a colliding tool binding is — a duplicate
/// would fail the whole context, and every script with it.
pub(super) fn modules(
    bridge: &Bridge,
    mcp: &McpView,
    host_entries: &[HostEntry],
    taken: &[(String, ScriptBinding)],
) -> Result<Vec<Module>, ContextError> {
    let pairs: Vec<(String, String)> = mcp
        .entries
        .iter()
        .map(|e| (e.server.clone(), e.tool.clone()))
        .collect();
    let plan = plan_mcp(&mcp.servers, &pairs);
    // server segment → its module
    let mut modules: BTreeMap<String, Module> = BTreeMap::new();
    for entry in &mcp.entries {
        let path = match &plan[&(entry.server.clone(), entry.tool.clone())] {
            ScriptName::Path(path) => path.clone(),
            ScriptName::Collides(other) => {
                tracing::warn!(tool = %entry.registered, "no script name: collides with {other}");
                continue;
            }
        };
        let Some((server_path, tool_id)) = path.rsplit_once("::") else {
            continue;
        };
        let Some(server_id) = server_path.strip_prefix("mcp::") else {
            continue;
        };
        let (server_id, tool_id) = (server_id.to_string(), tool_id.to_string());
        let module = match modules.entry(server_id.clone()) {
            std::collections::btree_map::Entry::Occupied(m) => m.into_mut(),
            std::collections::btree_map::Entry::Vacant(v) => {
                v.insert(Module::with_crate_item("mcp", [server_id.as_str()])?)
            }
        };
        let (b, name) = (bridge.clone(), entry.registered.clone());
        module
            .function(tool_id.as_str(), move |args: Value| {
                call(&b, &name, path.clone(), args, |args| args)
            })
            .build()?;
    }
    // Host namespaces (ADR-0249): `<ns>::<fn>(#{...})` dispatches to the
    // backing tool with `{"tool": "<fn>", "args": {...}}`.
    let mut host_modules: BTreeMap<String, Module> = BTreeMap::new();
    let mut claimed: BTreeSet<String> = taken.iter().map(|(_, b)| b.path.to_string()).collect();
    for entry in host_entries {
        let ns_id = script_ident(&entry.ns);
        if super::context::LIBRARY_MODULES.contains(&ns_id.as_str()) {
            tracing::warn!(ns = %entry.ns, "host namespace skipped: a library module's name");
            continue;
        }
        let fn_id = script_ident(&entry.fn_name);
        if !claimed.insert(format!("{ns_id}::{fn_id}")) {
            tracing::warn!(
                ns = %entry.ns,
                function = %entry.fn_name,
                "host namespace function skipped: `{ns_id}::{fn_id}` is taken"
            );
            continue;
        }
        let module = match host_modules.entry(ns_id.clone()) {
            std::collections::btree_map::Entry::Occupied(m) => m.into_mut(),
            std::collections::btree_map::Entry::Vacant(v) => v.insert(Module::with_crate(&ns_id)?),
        };
        let (b, tool, fn_name) = (bridge.clone(), entry.tool.clone(), entry.fn_name.clone());
        let path = format!("{ns_id}::{fn_id}");
        module
            .function(fn_id.as_str(), move |args: Value| {
                let fn_name = fn_name.clone();
                call(
                    &b,
                    &tool,
                    path.clone(),
                    args,
                    move |args| serde_json::json!({ "tool": fn_name, "args": args }),
                )
            })
            .build()?;
    }
    Ok(modules
        .into_values()
        .chain(host_modules.into_values())
        .collect())
}

/// One namespace call: the argument map, shaped by `wrap`, as the tool's
/// JSON input; resolves to the tool's text.
fn call(
    bridge: &Bridge,
    tool: &str,
    path: String,
    args: Value,
    wrap: impl FnOnce(serde_json::Value) -> serde_json::Value,
) -> impl Future<Output = Result<String, Error>> {
    let input = match to_json(&args) {
        Ok(serde_json::Value::Object(map)) => Ok(wrap(serde_json::Value::Object(map))),
        Ok(serde_json::Value::Null) => Ok(wrap(serde_json::json!({}))),
        Ok(_) => Err(Error::invalid(format!(
            "{path}: pass the arguments as a map, #{{name: value}}"
        ))),
        Err(e) => Err(e.into_error(&format!("{path}: arguments: "))),
    };
    let input = input.and_then(|json| bridge.queue(json));
    let (bridge, tool) = (bridge.clone(), tool.to_string());
    async move { bridge.call(&tool, Some(path), input?, None).await }
}

/// The skill libs `script` calls as one `skill` module source, appended to
/// the run's script (#1019): `mod skill { pub mod <ns> { … } }`. Items are
/// hoisted, so the script's own lines keep their numbers. Only the libs the
/// script reaches ([`super::mcp_launch::references`]) go in: Rune compiles
/// every function it is given, so one lib naming an item this run lacks (an
/// unconnected `mcp::…` server, a head's missing binding) would otherwise
/// fail every script. A lib that calls another skill gets
/// `use crate::skill;` — inside `skill::<ns>` a bare `skill::other::f()`
/// would otherwise resolve relative to the lib.
pub(super) fn skill_source(skills: &SkillRegistry, called: &BTreeSet<String>) -> String {
    let with_lib: Vec<String> = skills
        .iter()
        .filter(|s| s.lib.is_some())
        .map(|s| s.name.clone())
        .collect();
    if with_lib.is_empty() {
        return String::new();
    }
    let plan = plan_skills(&with_lib);
    let mut out = String::new();
    for skill in skills.iter() {
        let Some(lib) = &skill.lib else { continue };
        match &plan[&skill.name] {
            ScriptName::Path(ns) => {
                let id = ns.trim_start_matches("skill::");
                if !called.contains(id) && !called.contains(super::mcp_launch::ANY) {
                    continue;
                }
                let uses = if lib.source.contains("skill::") {
                    "use crate::skill;\n"
                } else {
                    ""
                };
                out.push_str(&format!("pub mod {id} {{\n{uses}{}\n}}\n", lib.source));
            }
            ScriptName::Collides(other) => {
                tracing::warn!(skill = %skill.name, "no script namespace: collides with {other}")
            }
        };
    }
    if out.is_empty() {
        return out;
    }
    format!("\nmod skill {{\n{out}}}\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::tests::Harness;

    fn row(name: &str, connected: bool, tools: &[&str]) -> crate::mcp::ServerRow {
        crate::mcp::ServerRow {
            name: name.into(),
            description: None,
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

    /// A connected server lists its registered tools under their short
    /// names; an unconnected one lists none, but still claims its segment.
    #[test]
    fn entries_come_from_connected_tools_only() {
        let rows = || vec![row("gh", true, &["mcp__gh__search"]), row("kb", false, &[])];
        let view = entries_from(rows());
        assert_eq!(view.servers, vec!["gh", "kb"]);
        assert_eq!(view.entries.len(), 1);
        assert_eq!(view.entries[0].registered, "mcp__gh__search");
        assert_eq!(view.entries[0].tool, "search");
    }

    /// The listing and the registration come from one plan: every listed
    /// path reaches exactly the tool it is listed for, and a tool listed as
    /// colliding is reachable under no name of its own.
    #[tokio::test]
    async fn listing_and_registration_agree_under_collision() {
        let tools = [
            ("s", "delete.item"),
            ("s", "delete-item"),
            ("s", "t_2fa"),
            ("s", "2fa"),
        ];
        let h = Harness {
            mcp: McpView::for_test_tools(&["s"], &tools),
            ..Harness::default()
        };
        let pairs: Vec<(String, String)> = tools
            .iter()
            .map(|(s, t)| (s.to_string(), t.to_string()))
            .collect();
        let plan = plan_mcp(&["s".to_string()], &pairs);
        let mut listed = 0;
        for (server, tool) in tools {
            let registered = entanglement_core::mcp_tool_name(server, tool);
            match &plan[&(server.to_string(), tool.to_string())] {
                ScriptName::Path(path) => {
                    listed += 1;
                    let ran = h
                        .run(&format!("{path}(#{{}}).await?"), |t, _| Ok(t.to_string()))
                        .await;
                    assert_eq!(ran.result.unwrap(), format!("{registered:?}"), "{path}");
                }
                ScriptName::Collides(other) => {
                    assert_ne!(other, &format!("`{registered}`"));
                }
            }
        }
        assert_eq!(listed, 2, "one winner per colliding pair");
    }
}
