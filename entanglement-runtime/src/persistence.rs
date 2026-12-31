use crate::session_store::LogRecord;
use entanglement_core::{Holly, SessionId};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::broadcast::error::RecvError;

mod barrier;
mod gap_writer;
mod held;
mod roots;
mod tap;
use barrier::{Barriers, Progress};
pub use barrier::{FlushError, FlushHandle, FlushUpTo};
use gap_writer::GapWriter;

/// A pluggable append target for the persistence tap.
///
/// The tap ([`spawn_persistence_subscriber_with_sink`]) owns the event-sourcing
/// logic — routing every record to its root session, tombstoning broadcast-lag
/// gaps — and hands each finished [`LogRecord`] to a sink. An embedder that
/// persists elsewhere (e.g. a Postgres `assistant_events` table) implements this
/// one method and inherits the tap's gap/lag handling instead of forking the
/// whole subscriber.
///
/// `append` is synchronous (`skutter`'s file sink writes one line). A
/// sink whose backing store can block (network, DB) must **not** block the tap —
/// that starves the broadcast receiver and manufactures the very `Gap`
/// tombstones this trait exists to avoid. Such a sink should put a bounded
/// channel + dedicated writer task behind `append` and return immediately (drop
/// past the bound, surfacing back-pressure as an error, rather than await).
///
/// **Gap ownership** (#723): an `Err` from `append` means "this record is
/// lost", and the tap — not the sink — marks it: it appends a
/// [`LogPayload::Gap`][crate::session_store::LogPayload::Gap] tombstone to the same root, and if that fails too it
/// retries the tombstone before the root's next record (holding that root's
/// records back as further loss until it lands). A broadcast lag is
/// tombstoned the same way. So a sink must either persist a record or
/// return `Err`; one that drops a record *after* returning `Ok` (e.g. its
/// writer task's insert fails later) has hidden the loss from the tap and
/// must write its own `Gap` row for that root, or a resume replays a hole.
/// That row belongs *at the hole*: once an insert fails, the writer must hold
/// back that root's later rows (counting them into the gap) until the `Gap`
/// row lands — the same rule the tap follows — or an async writer persists
/// rows after an unmarked hole, inside what `resumable_prefix` keeps.
///
/// **Wire visibility** (#767): the first failure of an outage is broadcast to
/// every head as `OutEvent::PersistenceDegraded { root, error }`, with
/// `error` taken from [`public_error`][RecordSink::public_error] — never the
/// raw error chain, which may carry paths, hosts or DSNs.
pub trait RecordSink: Send + Sync {
    fn append(&self, root: &SessionId, record: &LogRecord) -> anyhow::Result<()>;

    /// The wire-safe summary of an `append` error. The default keeps only
    /// the top-level message (no `context` chain), with control characters
    /// stripped, cut to [`PUBLIC_ERROR_MAX`] chars. Override to say less.
    fn public_error(&self, error: &anyhow::Error) -> String {
        public_error_summary(error)
    }

    /// Restart `root`'s retention clock: the tap calls it on the root a moved
    /// sub-agent's history lives in when it points the adopting root at it
    /// (ADR-0234), so a stat-only retention keeps it. Best-effort; the
    /// default does nothing, and `skutter` keeps the default: its conversation
    /// store holds a moved session's history in the one conversation (ADR-0277).
    fn touch(&self, root: &SessionId) {
        let _ = root;
    }
}

/// The longest [`RecordSink::public_error`] default, in chars.
pub const PUBLIC_ERROR_MAX: usize = 200;

fn public_error_summary(error: &anyhow::Error) -> String {
    let clean: String = error
        .to_string()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if clean.chars().count() <= PUBLIC_ERROR_MAX {
        return clean;
    }
    let mut cut: String = clean.chars().take(PUBLIC_ERROR_MAX - 1).collect();
    cut.push('…');
    cut
}

