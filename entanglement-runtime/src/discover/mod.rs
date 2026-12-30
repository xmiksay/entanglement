//! Discovery (ADR-0226): six plain, read-only catalog tools — `list_agents`,
//! `list_models`, `list_skills`, `load_skill`, `list_mcp`, `mcp_tools` — each
//! with no argument or one `name`, all `Capability::Control` (never graded,
//! the `poll` pattern), plus the `mcp {server, tool, args}` envelope that is
//! the only way to call an MCP tool. `load_skill` is a registry tool
//! (`crate::skills`); the other five and the envelope are runtime-owned
//! pseudo-tools whose specs live here.
//!
//! [`lists`] renders the static rosters, [`mcp_lists`] the MCP pair (which
//! may connect a server), [`sections`] the internal index the TUI `/tools`
//! view browses, [`pending`] the spawn sub-tree walk.

mod lists;
mod mcp_lists;
mod pending;
mod sections;

pub(crate) use lists::libraries_list;
pub use lists::{agents_list, models_list, skills_list};
pub use mcp_lists::{list_mcp, mcp_tools, McpSources};
pub(crate) use pending::subtree_sessions;
pub use sections::{index_rows, IndexRow};

use entanglement_core::ToolSpec;
use serde_json::{json, Value};

use crate::tool_names::{
    LIST_AGENTS_TOOL, LIST_MCP_TOOL, LIST_MODELS_TOOL, LIST_SKILLS_TOOL, MCP_TOOL, MCP_TOOLS_TOOL,
};

/// A spec rendered as JSON — the same three fields a native `<tools>` entry
/// carries, no reformatting. Shared by `mcp_tools` and the arg-validate
/// decline so both show one rendering.
pub(crate) fn spec_to_json(spec: &ToolSpec) -> Value {
    json!({
        "name": spec.name,
        "description": spec.description,
        "schema": spec.schema,
    })
}

fn no_args(name: &str, description: &str) -> ToolSpec {
    ToolSpec::with_schema(
        name,
        description,
        json!({ "type": "object", "properties": {} }),
    )
}

pub fn list_agents_spec() -> ToolSpec {
    no_args(
        LIST_AGENTS_TOOL,
        "List the agents you can start with agent or message with agent_send: \
         name, description, and model pin of each.",
    )
}

pub fn list_models_spec() -> ToolSpec {
    no_args(
        LIST_MODELS_TOOL,
        "List the models you can run a sub-agent on (agent's model parameter): \
         provider/id, display name, and context window of each.",
    )
}

pub fn list_skills_spec() -> ToolSpec {
    list_skills_spec_for(true)
}

/// [`list_skills_spec`], naming the script libraries only while `script`
/// is served (#1029); `true` is the default bytes.
pub fn list_skills_spec_for(script: bool) -> ToolSpec {
    if !script {
        return no_args(
            LIST_SKILLS_TOOL,
            "List the skills you can load with load_skill: name and one-line \
             description of each.",
        );
    }
    no_args(
        LIST_SKILLS_TOOL,
        "List the skills you can load with load_skill: name and one-line \
         description of each — plus the script libraries and bindings a \
         script run can call, with their signatures.",
    )
}

pub fn list_mcp_spec() -> ToolSpec {
    no_args(
        LIST_MCP_TOOL,
        "List the MCP servers you can call through mcp: name, description, \
         state (connected / available / auth required) and tool names when \
         known. Use mcp_tools to see a server's tools with their schemas.",
    )
}

pub fn mcp_tools_spec() -> ToolSpec {
    ToolSpec::with_schema(
        MCP_TOOLS_TOOL,
        "Show every tool of one MCP server with its JSON schema and how to call \
         it through mcp.",
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "The server name, as list_mcp shows it."
                }
            },
            "required": ["name"]
        }),
    )
}

/// The `mcp {server, tool, args}` envelope. Core unwraps a call to it only
/// when this spec is in the round's advertised set, so its name and schema
/// are a contract with core (`entanglement_core::MCP_TOOL`).
pub fn mcp_spec() -> ToolSpec {
    ToolSpec::with_schema(
        MCP_TOOL,
        "Call a tool on an MCP server: server and tool are names from list_mcp \
         and mcp_tools, args the tool's arguments object.",
        json!({
            "type": "object",
            "properties": {
                "server": { "type": "string" },
                "tool": { "type": "string" },
                "args": { "type": "object" }
            },
            "required": ["server", "tool"]
        }),
    )
}

/// The registry's specs minus the names the executor serves ahead of the
/// registry by itself (`request_mode`, ADR-0267; `script`, #1029): a
/// registered tool of such a name never runs, so neither the surface nor
/// the `/tools` index lists it — the executor's own spec stands in, when
/// it serves one.
pub fn registry_specs(registry: &crate::tools::ToolRegistry) -> impl Iterator<Item = ToolSpec> {
    use crate::tool_names::{REQUEST_MODE_TOOL, SCRIPT_TOOL};
    registry
        .specs()
        .into_iter()
        .filter(|s| s.name != REQUEST_MODE_TOOL && s.name != SCRIPT_TOOL)
}

