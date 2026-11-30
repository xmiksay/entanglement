//! The internal tool index the TUI `/tools` view browses: every host tool,
//! runtime-owned pseudo-tool, skill,
//! and MCP server of the session's scope (its tools when connected), each
//! with a kind label. Built fresh per call from live state — never cached.

use crate::mcp::ServerRow;
use crate::skills::SkillRegistry;
use crate::tools::ToolRegistry;

use super::runtime_owned_specs;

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
/// `rhai`) run to several paragraphs.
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
/// server's tools carry their own descriptions.
pub fn index_rows(
    registry: &ToolRegistry,
    mcp: &[ServerRow],
    skills: &SkillRegistry,
) -> Vec<IndexRow> {
    let mut rows = Vec::new();
    for spec in registry
        .specs()
        .into_iter()
        .chain(runtime_owned_specs(registry))
    {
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
        let rows = index_rows(&registry, &[kb, gh], &SkillRegistry::default());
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
}
