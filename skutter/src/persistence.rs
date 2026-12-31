//! The file-backed persistence sink (#932): the library's tap
//! ([`spawn_persistence_subscriber_with_sink`]) writing into a
//! [`SessionStore`]'s conversation layout (#1106).

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use entanglement_core::{Holly, SessionId};
use entanglement_runtime::persistence::{spawn_persistence_subscriber_with_sink, RecordSink};

use crate::session_store::SessionStore;
use entanglement_runtime::session_store::LogRecord;

/// Appends each record to its session's file in its conversation
/// ([`SessionStore::sink_append`]). A conversation's writer closes after
/// any append that leaves it with no live session and no compaction
/// waiting for its successor (the next record reopens it, and closes it
/// again when nothing is live), so a long-lived head holds no lock on a
/// conversation nothing writes.
/// Dropped when the tap ends — after its last record — it closes the writers
/// still open (each conversation's
/// `closed` mark, `.dirty` removed, lock released) and discards rows held
/// for sessions that never started.
pub struct FileSink {
    store: SessionStore,
    written: Mutex<HashSet<SessionId>>,
}

impl FileSink {
    pub fn new(store: SessionStore) -> Self {
        Self {
            store,
            written: Mutex::default(),
        }
    }
}

impl RecordSink for FileSink {
    fn append(&self, root: &SessionId, record: &LogRecord) -> anyhow::Result<()> {
        let write = self.store.sink_append(root, record)?;
        if let Some(conv) = write.conv {
            self.written
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(conv);
        }
        Ok(())
    }
}

impl Drop for FileSink {
    fn drop(&mut self) {
        let written = std::mem::take(self.written.get_mut().unwrap_or_else(|e| e.into_inner()));
        self.store.close_writers(&written);
        self.store.discard_held();
    }
}

/// The library's persistence tap over a [`FileSink`] on `store`. A moved
/// sub-agent's history and its move stay in its own file, in the one
/// conversation; the tap's `Adopted` pointers are not written.
pub fn spawn_persistence_subscriber(
    holly: &Holly,
    store: SessionStore,
) -> tokio::task::JoinHandle<()> {
    spawn_persistence_subscriber_with_sink(holly, Arc::new(FileSink::new(store)))
}
