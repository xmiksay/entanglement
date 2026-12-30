//! The runtime's [`ToolSpecResolver`] (ADR-0076 seam): the one place that
//! shapes a session's advertised tools array (ADR-0226). Lives in the library
//! so every head and the integration tests exercise the resolver production
//! runs.
//!
//! This resolver is the **only** thing that shapes the surface — core
//! advertises its output verbatim — so a spec missing here is a spec no model
//! ever sees (the ADR-0190 Bug-1 shape). The surface is every registered tool
//! that sets [`Tool::advertised`][crate::Tool::advertised] plus the
//! executor's own routes (the runtime-owned specs, `agent`/`agent_send`, a
//! served `load_skill`), which are always advertised and beat a registered
//! tool of the same name; there is no name list (#965). The one exception is
//! `request_mode`, advertised as the executor serves it — its configured
//! ladder's spec, or nothing when it is off (ADR-0267) — and `script`,
//! advertised only while served (#1029).

use std::sync::Arc;

use entanglement_core::{SessionId, SessionModel, ToolSpec, ToolSpecResolver};

use super::SharedAdvertisingState;
use crate::request_mode::ServedRequestMode;
use crate::{discover, SharedRegistry, ToolRegistry};

/// Everything the resolver reads.
#[derive(Clone)]
pub struct SurfaceSources {
    pub tools: SharedRegistry,
    pub advertising: SharedAdvertisingState,
    /// The executor's own route specs the registry does not hold —
    /// `agent`/`agent_send`, and `load_skill` when a skill resolver makes the
    /// executor serve it (#998). They ride here rather than
    /// `EngineConfig::tool_specs` because this resolver *replaces* that field
    /// — a spec pushed there never reaches the model when a resolver is
    /// installed, which is how `propose_plan` and then `agent`/`agent_send`
    /// each went missing once.
    pub agent_specs: Vec<ToolSpec>,
    /// The `request_mode` spec the executor serves
    /// ([`ToolExecutorBuilder::request_mode_spec`][crate::ToolExecutorBuilder::request_mode_spec]):
    /// its configured ladder's targets, or `None` — not advertised — when
    /// it is off or nothing widens (ADR-0267).
    pub request_mode: Option<ServedRequestMode>,
    /// Whether the executor serves `script`
    /// ([`ToolExecutorBuilder::script_enabled`][crate::ToolExecutorBuilder::script_enabled]):
    /// off, it is not advertised and no runtime-owned spec mentions scripts
    /// (#1029).
    pub script: bool,
}

/// Wrap [`resolve_surface`] as the engine's resolver.
pub fn tool_spec_resolver(sources: SurfaceSources) -> ToolSpecResolver {
    Arc::new(move |session: &SessionId, _model: SessionModel<'_>| {
        resolve_surface(&sources, session)
    })
}

/// `session`'s advertised array: snapshotted on the first call, the same
/// bytes on every later one.
pub fn resolve_surface(src: &SurfaceSources, session: &SessionId) -> Vec<ToolSpec> {
    let mut surfaces = src
        .advertising
        .surfaces
        .lock()
        .expect("surface mutex poisoned");
    if let Some(specs) = surfaces.get(session) {
        return specs.clone();
    }
    let specs = build_surface(
        &src.tools.read().expect("tool registry lock poisoned"),
        src.agent_specs.clone(),
        src.request_mode.clone(),
        src.script,
    );
    surfaces.insert(session.clone(), specs.clone());
    specs
}

