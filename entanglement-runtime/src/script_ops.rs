//! Background-script registry shared by `script` (the launcher) and `poll`
//! (the joiner, #637, ADR-0185). A `script` call with `background: true` registers
//! here owned by the launching session and returns immediately with an `x-`
//! handle (ADR-0164); the detached script's `print` output streams into the
//! entry and `poll` drains it incrementally — the same destructive-delta
//! contract as a `j-` job handle.
//!
//! Deliberately its own registry rather than a task-backed
//! [`crate::jobs::JobRegistry`] variant: a script is an in-process async
//! task, not an OS process — there is no process group to SIGKILL, no exit
//! code, and no stdout/stderr pipes to drain. "Kill" is the [`StopSignal`]
//! the run's driver selects on (#1019): a `poll` with `kill: true` trips it
//! and the run's future is dropped — an in-flight binding call with it
//! (whose own drop guard, e.g. a command's process-group kill, fires),
//! except a tracked file write, which finishes and records on its own task.
//!
//! Buffering, waiting, ownership, and eviction all mirror `JobRegistry`
//! deliberately (#605/#621): a capped buffer dropping the oldest bytes, a
//! [`Notify`] woken on new output and on finish so a poll can wait instead of
//! busy-draining, owner-scoped visibility where a wrong owner is
//! indistinguishable from an unknown handle, and a lazy TTL/count sweep of
//! finished entries from `register`/`poll`. Running scripts are never evicted.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{watch, Notify};

use entanglement_core::{mint_id, IdKind, SessionId};

/// Retention cap for a not-yet-polled script's output — same bound and same
/// keep-the-tail policy as a job's per-stream buffer.
const MAX_SCRIPT_BUFFER: usize = 256 * 1024;
/// Append `text` to a script's output `buf`, keeping the tail: the oldest
/// bytes past [`MAX_SCRIPT_BUFFER`] go, counted in `dropped`. The one bound
/// on print output, background and foreground alike (#1019) — a script's
/// prints live outside its memory limit.
pub(crate) fn push_capped(buf: &mut Vec<u8>, dropped: &mut u64, text: &str) {
    buf.extend_from_slice(text.as_bytes());
    if buf.len() > MAX_SCRIPT_BUFFER {
        let overflow = buf.len() - MAX_SCRIPT_BUFFER;
        buf.drain(0..overflow);
        *dropped += overflow as u64;
    }
}

/// How long a finished entry survives before eviction.
const SCRIPT_TTL: Duration = Duration::from_secs(15 * 60);
/// Hard cap on finished entries, independent of the TTL.
const MAX_FINISHED_SCRIPTS: usize = 200;

#[derive(Default)]
struct ScriptState {
    output: Vec<u8>,
    /// Bytes dropped from the front of the buffer since the last poll because
    /// the cap was hit — surfaced so a poll never silently loses output.
    dropped: u64,
    finished: bool,
    /// The script ended in an error (an uncaught exception, the deadline, or
    /// the stop flag) — mirrors the blocking path's `is_error` (ADR-0176).
    is_error: bool,
    /// Terminated by its stop signal (a `poll` `kill: true`), not by
    /// its own completion or deadline.
    stopped: bool,
    /// Terminated by the engine-enforced wall-clock deadline.
    timed_out: bool,
    /// Set alongside `finished` — the eviction clock starts here.
    finished_at: Option<Instant>,
}

/// A run's stop request (#1019): tripped by a `poll` `kill: true`; the
/// run's driver awaits [`tripped`](Self::tripped) and drops the script.
#[derive(Clone, Debug)]
pub struct StopSignal(Arc<watch::Sender<bool>>);

impl Default for StopSignal {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(false)))
    }
}

impl StopSignal {
    pub fn new() -> Self {
        Self::default()
    }

    /// Request the stop. Idempotent.
    pub fn trip(&self) {
        self.0.send_replace(true);
    }

    pub fn is_tripped(&self) -> bool {
        *self.0.borrow()
    }

    /// Resolves once [`trip`](Self::trip) was called (at once if it was).
    pub async fn tripped(&self) {
        let mut rx = self.0.subscribe();
        // The sender lives in `self`, so the channel never closes here.
        let _ = rx.wait_for(|stop| *stop).await;
    }
}

/// One registered background script. The launcher holds an `Arc` to stream
/// output and record the terminal state; the registry holds another for
/// `poll`/listing.
pub struct ScriptOp {
    label: String,
    /// The session that launched this script — `None` leaves it visible to any
    /// poller (mirrors an ownerless job). Locked only so a compaction
    /// successor can take it over (ADR-0231).
    owner: Mutex<Option<SessionId>>,
    /// The stop signal the run's driver selects on.
    stop: StopSignal,
    timeout: Duration,
    started: Instant,
    state: Mutex<ScriptState>,
    /// Woken on every appended chunk and on finish, so a poll can wait.
    notify: Notify,
}

