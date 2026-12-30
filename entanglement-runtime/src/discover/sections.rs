//! The internal tool index the TUI `/tools` view browses: every host tool,
//! runtime-owned pseudo-tool, skill,
//! and MCP server of the session's scope (its tools when connected), each
//! with a kind label. Built fresh per call from live state — never cached.

use entanglement_core::ToolSpec;

use crate::mcp::ServerRow;
use crate::request_mode::ServedRequestMode;
use crate::skills::SkillRegistry;
use crate::tools::ToolRegistry;

use super::{registry_specs, runtime_owned_specs};

/// One index row. `pub`, not `pub(crate)`: the TUI lives in the `skutter`
/// crate.
pub struct IndexRow {
    pub name: String,
    pub description: String,
    pub source: String,
    /// `"tool"` | `"mcp"` | `"skill"`.
    pub kind: &'static str,
}

/// First line of a description — some host-tool descriptions (`bash`,
/// `script`) run to several paragraphs.
fn one_line(description: &str) -> String {
    description.lines().next().unwrap_or_default().to_string()
}

fn row(name: String, description: &str, source: String, kind: &'static str) -> IndexRow {
    IndexRow {
        name,
        description: one_line(description),
        source,
        kind,
    }
}

/// The full index, name-sorted within each source. `mcp` is the session's
/// scope rows ([`McpScopes::rows`][crate::mcp::McpScopes::rows]); a connected
/// server's tools carry their own descriptions. `request_mode` is the spec
/// the executor serves — `None` hides the tool, as it is then neither
/// advertised nor served (ADR-0267); `script` is whether the executor
/// serves `script` — off, neither it nor any script text is listed (#1029).
/// `routes` are the executor's own routes
/// ([`route_specs`](crate::tool_runner::ToolExecutorBuilder::route_specs)):
/// they win over a same-named spec, as on the surface, so an overridden
/// `list_skills`/`load_skill` description is what the index shows (#1022).
pub fn index_rows(
    registry: &ToolRegistry,
    routes: &[ToolSpec],
    mcp: &[ServerRow],
    skills: &SkillRegistry,
    request_mode: Option<ServedRequestMode>,
    script: bool,
) -> Vec<IndexRow> {
    let mut rows = Vec::new();
    // First in, first kept: the stable sort + dedup below keep a route's row.
    let specs = routes
        .iter()
        .cloned()
        .chain(registry_specs(registry))
        .chain(runtime_owned_specs(registry, request_mode, script));
    for spec in specs {
        if spec.name.starts_with("mcp__") {
            continue; // listed per server below
        }
        rows.push(row(
            spec.name,
            &spec.description,
            "built-in".to_string(),
            "tool",
        ));
    }
    for server in mcp {
        let source = format!("mcp:{}", server.name);
        if server.connected {
            for tool in &server.tools {
                rows.push(row(
                    tool.name.clone(),
                    &tool.description,
                    source.clone(),
                    "mcp",
                ));
            }
        } else {
            let description = server
                .description
                .clone()
                .unwrap_or_else(|| "MCP server (not connected yet)".to_string());
            rows.push(row(server.name.clone(), &description, source, "mcp"));
        }
    }
    for d in skills.disclosures() {
        rows.push(row(d.name, &d.description, "skill".to_string(), "skill"));
    }
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    rows.dedup_by(|a, b| a.name == b.name);
    rows
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use async_trait::async_trait;

    use super::*;
    use crate::tools::Tool;

    struct Fake(&'static str);
    #[async_trait]
    impl Tool for Fake {
        fn name(&self) -> Cow<'static, str> {
            Cow::Borrowed(self.0)
        }
        fn description(&self) -> &str {
            "first line\nsecond line"
        }
        async fn run(&self, _input: &str) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    #[test]
    fn rows_are_classified_by_source_and_unconnected_servers_get_one_row() {
        let mut registry = ToolRegistry::new();
        registry.register(Fake("glob"));
        let kb = ServerRow {
            name: "kb".into(),
            description: None,
            transport: "http".into(),
            connected: false,
            tools: vec![],
            oauth: false,
            auth_required: false,
        };
        let gh = ServerRow {
            name: "gh".into(),
            description: Some("GitHub".into()),
            connected: true,
            tools: vec![crate::mcp::ServerTool {
                name: "mcp__gh__search".into(),
                description: "search issues".into(),
            }],
            ..kb.clone()
        };
        let rows = index_rows(
            &registry,
            &[],
            &[kb, gh],
            &SkillRegistry::default(),
            Some(ServedRequestMode::builtin()),
            true,
        );
        let kind = |name: &str| rows.iter().find(|r| r.name == name).map(|r| r.kind);
        assert_eq!(kind("glob"), Some("tool"));
        assert_eq!(kind("list_mcp"), Some("tool"));
        assert_eq!(kind("kb"), Some("mcp"));
        let glob = rows.iter().find(|r| r.name == "glob").unwrap();
        assert_eq!(glob.description, "first line");
        // A connected server's tool carries its own description, not the
        // server's.
        let search = rows.iter().find(|r| r.name == "mcp__gh__search").unwrap();
        assert_eq!(
            (search.description.as_str(), search.source.as_str()),
            ("search issues", "mcp:gh")
        );
    }

    /// ADR-0267: a `request_mode` the executor does not serve is not
    /// indexed, not even as a registered tool of its name.
    #[test]
    fn an_unserved_request_mode_is_not_indexed() {
        let mut registry = ToolRegistry::new();
        let skills = SkillRegistry::default();
        let has = |rows: Vec<IndexRow>| rows.iter().any(|r| r.name == "request_mode");
        let served = Some(ServedRequestMode::builtin());
        assert!(has(index_rows(&registry, &[], &[], &skills, served, true)));
        assert!(!has(index_rows(&registry, &[], &[], &skills, None, true)));
        registry.register(Fake("request_mode"));
        assert!(!has(index_rows(&registry, &[], &[], &skills, None, true)));
    }

    /// ADR-0267: served, the one `request_mode` row is the served spec's,
    /// never a registered tool of that name the executor would not run.
    #[test]
    fn a_served_request_mode_row_is_the_served_spec() {
        let mut registry = ToolRegistry::new();
        registry.register(Fake("request_mode"));
        let served = ServedRequestMode::builtin();
        let rows = index_rows(
            &registry,
            &[],
            &[],
            &SkillRegistry::default(),
            Some(served.clone()),
            true,
        );
        let mode: Vec<_> = rows.iter().filter(|r| r.name == "request_mode").collect();
        assert_eq!(mode.len(), 1, "one request_mode row");
        assert_eq!(mode[0].description, one_line(&served.spec().description));
    }

    /// #1029: the index lists `script` only while the executor serves it.
    #[test]
    fn script_is_indexed_only_when_served() {
        let registry = ToolRegistry::new();
        let skills = SkillRegistry::default();
        let has = |script| {
            index_rows(&registry, &[], &[], &skills, None, script)
                .iter()
                .any(|r| r.name == "script")
        };
        assert!(has(true));
        assert!(!has(false));
    }

    /// #1022: an executor route (an overridden `list_skills`, a served
    /// `load_skill`, `agent`) is indexed under its own description, ahead
    /// of a registered or runtime-owned spec of the same name.
    #[test]
    fn a_route_wins_over_a_same_named_spec() {
        let mut registry = ToolRegistry::new();
        registry.register(Fake("load_skill"));
        let route = |name: &str, text: &str| {
            ToolSpec::with_schema(name, text, serde_json::json!({"type": "object"}))
        };
        let routes = [
            route("list_skills", "Skill roster."),
            route("load_skill", "Open a playbook."),
            route("agent", "Spawn one."),
        ];
        let rows = index_rows(
            &registry,
            &routes,
            &[],
            &SkillRegistry::default(),
            None,
            true,
        );
        for (name, text) in [
            ("list_skills", "Skill roster."),
            ("load_skill", "Open a playbook."),
            ("agent", "Spawn one."),
        ] {
            let hits: Vec<_> = rows.iter().filter(|r| r.name == name).collect();
            assert_eq!(hits.len(), 1, "one {name} row");
            assert_eq!(hits[0].description, text);
        }
    }
}
