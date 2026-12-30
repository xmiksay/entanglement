//! The sandbox, the bindings and the converters, driven without an executor:
//! [`Harness`] builds a run's context, compiles, and serves its binding
//! calls with a canned responder.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rune::alloc::limit;
use rune::runtime::budget;

use super::bridge::Bridge;
use super::context::{self, Capabilities};
use super::namespaces::{HostEntry, McpView};
use super::{source, value, RunClock, ScriptLimits};
use crate::host_ns::{ScriptArg, ScriptBinding};
use crate::skills::SkillRegistry;

mod bindings;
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
    pub skills: SkillRegistry,
    pub limits: ScriptLimits,
    pub args: serde_json::Map<String, serde_json::Value>,
}

impl Default for Harness {
    fn default() -> Self {
        Self {
            tool_bindings: Vec::new(),
            http: false,
            command: None,
            mcp: McpView::for_test(&[], &[]),
            host: Vec::new(),
            skills: SkillRegistry::default(),
            limits: ScriptLimits::default(),
            args: serde_json::Map::new(),
        }
    }
}

/// A run's outcome: its rendered value or error text, every binding call,
/// and its print output.
pub(super) struct Ran {
    pub result: Result<String, String>,
    pub calls: Vec<Seen>,
    pub prints: String,
}

impl Harness {
    /// Run `script`, answering every binding call with `reply`.
    pub(super) async fn run(
        &self,
        script: &str,
        reply: impl Fn(&str, &serde_json::Value) -> Result<String, String>,
    ) -> Ran {
        let prints = Arc::new(Mutex::new(String::new()));
        let sink = prints.clone();
        let on_print = Arc::new(move |t: &str| sink.lock().unwrap().push_str(t));
        let clock = Arc::new(RunClock::start(Duration::from_secs(5)));
        let (bridge, mut rx) = Bridge::new(clock);
        let caps = Capabilities {
            bridge,
            tool_bindings: &self.tool_bindings,
            http: self.http,
            command: self.command.clone(),
            mcp: &self.mcp,
            host: &self.host,
        };
        let ctx = context::build(on_print, self.args.clone(), &caps).unwrap();
        drop(caps);
        let skills = super::namespaces::skill_source(&self.skills, script);
        let compiled = match source::compile(&ctx, script, &skills) {
            Ok(c) => c,
            Err(e) => {
                return Ran {
                    result: Err(e),
                    calls: Vec::new(),
                    prints: String::new(),
                }
            }
        };
        let runtime = Arc::new(ctx.runtime().unwrap());
        let vm = rune::Vm::new(runtime.clone(), compiled.unit.clone());
        let run = vm
            .send_execute(rune::Hash::EMPTY, ())
            .unwrap()
            .async_complete();
        let run = limit::with(
            self.limits.memory,
            budget::with(self.limits.instructions, run),
        );
        tokio::pin!(run);
        let mut calls = Vec::new();
        let result = loop {
            tokio::select! {
                biased;
                done = &mut run => break done.into_result(),
                Some(call) = rx.recv() => {
                    let input: serde_json::Value = serde_json::from_str(&call.input).unwrap();
                    let ran = reply(&call.tool, &input).map(|text| super::bridge::Ran {
                        text,
                        is_error: false,
                        exit_code: Some(0),
                    });
                    let _ = call.reply.send(ran);
                    calls.push((call.tool, input, call.path));
                }
            }
        };
        let debug = |v: &rune::Value| {
            rune::Vm::new(runtime.clone(), compiled.unit.clone()).with(|| format!("{v:?}"))
        };
        let result = match result {
            Ok(v) => value::render_return(v, debug),
            Err(e) => Err(e.to_string()),
        };
        let prints = prints.lock().unwrap().clone();
        Ran {
            result,
            calls,
            prints,
        }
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
