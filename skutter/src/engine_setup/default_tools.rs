//! The default tool registry (split out of `engine_setup.rs` at the file
//! cap): the root-contained sextet plus the always-registered `bash`.

use std::sync::{Arc, RwLock};

use crate::host::BashTool;
use crate::path_grading::SessionWorkdirs;
use crate::{host, ToolRegistry};
use entanglement_runtime::skills::{LoadSkillTool, SkillRegistry};

/// What [`register_default_tools`] wires into the host tools.
pub(crate) struct DefaultTools {
    /// The sextet's backups and session workdirs.
    pub(crate) host: host::HostToolOptions,
    pub(crate) secret_env: Vec<String>,
    pub(crate) sandbox: host::SandboxPolicy,
    pub(crate) jobs: crate::jobs::JobRegistry,
}

/// Assemble the tool registry: the root-contained sextet plus `bash`,
/// registered unconditionally since ADR-0195 retired the
/// `ENTANGLEMENT_ENABLE_BASH` opt-in (registration is not where its security
/// story lives, the permission modes + config ceiling are). `jobs` (#605) is
/// the one process-lifetime `JobRegistry` `poll` was wired up with — shared,
/// not minted fresh, so a `bash` background job is the same one `poll` can
/// see. `secret_env` (the catalog's provider API-key env vars, #164) is
/// scrubbed from its children. `sandbox` (ADR-0104) is its one bubblewrap
/// confinement policy, from the env (#978).
pub(crate) fn register_default_tools(root: std::path::PathBuf, opts: DefaultTools) -> ToolRegistry {
    let DefaultTools {
        host,
        secret_env,
        sandbox,
        jobs,
    } = opts;
    let mut tools = host::host_tools_with(root.clone(), host);
    let bash = BashTool::new(root.clone())
        .with_secret_env(secret_env)
        .with_jobs(jobs)
        .with_sandbox(sandbox);
    tools.register(bash);
    // `web_fetch` (#736) is an advertised tool (ADR-0226): on the surface
    // whenever it is compiled in and its client builds.
    match host::WebFetchTool::new() {
        Ok(tool) => tools.register(tool),
        Err(e) => tracing::warn!("web_fetch unavailable: {e:#}"),
    }
    tools
}

/// skutter's `load_skill` description (#1022): the runtime's neutral text
/// plus how to use a ref here — skutter always advertises `read` and
/// serves `script`, the same on every session's surface.
pub(crate) const LOAD_SKILL_DESCRIPTION: &str = "Load a skill's full instructions by name \
    (list_skills shows them). Returns the skill body with every file path resolved to an \
    absolute path, plus a list of its supporting files: open one with `read` when the \
    instructions call for it; run a `.rn` one with `script` {\"path\": ..., \"args\": {...}}. \
    Deterministic: the skill_name must match a listed skill exactly.";

/// The registry tools `build_setup` adds on top of [`register_default_tools`]
/// — one helper so the #965 surface proof below registers exactly what
/// startup does.
pub(crate) fn register_session_tools(
    tools: &mut ToolRegistry,
    root: std::path::PathBuf,
    skills: Arc<RwLock<Arc<SkillRegistry>>>,
    workdirs: SessionWorkdirs,
) {
    // `load_skill` is tier-2 progressive disclosure (#115): a registry tool,
    // `Capability::Control` like the other discovery tools (ADR-0226).
    tools.register(LoadSkillTool::new(skills).with_description(LOAD_SKILL_DESCRIPTION));
    // `read_raw` and the script-facing search variants (script-only — the
    // `fs::read_to_string` and `host::glob_json`/`host::grep_json` bindings,
    // ADR-0206): present in `tools` for execution (the script bridge
    // routes through the same `ToolRegistry`), never advertised.
    tools.register(host::ReadRawTool::new(root.clone()));
    tools.register(host::GlobJsonTool::new(root.clone()).with_workdirs(workdirs.clone()));
    tools.register(host::GrepJsonTool::new(root).with_workdirs(workdirs));
}

/// The registry `build_setup` assembles at startup — [`register_default_tools`]
/// with no env var or opt-in of any kind, then [`register_session_tools`] —
/// for tests that must see exactly what startup registers.
#[cfg(test)]
pub(crate) fn startup_registry() -> ToolRegistry {
    let mut tools = register_default_tools(
        std::env::temp_dir(),
        DefaultTools {
            host: host::HostToolOptions::default(),
            secret_env: Vec::new(),
            sandbox: host::SandboxPolicy::none(),
            jobs: crate::jobs::JobRegistry::new(),
        },
    );
    register_session_tools(
        &mut tools,
        std::env::temp_dir(),
        Arc::new(RwLock::new(Arc::new(SkillRegistry::default()))),
        SessionWorkdirs::default(),
    );
    tools
}

#[cfg(test)]
mod tests {
    use super::startup_registry;

    /// #1022: the built-in guide covers exactly what startup registers —
    /// `process` over `bash`, the host tools' module bindings — plus the
    /// `http` module the boot always wires.
    #[test]
    fn the_script_guide_covers_what_startup_registers() {
        let guide = entanglement_runtime::script::ScriptGuide::for_tools(&startup_registry())
            .http(true)
            .addendum(crate::skills::SCRIPT_ADDENDUM)
            .skill();
        assert_eq!(guide, crate::skills::script_guide());
    }

