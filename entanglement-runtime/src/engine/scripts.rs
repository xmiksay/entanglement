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
    /// A live session's policy snapshot is used as it stands — a check
    /// never re-resolves, stores or announces one; any other id gets its
    /// policy as a fresh session would, thrown away after. `Err` when the
    /// `script` tool is off or the executor is gone.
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
    /// A test run is read-only: a binding call graded as a write or exec is
    /// refused (`denied`) whatever the mode; a read is graded at the
    /// dispatch seam like any call of the session and runs only on
    /// `Allow` — one that would ask is refused (`denied`), since a test run
    /// parks no card. Against an id that is not live every graded call is
    /// refused (fail closed, whatever the resolver); pure embedder bindings
    /// still run. The session's policy snapshot is used as it stands, never
    /// re-resolved.
    ///
    /// Dropping the returned future aborts the run; so do the executor's
    /// shutdown and a live session's `Stop`, end, hibernation or
    /// compaction. `Err` when the `script` tool is off, the executor is
    /// gone, or the run was cancelled.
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
