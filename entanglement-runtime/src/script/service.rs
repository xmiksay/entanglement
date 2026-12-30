//! Serving one binding call: it goes through the dispatch seam (ADR-0227) —
//! the same ladder a model-issued call climbs — and its outcome goes back to
//! the waiting binding. Every call is reported live as a `NestedCall`
//! (capped, with one closing summary — ADR-0233) — here, since every binding
//! call of every run passes through. Before each call a background run
//! follows its session's compaction (ADR-0241), and every run re-reads its
//! session's mode (ADR-0243).

use std::path::PathBuf;

use crate::tool_runner::{Call, Dispatcher, Outcome, ScriptCall, Via};

use super::activity::NestedCalls;
use super::bridge::{BindingCall, Ran};

/// A run's server of binding calls.
pub(super) struct Service<'a> {
    pub dispatcher: &'a mut Dispatcher,
    pub workdir: Option<&'a (PathBuf, PathBuf)>,
    pub script: &'a ScriptCall,
    pub request_id: &'a str,
    pub report: NestedCalls,
    pub adopted: bool,
}

impl Service<'_> {
    /// Serve `call`. `false` when a `Stop` unwound its approval park: the
    /// run is over, and no reply is owed to anyone.
    pub(super) async fn serve(&mut self, call: BindingCall) -> bool {
        let d = &mut *self.dispatcher;
        let input = self
            .workdir
            .and_then(|(root, wd)| {
                crate::path_grading::rewrite(&d.tools, root, Some(wd), &call.tool, &call.input)
            })
            .unwrap_or(call.input);
        // Between calls, never mid-call: one already graded as the
        // predecessor finishes as it began (ADR-0238 moves its card).
        if let Some(successor) = d.follow_session(self.script) {
            self.report.rehome(successor);
            self.adopted = true;
        }
        self.report.begin(&d.tools, &call.tool, &input);
        // The nested call's own id: the head's Approve/Reject matches it.
        let nested = Call {
            request_id: format!("{}:script:{}", self.request_id, call.tool),
            tool: call.tool.clone(),
            input,
            envelope: None,
            script_path: call.path,
        };
        let run = d.run(nested, Via::Script(self.script));
        let outcome = if self.adopted {
            crate::exec_scope::without_exec_seq(run).await
        } else {
            run.await
        };
        let (result, failed) = match outcome {
            None => return false,
            Some(Outcome::Refused(why) | Outcome::TimedOut(why)) => (Err(why), true),
            Some(Outcome::Ran {
                content,
                is_error,
                exit_code,
                ..
            }) => {
                let ran = Ran {
                    text: entanglement_core::content_text(&content),
                    is_error,
                    exit_code,
                };
                (Ok(ran), is_error)
            }
        };
        self.report.end(failed);
        let _ = call.reply.send(result);
        true
    }
}
