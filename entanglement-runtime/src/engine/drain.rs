//! The persistence side of an [`Engine`]'s handle (#1028, #1046): the
//! tap's flush barrier, and how long shutdown waits for the tap.

use std::time::Duration;

use entanglement_core::SessionId;
use tokio::task::JoinHandle;

use super::{Engine, EngineBuilder};
use crate::persistence::{FlushError, FlushHandle, FlushUpTo};

impl Engine {
    /// Wait until `session`'s records up to `upto` were appended to the
    /// sink, at most `timeout` — see [`FlushHandle::flush`].
    pub async fn flush(
        &self,
        session: &SessionId,
        upto: FlushUpTo,
        timeout: Duration,
    ) -> Result<(), FlushError> {
        self.flush.flush(session, upto, timeout).await
    }

    /// A clone of the tap's flush barrier handle, to move into a task that
    /// does not hold the engine.
    pub fn flush_handle(&self) -> FlushHandle {
        self.flush.clone()
    }

    /// Stop the executor, shut the engine down and let the persistence tap
    /// write what is still buffered, waiting at most the
    /// [`EngineBuilder::persistence_drain`] (5 s by default). Returns whether
    /// the tap finished in time; past it the tap is detached and keeps
    /// writing in the background for as long as the runtime runs.
    pub async fn shutdown(self) -> bool {
        let drain = self.drain;
        let tap = self.shutdown_with_tap().await;
        let drained = tokio::time::timeout(drain, tap).await.is_ok();
        if !drained {
            tracing::warn!(
                "persistence tap did not drain within {drain:?}; shutting down without it"
            );
        }
        drained
    }

    /// Stop the executor and shut the engine down like [`Self::shutdown`],
    /// but hand back the persistence tap's task instead of waiting for it:
    /// it ends once every buffered record went to the sink, so an embedder
    /// awaits it under its own deadline (or aborts it).
    pub async fn shutdown_with_tap(self) -> JoinHandle<()> {
        self.executor.abort();
        self.holly.shutdown().await;
        self.persistence
    }
}

impl EngineBuilder {
    /// How long [`Engine::shutdown`] waits for the persistence tap to write
    /// what is still buffered (#1046). Default: 5 s. A sink behind a slow
    /// store wants longer; [`Engine::shutdown_with_tap`] waits under the
    /// embedder's own deadline instead.
    pub fn persistence_drain(mut self, drain: Duration) -> Self {
        self.drain = drain;
        self
    }
}
