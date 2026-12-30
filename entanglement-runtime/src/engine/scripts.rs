//! Script checks and test runs against a session (#1042): what a head
//! that lets people write scripts or script libraries (a library page,
//! an editor) shows them on save — trusted, embedder-side, never on the
//! wire and never seen by the model.

use entanglement_core::SessionId;
use tokio::sync::oneshot;

use crate::script::{Diagnostic, ScriptTest, ScriptTestRun, SourceKind};
use crate::tool_runner::Probe;

use super::Engine;

const GONE: &str = "the tool executor is not running";

impl Engine {
    /// Compile `source` as `kind` without running it, against what a
    /// `script` call launched now in `session` would bind: its tool and
    /// embedder bindings, host namespaces, MCP scope (the servers it names
    /// are connected first, as a launch does), script libraries and the
    /// `http`/`process` modules. Empty when it would compile.
    ///
    /// Any id works: one that is not live gets its policy as a fresh
    /// session would. `Err` when the `script` tool is off or the executor
    /// is gone.
    pub async fn check_script(
        &self,
        session: &SessionId,
        source: &str,
        kind: SourceKind,
    ) -> anyhow::Result<Vec<Diagnostic>> {
        let (reply, answer) = oneshot::channel();
        self.probe(
            Probe::Check {
                session: session.clone(),
                source: source.to_string(),
                kind,
                reply,
            },
            answer,
        )
        .await
    }

    /// Run `test` against `session`'s configuration, and return its outcome
    /// and everything it printed — never shown to the model, never written
    /// to the session's log.
    ///
    /// Every binding call is graded at the dispatch seam like any call of
    /// the session; a call that would ask is refused (`denied`), since a
    /// test run parks no card. A write it makes is real (a head's per-write
    /// backup still records it) but records no `FileChange`. An id that is
    /// not live has no folded mode: the default resolver denies its graded
    /// calls (fail closed); pure embedder bindings still run.
    /// A live session's `Stop` cancels a test run in flight. `Err` when
    /// the `script` tool is off or the executor is gone.
    pub async fn test_script(
        &self,
        session: &SessionId,
        test: ScriptTest,
    ) -> anyhow::Result<ScriptTestRun> {
        let (reply, answer) = oneshot::channel();
        self.probe(
            Probe::Test {
                session: session.clone(),
                test,
                reply,
            },
            answer,
        )
        .await
    }

    async fn probe<T>(
        &self,
        probe: Probe,
        answer: oneshot::Receiver<anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        self.probes.send(probe).map_err(|_| anyhow::anyhow!(GONE))?;
        answer
            .await
            .map_err(|_| anyhow::anyhow!("{GONE}, or the run was cancelled"))?
    }
}