    /// #1022: skutter's `load_skill` names the tools it advertises for a
    /// ref — `read` and `script` — and nothing it lacks.
    #[test]
    fn load_skill_names_the_read_and_script_tools_skutter_advertises() {
        let tools = startup_registry();
        let spec = tools.spec_for("load_skill").expect("load_skill registered");
        assert_eq!(spec.description, super::LOAD_SKILL_DESCRIPTION);
        assert!(spec.description.contains("`read`") && spec.description.contains("`script`"));
        assert!(tool_names().contains(&"read".to_string()));
    }

    fn tool_names() -> Vec<String> {
        startup_registry()
            .specs()
            .into_iter()
            .map(|s| s.name.to_string())
            .collect()
    }

    /// #965: the name list `KERNEL` was until 0.8, kept only to prove the
    /// per-tool flag advertises exactly what it did.
    const FORMER_KERNEL: &[&str] = &[
        "read",
        "edit",
        "write",
        "apply_patch",
        "bash",
        "poll",
        "ask_user",
        "update_tasks",
        "load_skill",
        "propose_plan",
        "request_mode",
        "agent",
        "agent_send",
        "script",
        "web_fetch",
        "list_agents",
        "list_models",
        "list_skills",
        "list_mcp",
        "mcp_tools",
        "mcp",
    ];

    /// #965: skutter's startup registry (the same two helpers `build_setup`
    /// calls, before any MCP server connects) advertises the byte-identical
    /// first-request surface the `KERNEL` name filter produced.
    #[test]
    fn the_flag_surface_is_byte_identical_to_the_former_kernel() {
        let registry = startup_registry();

        let mut former: Vec<_> = registry
            .specs()
            .into_iter()
            .chain(crate::discover::runtime_owned_specs(
                &registry,
                Some(entanglement_runtime::request_mode::ServedRequestMode::builtin()),
                true,
            ))
            .chain(entanglement_runtime::subagent::agent_specs())
            .filter(|s| FORMER_KERNEL.contains(&s.name.as_str()))
            .collect();
        former.sort_by(|a, b| a.name.cmp(&b.name));
        former.dedup_by(|a, b| a.name == b.name);

        let surface = crate::tool_advertising::surface::build_surface(
            &registry,
            entanglement_runtime::subagent::agent_specs(),
            Some(entanglement_runtime::request_mode::ServedRequestMode::builtin()),
            true,
        );
        assert_eq!(format!("{surface:?}"), format!("{former:?}"));
        let names: Vec<&str> = surface.iter().map(|s| s.name.as_str()).collect();
        let mut expected = FORMER_KERNEL.to_vec();
        expected.sort_unstable();
        assert_eq!(names, expected, "every former kernel name, nothing else");
    }

    #[test]
    fn bash_is_registered_unconditionally_at_startup() {
        // ADR-0195: `bash` is an always-registered built-in — no env var, no
        // toggle needed. What a run may do with it is the permission
        // modes' + the config ceiling's job, not the registry's.
        let names = tool_names();
        assert!(names.contains(&"bash".to_string()), "{names:?}");
        assert!(names.contains(&"web_fetch".to_string()), "{names:?}");
        // The sextet is still there alongside them.
        for expected in ["read", "glob", "grep", "edit", "write", "apply_patch"] {
            assert!(names.contains(&expected.to_string()), "{names:?}");
        }
    }

    /// #933/#1019: the host tools bind the `fs` compat functions plus their
    /// `host::` ones, the `script` spec lists each path, `bash` backs
    /// `process::Command`, and the escape-root guidance rides on the
    /// `host::read`/`fs::read_to_string` doc lines.
    #[test]
    fn the_host_tools_bind_fs_host_and_process() {
        let registry = startup_registry();
        let mut bound: Vec<&str> = registry
            .names()
            .into_iter()
            .filter_map(|n| registry.get(&n))
            .flat_map(|t| t.script_bindings().iter().map(|b| b.path))
            .collect();
        bound.sort_unstable();
        assert_eq!(
            bound,
            [
                "fs::read_to_string",
                "fs::write",
                "host::bash",
                "host::bash_in",
                "host::edit",
                "host::edit_with",
                "host::glob",
                "host::glob_json",
                "host::glob_json_with",
                "host::glob_with",
                "host::grep",
                "host::grep_json",
                "host::grep_json_with",
                "host::grep_with",
                "host::read",
                "host::read_with",
            ]
        );
        let script = crate::discover::runtime_owned_specs(&registry, None, true)
            .into_iter()
            .find(|s| s.name == "script")
            .unwrap();
        for path in &bound {
            assert!(
                script.description.contains(&format!("  {path}(")),
                "the script spec never lists `{path}`"
            );
        }
        assert!(script.description.contains("process::Command::new"));
        assert!(registry.get("bash").unwrap().script_command().is_some());
        for name in ["read", "read_raw"] {
            let doc = registry.get(name).unwrap().script_bindings()[0].doc;
            assert!(
                doc.contains("escape-root") || doc.contains("host::read there"),
                "`{name}`'s binding doc lost the escape-root guidance: {doc}"
            );
            for line in doc.lines() {
                assert!(script.description.contains(line), "spec lacks: {line}");
            }
        }
    }
}