impl ScriptOp {
    /// Stream a chunk of script output (a `print` line, or the final result
    /// line) into the buffer, waking any parked poll.
    pub fn append_output(&self, text: &str) {
        {
            let mut st = self.state.lock().expect("script state poisoned");
            let st = &mut *st;
            push_capped(&mut st.output, &mut st.dropped, text);
        }
        self.notify.notify_waiters();
    }

    /// Record the run's deadline firing, so the terminal state can
    /// distinguish a timeout from an ordinary script error.
    pub fn mark_timed_out(&self) {
        self.state.lock().expect("script state poisoned").timed_out = true;
    }

    /// Record the terminal state: append the final result/error line, flip
    /// `finished`, and wake any parked poll. `stopped` is derived here — an
    /// errored script whose stop signal is tripped (and whose deadline never
    /// fired) was killed.
    pub fn finish(&self, final_text: &str, is_error: bool) {
        {
            let mut st = self.state.lock().expect("script state poisoned");
            let st = &mut *st;
            push_capped(&mut st.output, &mut st.dropped, final_text);
            st.finished = true;
            st.is_error = is_error;
            st.stopped = is_error && !st.timed_out && self.stop.is_tripped();
            st.finished_at = Some(Instant::now());
        }
        self.notify.notify_waiters();
    }
}

/// A single `poll` read: the output accumulated since the previous poll plus
/// the current status.
pub struct ScriptPoll {
    pub label: String,
    pub running: bool,
    pub is_error: bool,
    pub stopped: bool,
    pub timed_out: bool,
    pub output: Vec<u8>,
    pub dropped: u64,
    pub timeout_secs: u64,
}

/// One entry in a pending-operations listing (#607, ADR-0161 §6) — ownerless
/// entries are never listed, mirroring [`crate::jobs::JobOpInfo`].
pub struct ScriptOpInfo {
    pub session: SessionId,
    pub handle: String,
    pub label: String,
    pub running: bool,
    pub elapsed: Duration,
}

/// Shared, cheaply-cloned registry of background scripts. One instance is
/// built at startup and handed to both the `script` launcher and the `poll`
/// joiner.
#[derive(Clone)]
pub struct ScriptRegistry {
    inner: Arc<Inner>,
}

struct Inner {
    scripts: Mutex<HashMap<String, Arc<ScriptOp>>>,
}

impl Default for ScriptRegistry {
    fn default() -> Self {
        Self {
            inner: Arc::new(Inner {
                scripts: Mutex::new(HashMap::new()),
            }),
        }
    }
}