/// The advertised registered tools plus the runtime-owned pseudo-tools and
/// `agent_specs`, deduped and name-sorted so the order never depends on
/// registration order (#566).
///
/// `agent_specs` go first so they win the dedup (ADR-0266): each names a tool
/// the executor dispatches ahead of the registry — `agent`/`agent_send` by
/// name, a served `load_skill` laid over the call's snapshot — so a
/// registered tool of the same name never runs, and advertising its schema
/// would fail every call's argument validation.
///
/// `request_mode` is the spec the executor serves (ADR-0267), `None` when it
/// serves none: the executor dispatches the name ahead of the registry, so a
/// registered tool of that name is never advertised either way. `script`
/// likewise (#1029): its spec only while served, never a registered one.
pub fn build_surface(
    registry: &ToolRegistry,
    agent_specs: Vec<ToolSpec>,
    request_mode: Option<ServedRequestMode>,
    script: bool,
) -> Vec<ToolSpec> {
    let mut specs: Vec<ToolSpec> = agent_specs
        .into_iter()
        .chain(
            discover::registry_specs(registry)
                .filter(|s| registry.get(&s.name).is_some_and(|t| t.advertised())),
        )
        .chain(discover::runtime_owned_specs(
            registry,
            request_mode,
            script,
        ))
        .collect();
    // Stable, so the dedup below keeps the first of each name.
    specs.sort_by(|a, b| a.name.cmp(&b.name));
    specs.dedup_by(|a, b| a.name == b.name);
    specs
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use async_trait::async_trait;

    use super::*;
    use crate::Tool;

    /// A registered tool that opts into the surface or not.
    struct Flagged(&'static str, bool);
    #[async_trait]
    impl Tool for Flagged {
        fn name(&self) -> Cow<'static, str> {
            Cow::Borrowed(self.0)
        }
        fn advertised(&self) -> bool {
            self.1
        }
        async fn run(&self, _input: &str) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    fn on() -> Option<ServedRequestMode> {
        Some(ServedRequestMode::builtin())
    }

    fn names(specs: &[ToolSpec]) -> Vec<&str> {
        specs.iter().map(|s| s.name.as_str()).collect()
    }

    #[test]
    fn flagged_tools_and_executor_routes_are_advertised_sorted_once() {
        let mut registry = ToolRegistry::new();
        for (name, advertised) in [
            ("write", true),
            ("read", true),
            ("glob", false),
            ("grep", false),
            ("read_raw", false),
            ("mcp__gh__search", false),
            ("skill__git__log", false),
            // A registered tool shadowing a runtime-owned name appears once.
            ("poll", true),
        ] {
            registry.register(Flagged(name, advertised));
        }
        let specs = build_surface(&registry, vec![ToolSpec::new("agent", "d")], on(), true);
        let got = names(&specs);
        for hidden in [
            "glob",
            "grep",
            "read_raw",
            "mcp__gh__search",
            "skill__git__log",
        ] {
            assert!(
                !got.contains(&hidden),
                "{hidden} is not model-facing: {got:?}"
            );
        }
        for shown in [
            "read",
            "write",
            "agent",
            "poll",
            "mcp",
            "list_mcp",
            "mcp_tools",
            "list_agents",
            "list_models",
            "list_skills",
        ] {
            assert!(got.contains(&shown), "{shown} advertised: {got:?}");
        }
        let mut sorted = got.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(got, sorted, "name-sorted, no duplicates");
    }

    /// A route spec beats a registered tool of the same name: the executor
    /// dispatches the route, so the model must see its schema (ADR-0266).
    #[test]
    fn a_route_spec_wins_over_a_registered_tool_of_its_name() {
        let mut registry = ToolRegistry::new();
        registry.register(Flagged("load_skill", true));
        registry.register(Flagged("agent", true));
        let routes = vec![
            ToolSpec::with_schema(
                "load_skill",
                "served",
                serde_json::json!({"type": "string"}),
            ),
            ToolSpec::with_schema("agent", "route", serde_json::json!({"type": "null"})),
        ];
        let specs = build_surface(&registry, routes.clone(), on(), true);
        for route in routes {
            let same: Vec<_> = specs.iter().filter(|s| s.name == route.name).collect();
            assert_eq!(same.len(), 1, "{} once: {specs:?}", route.name);
            assert_eq!(
                same[0].schema, route.schema,
                "{} is the route's",
                route.name
            );
        }
    }

    /// The flag, not the name, decides: an unflagged `read` stays hidden.
    #[test]
    fn a_kernel_name_without_the_flag_is_not_advertised() {
        let mut registry = ToolRegistry::new();
        registry.register(Flagged("read", false));
        let specs = build_surface(&registry, Vec::new(), on(), true);
        assert!(!names(&specs).contains(&"read"), "{:?}", names(&specs));
    }

    /// ADR-0267: `request_mode` is advertised as the executor serves it —
    /// its ladder's spec, over a registered tool of its name — or not at all,
    /// and then nothing else on the surface mentions it.
    #[test]
    fn request_mode_is_advertised_as_served() {
        let mut registry = ToolRegistry::new();
        registry.register(Flagged("request_mode", true));
        let custom = ServedRequestMode::for_ladder(&["ro", "rw"]);
        let specs = build_surface(&registry, Vec::new(), custom, true);
        let served: Vec<_> = specs.iter().filter(|s| s.name == "request_mode").collect();
        assert_eq!(served.len(), 1, "{:?}", names(&specs));
        assert_eq!(
            served[0].schema["properties"]["mode"]["enum"],
            serde_json::json!(["rw"])
        );

        let specs = build_surface(&registry, Vec::new(), None, true);
        assert!(
            !names(&specs).contains(&"request_mode"),
            "{:?}",
            names(&specs)
        );
        assert!(names(&specs).contains(&"propose_plan"), "the rest stays");
        for spec in &specs {
            assert!(
                !spec.description.contains("request_mode"),
                "{}: {}",
                spec.name,
                spec.description
            );
        }
    }

    /// #1029: `script` is advertised only while served — its own spec, over
    /// a registered tool of its name — and off, nothing else changes.
    #[test]
    fn script_is_advertised_only_while_served() {
        let mut registry = ToolRegistry::new();
        registry.register(Flagged("script", true));
        let on_specs = build_surface(&registry, Vec::new(), on(), true);
        let served: Vec<_> = on_specs.iter().filter(|s| s.name == "script").collect();
        assert_eq!(served.len(), 1, "{:?}", names(&on_specs));
        assert_eq!(
            format!("{:?}", served[0]),
            format!("{:?}", crate::script::script_spec(&registry)),
            "the executor's spec, not the registered tool's"
        );

        let off_specs = build_surface(&registry, Vec::new(), on(), false);
        assert!(
            !names(&off_specs).contains(&"script"),
            "{:?}",
            names(&off_specs)
        );
        let mut rest = names(&on_specs);
        rest.retain(|n| *n != "script");
        assert_eq!(names(&off_specs), rest, "only `script` leaves");
    }
}
