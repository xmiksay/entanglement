//! What the engine handle asks the executor about scripts (#1042): a check
//! or a test run against one session's configuration. Served by the
//! executor loop, which alone holds what a launch is built from — the
//! session's ancestor chain among it — so both see exactly what a real run
//! in that session would.

use entanglement_core::SessionId;
use tokio::sync::oneshot;

use crate::script::{Diagnostic, ScriptTest, ScriptTestRun, SourceKind};

pub(crate) enum Probe {
    Check {
        session: SessionId,
        source: String,
        kind: SourceKind,
        reply: oneshot::Sender<anyhow::Result<Vec<Diagnostic>>>,
    },
    Test {
        session: SessionId,
        test: ScriptTest,
        reply: oneshot::Sender<anyhow::Result<ScriptTestRun>>,
    },
}
