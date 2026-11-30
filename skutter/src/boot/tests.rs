use std::sync::Arc;

use entanglement_core::{EchoLlm, Llm, Permission, PermissionProfile};
use entanglement_runtime::http_gate::HttpGate;
use entanglement_runtime::policy::ModeResolver;

use super::{build_then_check_scopes, http_gate};
use crate::config::Config;
use crate::engine_setup::default_tools::startup_registry;
use crate::mode::ModeTable;

/// A config whose only user layer holds `allow` in the `build` mode.
fn config_allowing(dir: &std::path::Path, allow: &[&str]) -> Config {
    let list = allow
        .iter()
        .map(|k| format!("\"{k}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let file = dir.join("config.yml");
    std::fs::write(&file, format!("modes:\n  build:\n    allow: [{list}]\n")).unwrap();
    Config::load_with(dir, Some(&file)).unwrap()
}

/// #962: skutter's startup order — the startup registry, then the engine
/// build (whose executor registers the script-only `http` tool) — checks
/// scoped rules only once `http` is registered, so an `http(GET …)` rule
/// stays silent while a scope no tool takes still warns.
#[tokio::test]
async fn the_scope_check_sees_the_http_tool_the_build_registers() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_allowing(
        dir.path(),
        &["http(GET https://api.github.com/*)", "mcp__gh__create(foo)"],
    );
    let tools = startup_registry().shared();
    // The ordering hazard this guards: before the build, `http` is unknown.
    assert_eq!(
        config.warn_unscopable_rules(&tools.read().unwrap()),
        2,
        "`http` is registered by the engine build, not at startup"
    );

    let store = crate::session_store::SessionStore::for_cwd(dir.path(), dir.path());
    let resolver = Arc::new(ModeResolver::new(
        Default::default(),
        Arc::new(ModeTable::builtin().unwrap()),
        tools.clone(),
        PermissionProfile::new(Permission::Allow),
        None,
    ));
    let builder = entanglement_runtime::Engine::builder(
        Arc::new(|| Box::new(EchoLlm) as Box<dyn Llm>),
        tools.clone(),
        resolver,
        Arc::new(crate::persistence::FileSink::new(store)),
    )
    .http_gate(Arc::new(HttpGate::default()));
    let (engine, warned) = build_then_check_scopes(builder, &tools, &config).unwrap();
    engine.shutdown().await;
    assert!(tools.read().unwrap().contains("http"));
    assert_eq!(warned, 1, "only `mcp__gh__create(foo)` can never match");
}

/// #976: the library takes the `${VAR}` lookup from the embedder; `skutter`
/// hands it the process env, so `http_auth` expands as in 0.7.
#[test]
fn http_auth_vars_resolve_from_the_process_env() {
    let var = "ENTANGLEMENT_TEST_BOOT_HTTP_AUTH_TOKEN";
    std::env::set_var(var, "env-value");
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.yml");
    std::fs::write(
        &file,
        format!("http_auth:\n  api.example.com:\n    headers: {{X-Key: \"${{{var}}}\"}}\n"),
    )
    .unwrap();
    let config = Config::load_with(dir.path(), Some(&file)).unwrap();
    let creds = http_gate(&config)
        .credentials_for("https://api.example.com/x")
        .unwrap();
    std::env::remove_var(var);
    assert_eq!(
        creds.headers,
        [("X-Key".to_string(), "env-value".to_string())]
    );
}