/// Records a [`LogPayload::Gap`][crate::session_store::LogPayload::Gap] tombstone into every known root session
/// (via the [`GapWriter`], so a tombstone the sink refuses stays pending).
///
/// The persistence tap reads Holly's lossy broadcast; a fast turn (long
/// streamed answer + many tool round-trips) can outrun the sink and drop a
/// contiguous run of events (`RecvError::Lagged`). The log stays well-formed,
/// so replay would otherwise fold an incomplete history into a wrong `Context`
/// with no error surfaced (#104). A tombstone poisons the affected roots so
/// [`crate::session_store::integrity_gap`] makes resume refuse.
///
/// A lag gives no signal *which* session lost records, so every known root is
/// marked — conservatively correct: the data is genuinely gone and cannot be
/// attributed. Before any `SessionStarted` is seen there is no root to mark and
/// nothing yet resumable, so the drop is only warned.
fn record_gap(
    writer: &mut GapWriter,
    roots: &HashMap<SessionId, SessionId>,
    dropped: u64,
    kind: &str,
) {
    let unique: HashSet<&SessionId> = roots.values().collect();
    if unique.is_empty() {
        tracing::warn!(
            "Persistence lagged ({dropped} {kind} records) before any session root was known; \
             no tombstone written"
        );
        return;
    }
    for root in unique {
        writer.gap(root, dropped);
    }
}

/// Spawns the persistence tap: it hands every inbound `InMsg` and outbound
/// `OutEvent` to `sink`, routed to its root session, so each root's records
/// form one self-contained resumable log.
///
/// It subscribes to the outbound event stream *and* the inbound message fan-out
/// (`holly.subscribe_inbound()`), so replay reconstructs user turns from the
/// logged `InMsg::Prompt` records — without them `Session::replay` folds zero
/// user messages and a resumed session appears to forget the conversation.
///
/// `InMsg::Resume` is not appended (it carries the whole prior log →
/// recursion/bloat); the tap only seeds `roots` from the log it replays (not
/// a copy's, `Holly::resume_copy`), so a sub-agent resumed by its own id
/// while its ancestors stay down keeps logging to the root it started under
/// (#1025). A session's root once known — seen start, or seeded — is kept
/// when it re-announces its start under a parent it was moved to.
/// `InMsg::Spawn` itself is never appended verbatim — persisting it the moment it
/// arrives would start a stray one-record child log (`roots` can't resolve the
/// child to its parent's root until the child's `SessionStarted` shows up).
/// Instead its `prompt` is cached (`pending_spawn_prompts`) and, once that
/// `SessionStarted` is observed and `roots` correctly resolves the child, a
/// synthesized `InMsg::Prompt { session: child, .. }` record is appended right
/// after it (#421) — so replay reconstructs the user-role instruction that
/// framed the child's first turn, not just the assistant's eventual reply. The
/// cache entry is consumed on first use, so a resumed child's re-announced
/// `SessionStarted` (no matching cache entry — resume never re-sends `Spawn`)
/// never re-synthesizes or duplicates the record. The supervisor-global query
/// `InMsg::ListSessions` and its session-less reply `OutEvent::SessionList`
/// carry no durable state, so they are skipped too (#160).
///
/// A `roots` map, folded from `SessionStarted { root, parent }`, routes every
/// record (root + spawned children) to the **root's** log. An inbound record
/// of a session whose root is not known yet (a lazy root's first prompt, a
/// message that queued behind a `SessionLoader`) is held back — and every
/// later one of that session behind it, in order — until its root resolves:
/// a `Resume` seeding it, or that session's first `Out` record. An `Error`
/// or `Done` of a session with no known root is held the same way, in order:
/// it may be a live lazy root's whose `SessionStarted` has not arrived yet,
/// or a refusal of an id nothing will start (a refused or failed load, an
/// unknown id). What never resolves is dropped with a warning at shutdown —
/// written under its own id it would start a stray root log. At most
/// `HELD_CAP` records are held, the oldest dropped past it with a warning and
/// tombstoned as a `Gap` in its root once that resolves (#723).
///
/// A session keeps logging to the root it started under even after core
/// re-links it under a compaction successor (`OutEvent::ParentChanged`,
/// ADR-0234): moving its history would mean re-reading the sink. Instead the
/// adopting root gets a [`LogPayload::Adopted`] pointer for a resume to
/// follow.
///
/// Routing and tombstoning lost records (broadcast lag *and* a failed
/// `append`) as `Gap`s live here, so every sink inherits them.
pub fn spawn_persistence_subscriber_with_sink(
    holly: &Holly,
    sink: Arc<dyn RecordSink>,
) -> tokio::task::JoinHandle<()> {
    spawn_persistence_tap(holly, sink).task
}

