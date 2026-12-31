use super::*;

fn builder(holly: &Holly) -> ToolExecutorBuilder {
    ToolExecutor::builder(holly, crate::tools::ToolRegistry::new().shared())
}

/// The defaults embedders rely on (and `docs/embedding/tool-execution.md` documents):
/// no clamp, no persisted grants, no custom policy, no project root,
/// single-user.
#[tokio::test]
async fn bare_builder_carries_the_documented_defaults() {
    let holly = Holly::spawn(entanglement_core::EngineConfig::default());
    let b = builder(&holly);
    assert_eq!(b.base, PermissionProfile::new(Permission::Allow));
    assert!(
        b.resolver.is_none(),
        "resolver defaults to ModeResolver at spawn"
    );
    assert!(b.grants.is_none(), "grants default to in-memory at spawn");
    assert!(
        b.mode_table.is_none(),
        "mode table defaults to built-in at spawn"
    );
    assert!(b.root.is_none());
    assert!(b.mcp_scopes.is_none());
    assert!(b.catalog.catalog.is_none());
    assert!(
        b.catalog.usable.is_none(),
        "usable defaults to the env check"
    );
    assert!(b.active.lock().unwrap().is_empty());
    assert!(b.perm_modes.lock().unwrap().is_empty());
    assert!(b.request_mode, "request_mode is served by default");
    assert!(b.mode_ladder.is_none(), "unset ladder = the built-in one");
    assert_eq!(
        format!("{:?}", b.request_mode_spec()),
        format!(
            "{:?}",
            Some(crate::request_mode::ServedRequestMode::builtin())
        )
    );
}

#[tokio::test]
async fn setters_replace_their_default() {
    let holly = Holly::spawn(entanglement_core::EngineConfig::default());
    let base = PermissionProfile::new(Permission::Ask);
    let table = Arc::new(ModeTable::builtin().expect("built-in modes parse"));
    let modes = Arc::new(Mutex::new(HashMap::new()));
    let b = builder(&holly)
        .base(base.clone())
        .mode_table(table.clone())
        .perm_modes(modes.clone())
        .grants(Arc::new(crate::policy::InMemoryGrantStore::new()))
        .request_mode(false)
        .mode_ladder(vec!["a".into(), "b".into()]);
    assert_eq!(b.base, base);
    assert!(Arc::ptr_eq(b.mode_table.as_ref().unwrap(), &table));
    assert!(Arc::ptr_eq(&b.perm_modes, &modes));
    assert!(b.grants.is_some());
    assert!(b.request_mode_spec().is_none(), "turned off");
    assert_eq!(
        b.mode_ladder.as_deref(),
        Some(&["a".to_string(), "b".into()][..])
    );
}

/// ADR-0267: the served spec follows the set ladder; an explicitly empty
/// one (or one with no widening pair) serves nothing, unlike an unset one.
#[tokio::test]
async fn the_served_spec_follows_the_set_ladder() {
    let holly = Holly::spawn(entanglement_core::EngineConfig::default());
    let spec = |modes: &[&str]| {
        builder(&holly)
            .mode_ladder(modes.iter().map(|m| m.to_string()).collect())
            .request_mode_spec()
    };
    assert!(spec(&[]).is_none());
    assert!(spec(&["build", "auto"]).is_none());
    let custom = spec(&["ro", "rw"]).expect("ro -> rw widens");
    assert_eq!(
        custom.spec().schema["properties"]["mode"]["enum"],
        serde_json::json!(["rw"])
    );
}

/// #1029: a script-only setting conflicts only with the tool off, each
/// named by its setter; `script_limits` counts once set explicitly, and
/// `script_trusted` never does (it also guards writes, script or not).
#[tokio::test]
async fn script_conflicts_name_each_script_only_setting_while_off() {
    let holly = Holly::spawn(entanglement_core::EngineConfig::default());
    assert!(builder(&holly).script_enabled(), "served by default");
    assert!(builder(&holly).script(false).script_conflicts().is_empty());
    let limits = crate::script::ScriptLimits::default;
    assert!(builder(&holly)
        .script_limits(limits())
        .script_conflicts()
        .is_empty());
    let off = builder(&holly).script(false).script_limits(limits());
    assert!(!off.script_enabled());
    assert_eq!(off.script_conflicts(), ["script_limits"]);
    let trusted = builder(&holly)
        .script(false)
        .script_trusted(vec![std::path::PathBuf::from("/x")]);
    assert!(trusted.script_conflicts().is_empty());
}
