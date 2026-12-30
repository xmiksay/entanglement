use crate::session_store::{LogPayload, LogRecord};
use entanglement_core::{Holly, InMsg, OutEvent, SessionId};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::broadcast::error::RecvError;

mod gap_writer;
mod roots;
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
/// `append` is synchronous (`skutter`'s file sink writes one `writeln!`). A
/// sink whose backing store can block (network, DB) must **not** block the tap —
/// that starves the broadcast receiver and manufactures the very `Gap`
/// tombstones this trait exists to avoid. Such a sink should put a bounded
/// channel + dedicated writer task behind `append` and return immediately (drop
/// past the bound, surfacing back-pressure as an error, rather than await).
///
/// **Gap ownership** (#723): an `Err` from `append` means "this record is
/// lost", and the tap — not the sink — marks it: it appends a
/// [`LogPayload::Gap`] tombstone to the same root, and if that fails too it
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
    /// default does nothing.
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

/// Records a [`LogPayload::Gap`] tombstone into every known root session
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
/// recursion/bloat); the tap only seeds `roots` from the log it replays, so a
/// sub-agent resumed by its own id while its ancestors stay down keeps
/// logging to the root it started under (#1025).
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
/// message that queued behind a `SessionLoader`) is held back and written
/// just ahead of that session's first `Out` record, under the root it
/// resolves — or, if none ever follows, under its own id.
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
    let mut events = holly.subscribe();
    let mut inbound = holly.subscribe_inbound();
    // Weak, so the tap still ends when the engine does (see `PersistenceSignal`).
    let signal = holly.persistence_signal();

    tokio::spawn(async move {
        let mut writer = GapWriter::new(sink, signal);
        // session id → its root session id.
        let mut roots = roots::Roots::new();
        // Inbound records of a session whose root is not known yet (a
        // message that queued behind a `SessionLoader`, a lazy root's first
        // prompt), written ahead of its first `Out` once that resolves it.
        let mut unrooted: HashMap<SessionId, Vec<LogRecord>> = HashMap::new();
        // child session id → its spawn-initiating prompt text, cached from
        // `InMsg::Spawn` until the child's `SessionStarted` resolves its root
        // (#421); consumed (removed) the moment it's synthesized into a record.
        let mut pending_spawn_prompts: HashMap<SessionId, String> = HashMap::new();
        // new parent → (moved session, its history's root) adoption pointers
        // waiting for that parent's `SessionStarted` to resolve the root they
        // go into: core announces the move before the successor's own start.
        let mut pending_adoptions: HashMap<SessionId, Vec<(SessionId, SessionId)>> = HashMap::new();
        // Each side closes independently on shutdown (the supervisor drops the
        // inbound sender when it exits, then sessions drop the outbound senders).
        // Keep draining the still-open side so buffered events aren't lost — a
        // one-shot `run` shuts the engine down the instant the turn ends.
        let mut in_open = true;
        let mut out_open = true;

        while in_open || out_open {
            // Bias toward inbound: a `Prompt` is causally before the outbound
            // events it produces, so draining inbound first keeps `In` records
            // ahead of their paired `Out` records on disk (record pairing on
            // replay assumes that order).
            tokio::select! {
                biased;

                in_msg = inbound.recv(), if in_open => match in_msg {
                    Ok(msg) => {
                        // A `Spawn`'s prompt is cached, not appended directly —
                        // `roots` can't resolve the child until its
                        // `SessionStarted` arrives (see the doc comment above).
                        if let InMsg::Spawn { session: child, prompt, .. } = &msg {
                            // An empty prompt queues no turn (a fork #786,
                            // `heads::start_fresh` #752): logging it would
                            // replay a blank user message the live session
                            // never had, and shift `/rewind`'s numbering.
                            if !prompt.is_empty() {
                                pending_spawn_prompts.insert(child.clone(), prompt.clone());
                            }
                            continue;
                        }
                        // Resume is not logged (recursion/bloat), only
                        // learned from: the roots of the sessions it revives
                        // (#1025). The supervisor-global ListSessions carries
                        // no durable state (#160).
                        if let InMsg::Resume { records, .. } = &msg {
                            roots::seed(&mut roots, records);
                            continue;
                        }
                        if matches!(msg, InMsg::ListSessions { .. }) {
                            continue;
                        }
                        let Some(session_id) = msg.session().cloned() else {
                            continue;
                        };
                        let record = LogRecord::new(session_id.clone(), LogPayload::In(msg));
                        match roots.get(&session_id) {
                            Some(root) => writer.append(root, &record, "inbound message"),
                            None => unrooted.entry(session_id).or_default().push(record),
                        }
                    }
                    Err(RecvError::Lagged(n)) => {
                        tracing::warn!("Persistence lagged, skipped {n} inbound messages");
                        record_gap(&mut writer, &roots, n, "inbound");
                    }
                    Err(RecvError::Closed) => in_open = false,
                },

                out = events.recv(), if out_open => match out {
                    Ok(ev) => {
                        // A session-less event — a query reply (SessionList,
                        // #160) or an engine-global transition — is transient,
                        // never persisted. That includes this tap's own
                        // `PersistenceDegraded`/`Recovered` (#767), so an outage
                        // signal never feeds back into the failing sink.
                        let Some(session_id) = ev.session().cloned() else {
                            continue;
                        };
                        // Live-only display data (a script's nested calls,
                        // ADR-0233) is derived, not history: logging it would
                        // only grow the file with records replay ignores.
                        if ev.is_live_only() {
                            continue;
                        }
                        // Pointers that waited for this session's root
                        // (below), written once its own start is logged.
                        let mut adopted_here = Vec::new();
                        if let OutEvent::SessionStarted { session, parent, root, .. } = &ev {
                            adopted_here = pending_adoptions.remove(session).unwrap_or_default();
                            // A parent this tap never learned keeps the root
                            // a `Resume` seeded for the session, if any.
                            let root_id = if *root {
                                session.clone()
                            } else {
                                parent
                                    .as_ref()
                                    .and_then(|p| roots.get(p))
                                    .or_else(|| roots.get(session))
                                    .cloned()
                                    .unwrap_or_else(|| session.clone())
                            };
                            roots.insert(session.clone(), root_id);
                        }
                        let root = roots
                            .get(&session_id)
                            .cloned()
                            .unwrap_or_else(|| session_id.clone());
                        for record in unrooted.remove(&session_id).unwrap_or_default() {
                            writer.append(&root, &record, "inbound message");
                        }
                        let moved_to = match &ev {
                            OutEvent::ParentChanged { parent, .. } => Some(parent.clone()),
                            _ => None,
                        };
                        let record = LogRecord::new(session_id.clone(), LogPayload::Out(ev));
                        writer.append(&root, &record, "outbound event");
                        // The move stays logged with the session's history
                        // (above); the adopting root gets a pointer to it.
                        if let Some(parent) = moved_to {
                            match roots.get(&parent).cloned() {
                                Some(dst) => adopt(&mut writer, &dst, session_id.clone(), root.clone()),
                                None => pending_adoptions
                                    .entry(parent)
                                    .or_default()
                                    .push((session_id.clone(), root.clone())),
                            }
                        }
                        // The child's root is now resolvable — synthesize its
                        // spawn-initiating prompt right after `SessionStarted` so
                        // it pairs (via `pair_records`) with the child's own next
                        // event, not `SessionStarted` itself (#421).
                        if let Some(prompt) = pending_spawn_prompts.remove(&session_id) {
                            let synthesized = InMsg::prompt(session_id.clone(), prompt);
                            let record = LogRecord::new(session_id, LogPayload::In(synthesized));
                            writer.append(&root, &record, "synthesized spawn prompt");
                        }
                        for (moved, from) in adopted_here {
                            adopt(&mut writer, &root, moved, from);
                        }
                    }
                    Err(RecvError::Lagged(n)) => {
                        tracing::warn!("Persistence lagged, skipped {n} outbound events");
                        record_gap(&mut writer, &roots, n, "outbound");
                    }
                    Err(RecvError::Closed) => out_open = false,
                },
            }
        }
        // Never resolved (no event of theirs followed): their own log, as
        // a record before its session's start always went.
        for (session, records) in unrooted {
            for record in records {
                writer.append(&session, &record, "inbound message");
            }
        }
        writer.flush_all();
    })
}

/// Write an adoption pointer for `moved` (whose history is in root `from`)
/// into root `dst` (ADR-0234) — nothing when both are the same file, where the
/// move is already beside the history.
fn adopt(writer: &mut GapWriter, dst: &SessionId, moved: SessionId, from: SessionId) {
    if dst != &from {
        writer.touch(&from);
        let record = LogRecord::new(moved, LogPayload::Adopted { from });
        writer.append(dst, &record, "adoption pointer");
    }
}

#[cfg(test)]
mod tests;
