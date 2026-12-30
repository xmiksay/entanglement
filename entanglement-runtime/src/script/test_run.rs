//! An embedder's test run (#1042, [`crate::Engine::test_script`]): a
//! script run against one session's configuration — its bindings,
//! libraries, limits and mode — whose outcome and `print`/`dbg` output go
//! back to the embedder, never to the model.
//!
//! Not a bypass: every binding call climbs the same dispatch seam and is
//! graded like any call of the session — and a test run is read-only
//! ([`Posture::Test`]): a call graded as a write or exec is refused
//! `denied` whatever the mode, so it never changes the host or needs a
//! record in the session's log. An `Ask` is refused too (no card, no
//! grant, no denial counted), every graded call is once the session is not
//! live, and no live `NestedCall` is reported. The launch itself is not
//! graded: the embedder that asks is trusted, like a head sending a frame.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::script_ops::StopSignal;
use crate::tool_runner::{Dispatcher, Posture};

use super::context::Printed;
use super::engine::{self, Ended, RunSpec};
use super::Launch;

/// The request id a test run's bindings see as their caller's.
const TEST_ID: &str = "script-test";

/// A script to test-run.
#[derive(Debug, Clone, Default)]
pub struct ScriptTest {
    pub source: String,
    /// Bound as `args`.
    pub args: serde_json::Map<String, serde_json::Value>,
    /// The run's wall clock, as the tool's `timeout`: 5 s when `None`,
    /// clamped to 1–30 s and under the session's `wall_clock` ceiling.
    pub timeout: Option<Duration>,
}

/// How a test run ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScriptTestRun {
    /// The script's value as JSON (a value with no JSON form: its debug
    /// text as a string), or why it failed.
    pub outcome: Result<serde_json::Value, ScriptFailure>,
    /// What it printed (`print`, `println`, `dbg`), at most 64 KiB.
    pub output: String,
    /// Whether `output` was cut at its cap.
    pub output_truncated: bool,
}

/// A failed test run: `code`, and its message.
///
/// `code` is `compile` (it does not compile), `runtime` (a run-time
/// error), `limit` (its instruction budget or memory limit), `timeout`
/// (its wall clock), `error` (it returned an `Err` of its own), or — it
/// returned a binding's `Err` — that error's code (`denied`, `rejected`,
/// `invalid`, `timeout`, `tool_error`, `too_large`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptFailure {
    pub code: String,
    pub message: String,
}

pub(crate) async fn test_run(
    mut dispatcher: Dispatcher,
    launch: Launch,
    test: ScriptTest,
) -> ScriptTestRun {
    let ScriptTest {
        source,
        args,
        timeout,
    } = test;
    if let Err(message) = super::nesting::check(&source) {
        return ScriptTestRun {
            outcome: Err(failure("compile", message)),
            output: String::new(),
            output_truncated: false,
        };
    }
    let requested = timeout.map(|t| t.as_secs_f64().ceil() as u64);
    let printed = Printed::default();
    let spec = RunSpec {
        script: source,
        args,
        timeout: super::run_timeout(requested, false, launch.limits),
        stop: StopSignal::new(),
        detached: false,
        posture: Posture::Test,
        printed: Some(printed.clone()),
    };
    let ended = engine::run_engine(&mut dispatcher, &launch, TEST_ID, spec).await;
    let (output, output_truncated) = printed.take();
    ScriptTestRun {
        outcome: outcome(ended),
        output,
        output_truncated,
    }
}

fn outcome(ended: Ended) -> Result<serde_json::Value, ScriptFailure> {
    match ended {
        Ended::Value(rendered) => Ok(rendered.json),
        Ended::Error { text, code, .. } => Err(failure(&code, text)),
        Ended::TimedOut(text) => Err(failure("timeout", text)),
        // Nothing of a test run parks, so nothing unwinds it — a guard.
        Ended::Stopped => Err(failure("runtime", "script stopped".to_string())),
    }
}

fn failure(code: &str, message: String) -> ScriptFailure {
    ScriptFailure {
        code: code.to_string(),
        message,
    }
}
