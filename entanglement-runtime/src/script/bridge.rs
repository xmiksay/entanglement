//! Binding calls from the VM to the dispatch seam (#1019). A binding's
//! future sends one [`BindingCall`] and awaits its reply; the run's driver
//! ([`super::engine`]) receives the calls on the same task, between polls of
//! the VM, and serves them one at a time — so a script's nested calls are
//! serialized however it spawns its futures.

use tokio::sync::{mpsc, oneshot};

use super::failure::{Code, Error};

/// A nested call that ran: its text, whether the tool reported an error,
/// and a command's exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Ran {
    pub text: String,
    pub is_error: bool,
    pub exit_code: Option<i32>,
    /// A process's streams apart ([`crate::tools::ToolRun::streams`]).
    pub streams: Option<crate::tools::Streams>,
}

/// One binding call: the registered tool to run, its JSON input, and where
/// the outcome goes — how it [`Ran`], or why it never ran or was cut
/// (`Err`), which the script sees as an `Err` value.
pub(super) struct BindingCall {
    pub tool: String,
    pub input: serde_json::Value,
    /// The input key that carries the run's remaining budget — filled when
    /// the call is served, not when the script made it (a future awaited
    /// late must not carry a budget the clock has since spent).
    pub budget_key: Option<&'static str>,
    /// The generated namespace path a call came through (`mcp::gh::search`).
    pub path: Option<String>,
    pub reply: oneshot::Sender<Result<Ran, Error>>,
}

/// The VM side of the bridge, cloned into every binding.
#[derive(Clone)]
pub(super) struct Bridge {
    tx: mpsc::UnboundedSender<BindingCall>,
}

impl Bridge {
    pub(super) fn new() -> (Self, mpsc::UnboundedReceiver<BindingCall>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx }, rx)
    }

    /// Run `tool` with `input` through the seam: its text, or an `Err` when
    /// it was refused, cut, or reported an error.
    pub(super) async fn call(
        &self,
        tool: &str,
        path: Option<String>,
        input: serde_json::Value,
        budget_key: Option<&'static str>,
    ) -> Result<String, Error> {
        let ran = self.run(tool, path, input, budget_key).await?;
        if ran.is_error {
            Err(Error::new(Code::ToolError, ran.text))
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
        budget_key: Option<&'static str>,
    ) -> Result<Ran, Error> {
        let (reply, wait) = oneshot::channel();
        // Closed or dropped only as the run itself ends: the script never
        // sees these.
        self.tx
            .send(BindingCall {
                tool: tool.to_string(),
                input,
                budget_key,
                path,
                reply,
            })
            .map_err(|_| Error::new(Code::ToolError, "script binding bridge closed"))?;
        wait.await
            .unwrap_or_else(|_| Err(Error::new(Code::ToolError, "script binding bridge dropped")))
    }
}
