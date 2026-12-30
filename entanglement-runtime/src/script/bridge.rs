//! Binding calls from the VM to the dispatch seam (#1019). A binding's
//! future sends one [`BindingCall`] and awaits its reply; the run's driver
//! ([`super::engine`]) receives the calls on the same task, between polls of
//! the VM, and serves them one at a time — so a script's nested calls are
//! serialized however it spawns its futures.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use super::clock::RunClock;

/// A nested call that ran: its text, whether the tool reported an error,
/// and a command's exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Ran {
    pub text: String,
    pub is_error: bool,
    pub exit_code: Option<i32>,
}

/// One binding call: the registered tool to run, its JSON input, and where
/// the outcome goes — how it [`Ran`], or why it never ran or was cut
/// (`Err`), which the script sees as an `Err` value.
pub(super) struct BindingCall {
    pub tool: String,
    pub input: String,
    /// The generated namespace path a call came through (`mcp::gh::search`).
    pub path: Option<String>,
    pub reply: oneshot::Sender<Result<Ran, String>>,
}

/// The VM side of the bridge, cloned into every binding.
#[derive(Clone)]
pub(super) struct Bridge {
    tx: mpsc::UnboundedSender<BindingCall>,
    clock: Arc<RunClock>,
}

impl Bridge {
    pub(super) fn new(clock: Arc<RunClock>) -> (Self, mpsc::UnboundedReceiver<BindingCall>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx, clock }, rx)
    }

    /// Run `tool` with `input` through the seam: its text, or an `Err` when
    /// it was refused, cut, or reported an error.
    pub(super) async fn call(
        &self,
        tool: &str,
        path: Option<String>,
        input: serde_json::Value,
    ) -> Result<String, String> {
        let ran = self.run(tool, path, input).await?;
        if ran.is_error {
            Err(ran.text)
        } else {
            Ok(ran.text)
        }
    }

    /// Run `tool` with `input` through the seam and wait for how it ran.
    pub(super) async fn run(
        &self,
        tool: &str,
        path: Option<String>,
        input: serde_json::Value,
    ) -> Result<Ran, String> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(BindingCall {
                tool: tool.to_string(),
                input: input.to_string(),
                path,
                reply,
            })
            .map_err(|_| "script binding bridge closed".to_string())?;
        wait.await
            .unwrap_or_else(|_| Err("script binding bridge dropped".to_string()))
    }

    /// The run's remaining wall-clock budget in whole seconds, at least 1 —
    /// a [`crate::host_ns::ScriptBinding::budget_key`]'s value.
    pub(super) fn remaining_secs(&self) -> u64 {
        self.clock.remaining().max(Duration::from_secs(1)).as_secs()
    }
}
