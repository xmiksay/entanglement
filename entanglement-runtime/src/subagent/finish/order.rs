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
    // Fields drop in declaration order: the gate is released, then pruned.
    _guard: OwnedMutexGuard<()>,
    _prune: Prune,
}

/// Prunes its handle's gate on drop when nobody else holds or awaits it.
struct Prune {
    handle: SessionId,
    gates: Gates,
}

/// A pending lock: dropped as one value whether the await completes or is
/// cancelled, so the future's gate clone always goes before the prune check
/// — a cancelled waiter that was the last one on a gate still prunes it.
struct Waiting<F> {
    lock: F,
    prune: Prune,
}

impl Gates {
    pub(super) async fn lock(&self, handle: &SessionId) -> Order {
        let gate = self.map().entry(handle.clone()).or_default().clone();
        let mut waiting = Waiting {
            lock: Box::pin(gate.lock_owned()),
            prune: Prune {
                handle: handle.clone(),
                gates: self.clone(),
            },
        };
        let guard = waiting.lock.as_mut().await;
        Order {
            _guard: guard,
            _prune: waiting.prune,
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

impl Drop for Prune {
    fn drop(&mut self) {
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
