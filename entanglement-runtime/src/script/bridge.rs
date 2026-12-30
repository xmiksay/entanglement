//! Binding calls from the VM to the dispatch seam (#1019). A binding's
//! future sends one [`BindingCall`] and awaits its reply; the run's driver
//! ([`super::engine`]) receives the calls on the same task, between polls of
//! the VM, and serves them one at a time — so a script's nested calls are
//! serialized however it spawns its futures.
//!
//! A binding marshals its arguments into host JSON when the script calls it
//! (the arguments are VM values, which never leave the VM's task), so a
//! call made but not yet served holds a host copy outside the run's memory
//! limit. Every such copy is [`Queued`] against one per-run cap: 100k
//! un-awaited `fs::write(p, s)` futures cannot make 100k copies of `s`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};

use super::failure::{Code, Error};
use super::value::MAX_BYTES;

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
    pub input: Queued,
    /// The input key that carries the run's remaining budget — filled as
    /// the call runs, after its grading (a future awaited late must not
    /// carry a budget the clock has since spent, and an approval must not
    /// key on a number that ticks).
    pub budget_key: Option<&'static str>,
    /// The generated namespace path a call came through (`mcp::gh::search`).
    pub path: Option<String>,
    pub reply: oneshot::Sender<Result<Ran, Error>>,
}

/// A call's marshalled input, its bytes counted against the run's
/// [`MAX_BYTES`] of queued input until it is served or dropped.
pub(super) struct Queued {
    pub json: serde_json::Value,
    bytes: usize,
    held: Arc<AtomicUsize>,
}

impl Drop for Queued {
    fn drop(&mut self) {
        self.held.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// The VM side of the bridge, cloned into every binding.
#[derive(Clone)]
pub(super) struct Bridge {
    tx: mpsc::UnboundedSender<BindingCall>,
    /// Bytes of input held by calls made but not yet served.
    held: Arc<AtomicUsize>,
}

impl Bridge {
    pub(super) fn new() -> (Self, mpsc::UnboundedReceiver<BindingCall>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let held = Arc::default();
        (Self { tx, held }, rx)
    }

    /// Count `json` against the queued-input cap: `Err(too_large)` when the
    /// calls already made and not yet served hold too much.
    pub(super) fn queue(&self, json: serde_json::Value) -> Result<Queued, Error> {
        let bytes = json_bytes(&json);
        let before = self.held.fetch_add(bytes, Ordering::Relaxed);
        let queued = Queued {
            json,
            bytes,
            held: self.held.clone(),
        };
        if before.saturating_add(bytes) > MAX_BYTES {
            return Err(Error::new(
                Code::TooLarge,
                format!(
                    "the arguments of the calls not yet awaited exceed {MAX_BYTES} bytes — \
                     await calls before making more"
                ),
            ));
        }
        Ok(queued)
    }

    /// Run `tool` with `input` through the seam: its text, or an `Err` when
    /// it was refused, cut, or reported an error.
    pub(super) async fn call(
        &self,
        tool: &str,
        path: Option<String>,
        input: Queued,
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
        input: Queued,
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

/// About how many bytes `json` holds: its text, keys and numbers.
fn json_bytes(json: &serde_json::Value) -> usize {
    match json {
        serde_json::Value::String(s) => s.len(),
        serde_json::Value::Array(items) => items.iter().map(json_bytes).sum::<usize>() + 1,
        serde_json::Value::Object(map) => {
            map.iter()
                .map(|(k, v)| k.len() + json_bytes(v))
                .sum::<usize>()
                + 1
        }
        _ => 8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_input_is_capped_until_served_or_dropped() {
        let (bridge, _rx) = Bridge::new();
        let big = serde_json::Value::String("x".repeat(MAX_BYTES / 2 + 1));
        let a = bridge.queue(big.clone()).expect("just over half fits");
        let err = match bridge.queue(big.clone()) {
            Err(e) => e,
            Ok(_) => panic!("two of them overflow"),
        };
        assert_eq!(err.code(), Code::TooLarge);
        drop(a);
        // A refused queue released what it counted; a dropped one too.
        assert_eq!(bridge.held.load(Ordering::Relaxed), 0);
        assert!(bridge.queue(big).is_ok());
    }
}
