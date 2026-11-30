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
