use async_trait::async_trait;
use entanglement_core::{EchoLlm, Llm, SessionId};

use super::*;
use crate::mode::ModeTable;
use crate::policy::{Grade, ResolveCtx};
use crate::session_store::LogRecord;

struct AllowAll;

#[async_trait]
impl PermissionResolver for AllowAll {
    async fn resolve(&self, _ctx: &ResolveCtx<'_>, _tool: &str, _input: &str) -> Grade {
        Grade::Allow
    }
}

struct NoSink;

impl RecordSink for NoSink {
    fn append(&self, _root: &SessionId, _record: &LogRecord) -> anyhow::Result<()> {
        Ok(())
    }
}

fn bare() -> EngineBuilder {
    Engine::builder(
        Arc::new(|| Box::new(EchoLlm) as Box<dyn Llm>),
        crate::ToolRegistry::new().shared(),
        Arc::new(AllowAll),
        Arc::new(NoSink),
    )
}

/// The engine-side mode defaults describe the executor's default table, so
/// a bare builder never advertises or clamps against modes it can't grade.
#[test]
fn the_mode_defaults_agree_with_the_built_in_table() {
    let b = bare();
    let table = ModeTable::builtin().expect("built-in modes parse");
    assert!(!b.config.mode_ladder.is_empty());
    for mode in &b.config.mode_ladder {
        assert!(table.get(mode).is_some(), "`{mode}` is not a built-in mode");
    }
    assert_eq!(
        b.config.modes_preamble,
        Some(mode::describe::modes_preamble())
    );
}

#[test]
fn a_data_knob_takes_its_field_as_is() {
    let b = bare()
        .modes_preamble(None)
        .idle_ttl(Some(Duration::from_secs(60)))
        .max_turns(7);
    assert_eq!(b.config.modes_preamble, None);
    assert_eq!(b.config.idle_ttl, Some(Duration::from_secs(60)));
    assert_eq!(b.config.max_turns, 7);
}

/// A one-mode table (`design`) an embedder might supply instead of the
/// built-in four.
fn design_table() -> ModeTable {
    let builtin = ModeTable::builtin().expect("built-in modes parse");
    let mut design = builtin.get("build").expect("built-in `build`").clone();
    design.name = "design".into();
    ModeTable::new(vec![design]).expect("one mode is a valid table")
}

#[test]
fn a_custom_table_with_the_default_ladder_is_flagged() {
    let b = bare().mode_table(Arc::new(design_table()));
    let why = mode_mismatch(
        &design_table(),
        &b.config.mode_ladder,
        b.config.modes_preamble.as_deref(),
    )
    .expect("the built-in ladder names modes the table lacks");
    assert!(why.contains("mode_ladder"), "{why}");
}

#[test]
fn a_custom_table_with_the_built_in_preamble_is_flagged() {
    let why = mode_mismatch(
        &design_table(),
        &["design".to_string()],
        Some(mode::describe::modes_preamble().as_str()),
    )
    .expect("the built-in preamble describes other modes");
    assert!(why.contains("modes_preamble"), "{why}");
}

#[test]
fn matching_mode_knobs_pass() {
    let ladder = ["design".to_string()];
    assert_eq!(
        mode_mismatch(&design_table(), &ladder, Some("design: edit")),
        None
    );
    assert_eq!(mode_mismatch(&design_table(), &ladder, None), None);
    let b = bare();
    let builtin = ModeTable::builtin().expect("built-in modes parse");
    assert_eq!(
        mode_mismatch(
            &builtin,
            &b.config.mode_ladder,
            b.config.modes_preamble.as_deref()
        ),
        None
    );
}

/// ADR-0267: the builder's `request_mode` follows its knob and its ladder,
/// whichever order they were set in.
#[test]
fn request_mode_spec_follows_the_knob_and_the_ladder() {
    let builtin = format!(
        "{:?}",
        Some(crate::request_mode::ServedRequestMode::builtin())
    );
    assert_eq!(format!("{:?}", bare().request_mode_spec()), builtin);
    assert!(bare().request_mode(false).request_mode_spec().is_none());
    assert!(bare().mode_ladder(Vec::new()).request_mode_spec().is_none());
    let ladder = vec!["ro".to_string(), "rw".into()];
    let served = bare()
        .mode_ladder(ladder.clone())
        .request_mode_spec()
        .expect("ro -> rw widens");
    assert!(served.offers("rw") && !served.offers("ro"));
    let off_first = bare().request_mode(false).mode_ladder(ladder);
    assert!(off_first.request_mode_spec().is_none());
}

/// #1029: a registered `LoadSkillTool` at its default points a skill's
/// `.rn` refs at `script`, so `build` warns with the tool off; one built
/// with `script(false)` does not — read off the tool's flag, never its
/// (overridable, #1022) description.
#[test]
fn a_script_pointing_load_skill_is_detected() {
    use crate::skills::{LoadSkillTool, SkillRegistry};
    let skills = Arc::new(RwLock::new(Arc::new(SkillRegistry::default())));
    let mut tools = crate::ToolRegistry::new();
    assert!(!load_skill_points_at_script(&tools), "none registered");
    tools.register(LoadSkillTool::new(skills.clone()).with_description("Open a playbook."));
    assert!(load_skill_points_at_script(&tools));
    tools.register(LoadSkillTool::new(skills).script(false));
    assert!(!load_skill_points_at_script(&tools));
}

/// #1026: a hibernated sub-agent is reachable again only through a lazy
/// resume, so hibernating finished ones without it is a conflict; closing
/// them needs nothing.
#[tokio::test]
async fn hibernating_finished_sub_agents_needs_a_lazy_resume() {
    use crate::subagent::FinishedSubagent;
    match bare()
        .finished_subagents(FinishedSubagent::Hibernate)
        .build()
    {
        Err(ConfigError::Conflicting(why)) => assert!(why.contains("unknown_session"), "{why}"),
        Err(other) => panic!("wrong error: {other}"),
        Ok(_) => panic!("built without a lazy resume"),
    }
    let engine = bare()
        .finished_subagents(FinishedSubagent::Close)
        .build()
        .expect("closing needs no resume");
    engine.shutdown().await;
}