/// The runtime-owned pseudo-tool specs that dispatch by name in
/// [`crate::tool_runner`]'s interception ladder rather than living in the
/// [`crate::tools::ToolRegistry`] — so their schema exists only as one of
/// these pure functions. The single place that builds this list (ADR-0190's
/// original `poll`-omission bug was exactly this kind of drift). `tools` is
/// the registry whose script bindings the `script` spec lists (#933);
/// `request_mode` is what the executor serves, `None` when it serves
/// nothing — then it is left out; `propose_plan` points at it only when it
/// offers `plan` as a target (ADR-0267). `script` off (#1029) leaves the
/// `script` spec out and `poll`/`list_skills` say nothing of scripts.
pub fn runtime_owned_specs(
    tools: &crate::tools::ToolRegistry,
    request_mode: Option<crate::request_mode::ServedRequestMode>,
    script: bool,
) -> Vec<ToolSpec> {
    let propose_plan = crate::propose_plan::propose_plan_spec_for(
        request_mode
            .as_ref()
            .is_some_and(|served| served.offers("plan")),
    );
    let mut specs = vec![
        crate::plan_tasks::update_tasks_spec(),
        crate::ask_user::ask_user_spec(),
        propose_plan,
    ];
    specs.extend(request_mode.map(crate::request_mode::ServedRequestMode::into_spec));
    specs.extend([
        crate::poll::poll_spec_for(script),
        list_agents_spec(),
        list_models_spec(),
        list_skills_spec_for(script),
        list_mcp_spec(),
        mcp_tools_spec(),
        mcp_spec(),
    ]);
    specs.extend(script.then(|| crate::script::script_spec(tools)));
    specs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_discovery_tool_takes_no_argument_or_one_name() {
        for spec in [
            list_agents_spec(),
            list_models_spec(),
            list_skills_spec(),
            list_mcp_spec(),
            mcp_tools_spec(),
        ] {
            let props = spec.schema["properties"].as_object().unwrap();
            let keys: Vec<&String> = props.keys().collect();
            assert!(
                keys.is_empty() || keys == ["name"],
                "{}: {keys:?}",
                spec.name
            );
        }
    }

    #[test]
    fn the_mcp_envelope_requires_server_and_tool() {
        let spec = mcp_spec();
        assert_eq!(spec.name, "mcp");
        assert_eq!(spec.schema["required"], json!(["server", "tool"]));
        assert_eq!(spec.schema["properties"]["args"]["type"], "object");
    }

    #[test]
    fn runtime_owned_specs_names_the_expected_roster() {
        let names: Vec<String> = runtime_owned_specs(
            &crate::tools::ToolRegistry::new(),
            Some(crate::request_mode::ServedRequestMode::builtin()),
            true,
        )
        .into_iter()
        .map(|s| s.name)
        .collect();
        for expected in [
            "update_tasks",
            "ask_user",
            "poll",
            "propose_plan",
            "request_mode",
            "list_agents",
            "list_models",
            "list_skills",
            "list_mcp",
            "mcp_tools",
            "mcp",
        ] {
            assert!(names.iter().any(|n| n == expected), "{expected}: {names:?}");
        }
        assert!(names.contains(&"script".to_string()));
    }

    /// ADR-0267: `propose_plan` points at `request_mode` only when the
    /// served spec offers `plan` — on `[plan, build, auto]` it cannot be
    /// requested, so the text must not say so; the built-in ladder keeps the
    /// pinned default text.
    #[test]
    fn propose_plan_points_at_request_mode_only_when_plan_is_a_target() {
        let propose_plan = |ladder: &[&str]| {
            runtime_owned_specs(
                &crate::tools::ToolRegistry::new(),
                crate::request_mode::ServedRequestMode::for_ladder(ladder),
                true,
            )
            .into_iter()
            .find(|s| s.name == "propose_plan")
            .expect("propose_plan is always runtime-owned")
        };
        let custom = propose_plan(&["plan", "build", "auto"]);
        assert!(
            !custom.description.contains("request_mode"),
            "{}",
            custom.description
        );
        assert_eq!(
            propose_plan(&crate::mode::BUILTIN_LADDER).description,
            crate::propose_plan::propose_plan_spec().description
        );
    }

    /// ADR-0267: no served `request_mode`, no spec of it and no pointer to
    /// it from `propose_plan`.
    #[test]
    fn runtime_owned_specs_without_request_mode_never_mention_it() {
        let specs = runtime_owned_specs(&crate::tools::ToolRegistry::new(), None, true);
        for spec in &specs {
            assert_ne!(spec.name, "request_mode");
            assert!(
                !spec.description.contains("request_mode"),
                "{}: {}",
                spec.name,
                spec.description
            );
        }
    }

    /// #1029: `script` off drops its spec, and no other runtime-owned spec
    /// mentions a script; on, `poll` and `list_skills` keep their default
    /// bytes.
    #[test]
    fn runtime_owned_specs_without_script_never_mention_it() {
        let registry = crate::tools::ToolRegistry::new();
        let specs = runtime_owned_specs(&registry, None, false);
        assert!(specs.iter().all(|s| s.name != "script"), "{specs:?}");
        // A word, so `description` keys never match.
        let word = regex::Regex::new(r"(?i)\bscript").unwrap();
        for spec in &specs {
            let text = format!("{} {}", spec.description, spec.schema);
            assert!(!word.is_match(&text), "{}: {text}", spec.name);
        }
        let on = runtime_owned_specs(&registry, None, true);
        let find =
            |specs: &[ToolSpec], name: &str| format!("{:?}", specs.iter().find(|s| s.name == name));
        assert_eq!(
            find(&on, "poll"),
            format!("{:?}", Some(crate::poll::poll_spec()))
        );
        assert_eq!(
            find(&on, "list_skills"),
            format!("{:?}", Some(list_skills_spec()))
        );
    }
}
