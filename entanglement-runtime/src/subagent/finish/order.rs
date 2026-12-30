//! One async gate per sub-agent handle (#1026): a retire and a follow-up to
//! the same child are ordered, unrelated children never wait on each other.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use entanglement_core::SessionId;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

type Gate = Arc<AsyncMutex<()>>;

/// The gates in use, by handle. An entry lives while a holder or waiter
/// keeps a clone of its gate, and is pruned by the last one out.
#[derive(Clone, Default)]
pub(super) struct Gates(Arc<Mutex<HashMap<SessionId, Gate>>>);

/// A held gate; dropping it releases the gate and prunes it if unused.
pub(crate) struct Order {
    guard: Option<OwnedMutexGuard<()>>,
    handle: SessionId,
    gates: Gates,
}

impl Gates {
    pub(super) async fn lock(&self, handle: &SessionId) -> Order {
        let gate = self.map().entry(handle.clone()).or_default().clone();
        Order {
            guard: Some(gate.lock_owned().await),
            handle: handle.clone(),
            gates: self.clone(),
        }
    }

    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, Gate>> {
        // Never held across a panic: provably unpoisoned.
        self.0.lock().expect("sub-agent gates mutex poisoned")
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.map().len()
    }
}

impl Drop for Order {
    fn drop(&mut self) {
        drop(self.guard.take());
        let mut map = self.gates.map();
        // Clones are only taken under this lock, so a count of one (the
        // map's own) means nobody holds or awaits it.
        if map
            .get(&self.handle)
            .is_some_and(|g| Arc::strong_count(g) == 1)
        {
            map.remove(&self.handle);
        }
    }
}