/// A running persistence tap: its task, which ends once the engine has shut
/// down and every buffered record went to the sink, and the handle on its
/// flush barrier (#1028).
pub struct PersistenceTap {
    pub task: tokio::task::JoinHandle<()>,
    pub flush: FlushHandle,
}

/// [`spawn_persistence_subscriber_with_sink`], keeping the tap's
/// [`FlushHandle`] — what [`crate::Engine::flush`] awaits.
pub fn spawn_persistence_tap(holly: &Holly, sink: Arc<dyn RecordSink>) -> PersistenceTap {
    let mut events = holly.subscribe();
    let mut inbound = holly.subscribe_inbound();
    // Weak, so the tap still ends when the engine does (see `PersistenceSignal`).
    let signal = holly.persistence_signal();
    let (flush, mut requests) = FlushHandle::new();

    let task = tokio::spawn(async move {
        let mut writer = GapWriter::new(sink, signal);
        let mut tap = tap::Tap::default();
        let mut progress = Progress::default();
        let mut barriers = Barriers::default();
        // Each side closes independently on shutdown (the supervisor drops the
        // inbound sender when it exits, then sessions drop the outbound senders).
        // Keep draining the still-open side so buffered events aren't lost — a
        // one-shot `run` shuts the engine down the instant the turn ends.
        let mut in_open = true;
        let mut out_open = true;
        let mut requests_open = true;
        // A barrier was just taken: the next turn consumes a record first if
        // one is queued, so a stream of requests never starves the records.
        let mut took_request = false;

        while in_open || out_open {
            let records_queued =
                (in_open && !inbound.is_empty()) || (out_open && !events.is_empty());
            let yield_to_records = std::mem::take(&mut took_request) && records_queued;
            // A barrier is taken first (at most one per record while any is
            // queued), so what it snapshots as queued is exactly what was
            // broadcast before it. Then inbound: a `Prompt`
            // is causally before the outbound events it produces, so
            // draining inbound first keeps `In` records ahead of their
            // paired `Out` records on disk (record pairing on replay assumes
            // that order).
            tokio::select! {
                biased;

                request = requests.recv(), if requests_open && !yield_to_records => {
                    took_request = true;
                    match request {
                        Some(request) => {
                            let queued = (inbound.len() as u64, events.len() as u64);
                            barriers.register(request, &progress, queued);
                        }
                        None => requests_open = false,
                    }
                },

                in_msg = inbound.recv(), if in_open => match in_msg {
                    Ok(msg) => {
                        progress.inbound(1);
                        tap.on_in(&mut writer, msg);
                    }
                    Err(RecvError::Lagged(n)) => {
                        tracing::warn!("Persistence lagged, skipped {n} inbound messages");
                        progress.inbound(n);
                        record_gap(&mut writer, &tap.roots, n, "inbound");
                    }
                    Err(RecvError::Closed) => in_open = false,
                },

                out = events.recv(), if out_open => match out {
                    Ok(ev) => {
                        progress.event(&ev);
                        tap.on_out(&mut writer, ev);
                    }
                    Err(RecvError::Lagged(n)) => {
                        tracing::warn!("Persistence lagged, skipped {n} outbound events");
                        progress.outbound(n);
                        record_gap(&mut writer, &tap.roots, n, "outbound");
                    }
                    Err(RecvError::Closed) => out_open = false,
                },
            }
            barriers.settle(&progress, &tap, &writer);
        }
        writer.flush_all();
        // Requests that raced the end: everything is consumed now.
        requests.close();
        while let Ok(request) = requests.try_recv() {
            barriers.register(request, &progress, (0, 0));
        }
        barriers.close(&progress, &tap, &writer);
        tap.finish();
    });
    PersistenceTap { task, flush }
}

#[cfg(test)]
mod tests;