impl ScriptRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a background script owned by `owner`, returning its handle and
    /// the entry the launcher streams output into. `stop` is the kill signal
    /// the run's driver selects on; `timeout` is the run's wall-clock budget,
    /// kept here only for the poll header.
    pub fn register(
        &self,
        label: String,
        owner: Option<SessionId>,
        timeout: Duration,
        stop: StopSignal,
    ) -> (String, Arc<ScriptOp>) {
        self.evict_expired();
        let op = Arc::new(ScriptOp {
            label,
            owner: Mutex::new(owner),
            stop,
            timeout,
            started: Instant::now(),
            state: Mutex::new(ScriptState::default()),
            notify: Notify::new(),
        });
        let id = mint_id(IdKind::Script, None);
        self.inner
            .scripts
            .lock()
            .expect("script registry poisoned")
            .insert(id.clone(), op.clone());
        (id, op)
    }

    /// Poll a script for output since the last poll, waiting up to
    /// `timeout_secs` (`0` = unbounded) for new output or finish. `caller`
    /// must own the script (or it must be ownerless) or this returns `None` —
    /// indistinguishable from an unknown handle. `kill` trips the stop
    /// signal and returns immediately with whatever is buffered — the run's
    /// driver drops the script, so a later poll (not this one) reports the
    /// killed terminal state.
    pub async fn poll(
        &self,
        id: &str,
        caller: &SessionId,
        kill: bool,
        timeout_secs: u64,
    ) -> Option<ScriptPoll> {
        self.evict_expired();
        let op = self
            .inner
            .scripts
            .lock()
            .expect("script registry poisoned")
            .get(id)
            .cloned()?;
        if !owner_allows(&op.owner(), caller) {
            return None;
        }
        if kill {
            op.stop.trip();
            return Some(snapshot(&op));
        }
        let deadline =
            (timeout_secs != 0).then(|| Instant::now() + Duration::from_secs(timeout_secs));
        loop {
            // Registered *before* the ready-check (the standard `Notify`
            // pattern) so a notification fired between the check and the
            // `.await` below is never missed.
            let notified = op.notify.notified();
            if has_new(&op) {
                break;
            }
            match deadline {
                None => notified.await,
                Some(dl) => {
                    let remaining = dl.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let _ = tokio::time::timeout(remaining, notified).await;
                }
            }
        }
        Some(snapshot(&op))
    }

    /// Snapshot every entry for a pending-operations listing, optionally
    /// scoped to one session. Ownerless entries are never listed. Sorted by
    /// handle for a deterministic reply.
    pub fn snapshot_ops(&self, session: Option<&SessionId>) -> Vec<ScriptOpInfo> {
        let scripts = self.inner.scripts.lock().expect("script registry poisoned");
        let mut list: Vec<ScriptOpInfo> = scripts
            .iter()
            .filter_map(|(handle, op)| {
                let owner = op.owner()?;
                if session.is_some_and(|s| s != &owner) {
                    return None;
                }
                Some(ScriptOpInfo {
                    session: owner,
                    handle: handle.clone(),
                    label: op.label.clone(),
                    running: !op.state.lock().expect("script state poisoned").finished,
                    elapsed: op.started.elapsed(),
                })
            })
            .collect();
        list.sort_by(|a, b| a.handle.cmp(&b.handle));
        list
    }

    /// Move every script `from` owns to `to` (ADR-0231): a compaction
    /// successor inherits its retired predecessor's background work. Returns
    /// how many moved.
    pub fn reassign_owner(&self, from: &SessionId, to: &SessionId) -> usize {
        let scripts = self.inner.scripts.lock().expect("script registry poisoned");
        let mut moved = 0;
        for op in scripts.values() {
            let mut owner = op.owner.lock().expect("script owner poisoned");
            if owner.as_ref() == Some(from) {
                *owner = Some(to.clone());
                moved += 1;
            }
        }
        moved
    }

    /// Remove finished entries past [`SCRIPT_TTL`], then trim to
    /// [`MAX_FINISHED_SCRIPTS`] (oldest-finished first). Running scripts are
    /// never touched. Called lazily from `register`/`poll` (#621).
    fn evict_expired(&self) {
        let now = Instant::now();
        let mut scripts = self.inner.scripts.lock().expect("script registry poisoned");
        scripts.retain(|_, op| {
            let st = op.state.lock().expect("script state poisoned");
            match st.finished_at {
                Some(at) => now.duration_since(at) < SCRIPT_TTL,
                None => true,
            }
        });
        let mut finished: Vec<(String, Instant)> = scripts
            .iter()
            .filter_map(|(id, op)| {
                let st = op.state.lock().expect("script state poisoned");
                st.finished_at.map(|at| (id.clone(), at))
            })
            .collect();
        if finished.len() > MAX_FINISHED_SCRIPTS {
            finished.sort_by_key(|(_, at)| *at);
            for (id, _) in &finished[..finished.len() - MAX_FINISHED_SCRIPTS] {
                scripts.remove(id);
            }
        }
    }
}

impl ScriptOp {
    fn owner(&self) -> Option<SessionId> {
        self.owner.lock().expect("script owner poisoned").clone()
    }
}

/// Whether `caller` may read a script owned by `owner` — an ownerless entry is
/// visible to anyone; an owned one only to its owner (mirrors jobs, #605).
fn owner_allows(owner: &Option<SessionId>, caller: &SessionId) -> bool {
    owner.as_ref().is_none_or(|o| o == caller)
}

/// Whether `op` has something a poll hasn't seen yet: unconsumed output or a
/// terminal status. Peeks without draining.
fn has_new(op: &ScriptOp) -> bool {
    let st = op.state.lock().expect("script state poisoned");
    !st.output.is_empty() || st.finished
}

/// Drain `op`'s buffer into a [`ScriptPoll`] snapshot (`mem::take`, so a poll
/// is destructive and incremental).
fn snapshot(op: &ScriptOp) -> ScriptPoll {
    let mut st = op.state.lock().expect("script state poisoned");
    ScriptPoll {
        label: op.label.clone(),
        running: !st.finished,
        is_error: st.is_error,
        stopped: st.stopped,
        timed_out: st.timed_out,
        output: std::mem::take(&mut st.output),
        dropped: std::mem::take(&mut st.dropped),
        timeout_secs: op.timeout.as_secs(),
    }
}

#[cfg(test)]
mod tests;
