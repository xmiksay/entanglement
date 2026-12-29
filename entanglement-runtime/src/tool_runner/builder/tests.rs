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
    assert!(b.catalog.is_none());
    assert!(b.active.lock().unwrap().is_empty());
    assert!(b.perm_modes.lock().unwrap().is_empty());
    assert!(b.request_mode, "request_mode is served by default");
    assert!(b.mode_ladder.is_empty(), "empty ladder = the built-in one");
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
    assert!(!b.serves_request_mode());
    assert_eq!(b.mode_ladder, ["a", "b"]);
}
