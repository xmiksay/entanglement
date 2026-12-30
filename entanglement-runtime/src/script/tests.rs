//! The sandbox, the bindings and the converters, driven without an executor:
//! [`Harness`] starts a run through the production path
//! ([`super::engine::start`] — context, compile, limits, the rendered value
//! or error the user sees) and serves its binding calls with a canned
//! responder instead of the dispatch seam.

use super::bridge::Bridge;
use super::context::Capabilities;
use super::engine::{start, Ended};
use super::namespaces::{HostEntry, McpView};
use super::ScriptLimits;
use crate::host_ns::{ScriptArg, ScriptBinding};
use crate::script_library::Library;

mod bindings;
mod embedder;
mod host_copies;
mod isolation;
mod sandbox;

/// One binding call as the responder saw it: tool, input, namespace path.
pub(super) type Seen = (String, serde_json::Value, Option<String>);

/// What a test run can reach.
pub(super) struct Harness {
    pub tool_bindings: Vec<(String, ScriptBinding)>,
    pub http: bool,
    pub command: Option<(String, crate::host_ns::ScriptCommand)>,
    pub mcp: McpView,
    pub host: Vec<HostEntry>,
    pub embedder: Vec<super::embedder::Bound>,
    pub libraries: Vec<Library>,
    pub limits: ScriptLimits,
    pub args: serde_json::Map<String, serde_json::Value>,
    /// Every call's exit code and streams apart, as a command tool reports
    /// them; `None`: code 0, no streams.
    pub streams: Option<(Option<i32>, &'static str, &'static str)>,
    /// A test run's print capture (#1042).
    pub printed: Option<super::context::Printed>,
}

impl Default for Harness {
    fn default() -> Self {
        Self {
            tool_bindings: Vec::new(),
            http: false,
            command: None,
            mcp: McpView::for_test(&[], &[]),
            host: Vec::new(),
            embedder: Vec::new(),
            libraries: Vec::new(),
            limits: ScriptLimits::default(),
            args: serde_json::Map::new(),
            streams: None,
            printed: None,
        }
    }
}

/// A run's outcome: its rendered value or error text, and every binding
/// call.
pub(super) struct Ran {
    pub result: Result<String, String>,
    pub calls: Vec<Seen>,
}

impl Harness {
    /// Run `script`, answering every binding call with `reply`.
    pub(super) async fn run(
        &self,
        script: &str,
        reply: impl Fn(&str, &serde_json::Value) -> Result<String, String>,
    ) -> Ran {
        let (bridge, mut rx) = Bridge::new();
        let caps = Capabilities {
            bridge,
            tool_bindings: &self.tool_bindings,
            http: self.http,
            command: self.command.clone(),
            mcp: &self.mcp,
            host: &self.host,
            embedder: &self.embedder,
            caller: super::embedder::Caller {
                session: std::sync::Arc::new(std::sync::Mutex::new(
                    entanglement_core::SessionId::new("acme:test"),
                )),
                follow: None,
                request_id: "call".into(),
            },
            printed: self.printed.clone(),
        };
        let libs = super::mcp_launch::references(script, &self.libraries).called(&self.libraries);
        let run = match start(caps, self.args.clone(), script, &libs, self.limits) {
            Ok(run) => run,
            Err(ended) => {
                return Ran {
                    result: outcome(ended),
                    calls: Vec::new(),
                }
            }
        };
        tokio::pin!(run);
        let mut calls = Vec::new();
        let ended = loop {
            tokio::select! {
                biased;
                done = &mut run => break done,
                Some(mut call) = rx.recv() => {
                    let mut input = std::mem::take(&mut call.input.json);
                    // What the dispatch seam fills from the run's clock.
                    if let (Some(key), Some(obj)) = (call.budget_key, input.as_object_mut()) {
                        obj.insert(key.into(), 5.into());
                    }
                    let ran = reply(&call.tool, &input)
                        .map(|text| super::bridge::Ran {
                            text,
                            is_error: false,
                            exit_code: self.streams.map_or(Some(0), |s| s.0),
                            streams: self.streams.map(|(_, stdout, stderr)| crate::tools::Streams {
                                stdout: stdout.into(),
                                stderr: stderr.into(),
                            }),
                        })
                        .map_err(|e| super::failure::Error::new(super::failure::Code::ToolError, e));
                    let _ = call.reply.send(ran);
                    calls.push((call.tool, input, call.path));
                }
            }
        };
        Ran {
            result: outcome(ended),
            calls,
        }
    }
}

/// A run's end as the user reads it: the value, or the error text.
fn outcome(ended: Ended) -> Result<String, String> {
    match ended {
        Ended::Value(v) => Ok(v.text),
        Ended::Error { text, .. } | Ended::TimedOut(text) => Err(text),
        Ended::Stopped => Err("stopped".into()),
    }
}

/// A run with no capabilities, every call answered `Ok("")`.
pub(super) async fn bare(script: &str) -> Result<String, String> {
    Harness::default()
        .run(script, |_, _| Ok(String::new()))
        .await
        .result
}

/// A binding stub: `params` under `path`, docs empty.
pub(super) const fn binding(
    path: &'static str,
    params: &'static [(&'static str, ScriptArg)],
) -> ScriptBinding {
    ScriptBinding {
        path,
        params,
        json: false,
        budget_key: None,
        doc: "",
    }
}
