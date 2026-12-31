# Embedding §3 — Custom persistence

> Part of the [embedding guide](../embedding.md).

## 3. Custom persistence: tap → sink → lazy `resume`

The persistence layer
(`entanglement-runtime/src/persistence.rs`,
[ADR-0020](../adr/archive/0020-event-sourced-session-persistence.md)) is split
into a fixed *tap* and a pluggable *sink* (#313), so a DB-backed embedder
implements one trait instead of forking the subscriber. The library ships no
sink and stores nothing on disk (#932); `skutter`'s JSONL `FileSink` and
`SessionStore` are one example:

```rust
pub trait RecordSink: Send + Sync {
    fn append(&self, root: &SessionId, record: &LogRecord) -> anyhow::Result<()>;
    // Defaulted: the top-level message only, control chars stripped, ≤200 chars.
    fn public_error(&self, error: &anyhow::Error) -> String { /* … */ }
}
```

The tap `Engine::builder(.., sink)` spawns over your sink
(`persistence::spawn_persistence_subscriber_with_sink(holly, sink)`, #935)
owns everything you don't want to reimplement: routing every record to its **root** session (a spawned
child's turns fold into the root's stream via `SessionStarted { root, parent }`),
biasing inbound `In` records ahead of their causally-later `Out` records so
replay pairs them correctly (`pair_records`), and writing a `LogPayload::Gap`
tombstone into every known root when the tap's broadcast receiver lags —
`RecvError::Lagged` — so a resume can never silently fold an incomplete
history. A session keeps the root it started under for life; when a parent's
compaction moves a live sub-agent under the successor, your sink also gets a
`LogPayload::Adopted { from }` row for the successor's root, naming the root
whose stream holds the sub-agent's history. To resume that root with its
moved sub-agents, prepend the named root's records for that sub-tree.
`RecordSink::touch(from)` is called alongside, so a sink with time-based
retention can keep the named root
([ADR-0234](../adr/archive/0234-live-sub-agents-survive-compaction.md)).
`skutter` does neither: its sink groups by **conversation** instead of by
root — it places each session by its own `SessionStarted`, writes a moved
sub-agent's `ParentChanged` into that sub-agent's own records and drops the
pointer — so one conversation holds the whole tree
([ADR-0277](../adr/0277-skutter-conversation-store.md)). Either shape works
with the tap.
To wait until a session's records reached your sink, use the tap's flush
barrier, `Engine::flush` ([§3a](barriers.md)).

**Gap ownership (#723): return `Err` for every record you lose.** An `Err`
from `append` means "this record is gone", and the tap marks it for you: it
appends a `Gap { dropped }` tombstone to that root, and if the tombstone write
fails too it holds the gap and writes it before that root's next record
(counting records it had to hold back as further loss). A sink that loses a
record *after* returning `Ok` — e.g. its writer task's `INSERT` fails later —
has hidden the loss from the tap and must write its own `Gap` row for that
root, **at the hole**: once an insert fails, the writer holds back that root's
later rows (counting them into the gap) until the `Gap` row lands — the same
rule the tap follows. An async writer that keeps inserting puts rows after an
unmarked hole, i.e. inside what `resumable_prefix` (below) keeps.

**Outages are wire-visible (#767).** The first failed `append` of an outage
broadcasts `OutEvent::PersistenceDegraded { root, error }`, and the landed
tombstone `PersistenceRecovered { root, lost }`. Both are **engine-global**
(no session routing), so every subscriber sees every root's outage. `error`
is `public_error(&e)`, never the raw chain (which `tracing` still logs in
full). Override `public_error` if even your top-level message can name a host,
DSN or path. A multi-tenant head must filter these events by **root
ownership** before forwarding them to a connection, as it already does for
session-bearing events.

**The one constraint that matters for a real (DB/network) sink:
`append` must not block.** The tap reads `Holly`'s outbound broadcast, which is
lossy under back-pressure; a sink that awaits a slow write starves that
receiver and *manufactures* the very `Gap` tombstones this design exists to
avoid. Put a bounded channel + dedicated writer task behind `append` and
return immediately — drop past the bound and surface it as an `Err`, don't
await:

```rust
struct DbSink { tx: mpsc::Sender<(SessionId, LogRecord)> } // writer task drains this

impl RecordSink for DbSink {
    fn append(&self, root: &SessionId, record: &LogRecord) -> anyhow::Result<()> {
        self.tx
            .try_send((root.clone(), record.clone()))
            .map_err(|_| anyhow::anyhow!("db sink backlog full, dropping record"))
    }
}
```

**Resume is lazy — you decide when to pay for it.** `Holly::resume(root,
records)` takes whatever `Vec<(Option<InMsg>, OutEvent)>` your store hands
back (your own `pair_records`-equivalent over your DB rows, or the shared
`session_store::pair_records` if you keep the same `LogRecord` shape) and
replays it into a fresh session task — nothing is loaded until a tenant
actually reconnects to that session id. There is no background hydration: an
idle tenant costs nothing beyond the rows already in your store.

**Cut the hole before you resume: `session_store::resumable_prefix`.** Don't
re-implement gap truncation over your rows. Hand the helper one item per
stored row — `Ok(LogRecord)` for a row that decoded, `Err(_)` for one that
didn't — and it returns a `ResumablePrefix { records, truncation }`: every
record before the first `Gap` tombstone or undecodable row, plus
`Option<Truncation>` (`Gap { index, dropped }` / `Corrupt { index }` /
`Unsupported { index }`) saying where and why it cut. Decode each row with
`LogRecord::decode(&str)` (or `LogRecord::from_value` for a parsed JSON
column): its `RecordError` is `Unsupported` for a pre-0.9 row and
`Corrupt(serde_json::Error)` for anything else. The row error may be any
type that converts into a `Box<dyn Error + Send + Sync>` (`anyhow::Error`,
`io::Error`, a DB driver's error, your own error, `String`, `&str`;
`Infallible` for rows that never fail): the helper cuts as `Unsupported`
when `session_store::is_unsupported` finds a `RecordError::Unsupported`
anywhere in its source chain, so keep the decode error as your error's
`#[source]` or an `anyhow` context, and as `Corrupt` otherwise. A frame of
a variant removed before 0.9 (`set_agent`, the bash toggles, the tool
overlay, 0.7's `history`) is `Corrupt` too (#1110). Truncating is *your* policy choice; the
in-tree heads stay strict and refuse a log with any gap
(`check_for_resume`, #104).

**After a truncated resume, remove the hole before the session writes
again.** The resumed session appends its new rows *after* the old tombstone,
so the next load would cut at that same first gap and silently discard
everything done since this resume. Either delete the rows from
`truncation.index()` onward before resuming under the same id (shown below),
or resume the prefix into a **fresh** session id and retire the old one:
`Holly::resume_copy(fresh, records)` resumes a copy of the log's root (its
conversation, agent and user; its sub-agents stay out), refused for an id
the records name or the engine has already seen (`COPY_NOT_FRESH`). The
copy's own log starts at its new `SessionStarted`: the tap writes nothing of
the source prefix under the fresh id, so **store the prefix rows under the
fresh id yourself** (or prepend the source's prefix whenever you load the
copy later) — else a later resume of the copy replays only what it did
after the copy. A plain `Holly::resume` refuses a log that never starts the
id (#1025).

**A session's mode comes from its start record; pre-0.9 logs do not load
(ADR-0275).** `SessionStarted` carries the permission mode the session
starts in, and replay takes the mode from a session's last start, then
folds the `ModeChanged`s after it. A prefix that lost a start-up
`ModeChanged` therefore still resumes in the right mode, with no repair on
your side. A row written before 0.9 (a `SessionStarted` without `mode`)
does not decode: `LogRecord::decode` returns `RecordError::Unsupported`, and
`resumable_prefix` cuts there as `Truncation::Unsupported`. A prompt-started
root logs its opening `Prompt` ahead of `SessionStarted`, so its prefix is
that one `Prompt` row with the cut at index 1; a `Spawn`-started root logs
its prompt after the start, so its cut is at index 0 — **refuse the log on
`Truncation::Unsupported`**; never resume or copy that prefix. A non-empty
log that starts neither the id nor a root (a lost start row) is refused by
`Holly::resume`/`resume_copy` with an `Error` (#1027); only an empty one
starts a blank session.

```rust
use entanglement_runtime::session_store::{pair_records, resumable_prefix, LogRecord, Truncation};

let rows = db_rows.iter().map(|row| LogRecord::from_value(row.payload.clone()));
let prefix = resumable_prefix(rows);
if let Some(Truncation::Unsupported { .. }) = prefix.truncation {
    anyhow::bail!("session {root} predates 0.9 and cannot be resumed");
}
if let Some(cut) = prefix.truncation {
    tracing::warn!("resuming {root} from its intact prefix, cut at {cut:?}");
    // `db_rows[cut.index()..]` — the tombstone/corrupt row and everything after.
    db.delete_rows_from(&root, db_rows[cut.index()].id).await?;
}
holly.resume(root, pair_records(&prefix.records)).await?;
```

**Let the engine resume on demand: `EngineConfig::unknown_session`**
([ADR-0210](../adr/archive/0210-unknown-session-policy.md)). By default a routable
message (`Prompt`, `ToolResult`, `Stop`, `SetModel`, …) for an id with no live
task lazily spawns a **blank** root (`UnknownSession::SpawnBlank`) — right for
a single-user CLI, wrong for you: after an idle-TTL hibernation (or a
restart) the tenant's next `Prompt` would run on an empty context with
`user = None`. Don't mirror liveness off the broadcast and call
`Holly::resume` before every send — the idle sweep can evict between your
check and your send. Install a loader instead and keep sending plain
`Prompt`s:

```rust
use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use entanglement_core::{InMsg, OutEvent, SessionId, SessionLoader, UnknownSession};
// `pair_records` lives in entanglement-runtime; a core-only embedder pairs its
// own rows into the same `(Option<InMsg>, OutEvent)` shape.
use entanglement_runtime::session_store::{pair_records, LogRecord};

struct DbLoader { db: Db }

#[async_trait]
impl SessionLoader for DbLoader {
    async fn load(&self, id: &SessionId)
        -> anyhow::Result<Option<Vec<(Option<InMsg>, OutEvent)>>> {
        // Bound your I/O: every message for `id` queues behind this call.
        // `db.root_of` / `db.log_of_root`: your store, each an `anyhow::Result`.
        let rows = tokio::time::timeout(Duration::from_secs(5), async {
            // `id` may be a sub-agent: find the root holding the id's
            // `SessionStarted` row, then read that root's log whole.
            let Some(root) = self.db.root_of(id).await? else {
                return Ok::<_, anyhow::Error>(None);
            };
            Ok(Some(self.db.log_of_root(&root).await?))
        })
        .await??;
        // None = no such session: never `Some(vec![])` for an unknown id.
        Ok(rows.map(|rows: Vec<LogRecord>| pair_records(&rows)))
    }
}

let engine = Engine::builder(llm, tools, resolver, sink)
    .unknown_session(UnknownSession::Resume(Arc::new(DbLoader { db })))
    /* … */
    .build()?;
```

**Store the `root` beside each row.** `RecordSink::append(root, record)`
gets the root a record belongs to; `record.session` is the session that
emitted it (the root itself or one of its sub-agents). A message can name a
sub-agent's id directly (a head that lets a user talk to a sub-agent, or
one whose tree was hibernated), so `load` must map that id to the root
holding its **`SessionStarted`** row and return that **root's whole log**:
the sub-agent's own rows lack the ancestors its mode is clamped by
(ADR-0246). Not any row's root (`… WHERE session = $id LIMIT 1`): a
sub-agent moved under a compaction successor in another root
(`LogPayload::Adopted`, ADR-0234) has an adoption pointer there too. Such a
moved sub-agent's new ancestors live in that other root's log, so a resume
by its id clamps its mode only by the ancestors its own root's log holds
(#1092). `pair_records` pairs each `In` with the next `Out` of its own
session (#1025), so the interleaved tree replays every session in its own
order. Core rebuilds just the requested id and its live sub-tree; its
ancestors stay down until something addresses them, yet the persistence
tap keeps writing the sub-tree's new rows under the same root: core fans
the loaded log out as an `InMsg::Resume` on `subscribe_inbound` (as an
explicit `Holly::resume`'s is, once admitted and replayed), and the tap
learns every session's root from it. Until a root resolves, the tap holds a
message for the id back (in order, at most 1024 records, the oldest dropped
past that and marked by a `Gap` once the root resolves) — an `Error`/`Done`
of the id too, since a live lazy root's may arrive before its
`SessionStarted`. If the load is refused or fails, nothing of the id is ever
appended (what is still held at shutdown is dropped with a warning), so no
stray root log appears under the refused id. Held records are in memory
only: a crash mid-load loses them (#1094). A sub-agent is resumable by its
id only while its log shows it live or hibernated: `Holly::shutdown` ends
every live session (`SessionEnded`), so **hibernate a tree before shutting
down** (`Holly::hibernate(root)`) if its sub-agents must be resumable by id
after a restart (#1093). A log that starts others but never the id (another root's) is
refused with an `Error` per queued message rather than folded under it, as
is one showing the id a sub-agent that ended (ADR-0028) or was compacted
away (ADR-0243, the error names the successor). An **empty** log is refused
only for a sub-agent the engine knows (ran or resumed, then hibernated): in
a fresh process it starts a blank session, so answer `None`, never
`Some(vec![])`, for an id you hold no rows for. See the
[0.8 → 0.9 notes](migrations/0.8-to-0.9.md).

`Some(records)` resumes the session (its spawn sub-tree too, ADR-0112, with
its `user` intact) and then delivers the message; `None` refuses with an
`Error` naming the session (seq `0` for an id this engine never ran; a retired
id's error continues its seq, ADR-0239); `Err` surfaces as an `Error` and
spawns nothing. A head that must refuse unknown ids outright does so itself
before it sends — there is no refuse-only policy (#927). Messages
that arrive while a load is in flight queue behind that one load and deliver
in order. A load that finishes after the id itself, or one of its
ancestors, was hibernated meanwhile (and is still down), or under a closed
ancestor, starts nothing and refuses each queued message once with an
`Error` saying why: "this session was hibernated while it loaded…", "an
ancestor of this session was hibernated while it loaded…" or "an ancestor
of this session is closed…" (ADR-0246); a load whose ancestors are merely not running (a
fresh process) resumes normally. A task resumed for an id whose hibernated
task is still tearing down waits for that task's exit before it starts, so
the two never run side by side (ADR-0244), and folds what that task emitted
during its teardown first (ADR-0246). `Holly::is_live(&id)` answers "is it running right now" cheaply,
for display — not for check-then-send; to wait for a start (or its
refusal), use `Holly::await_live` ([§3a](barriers.md)).

**Ownership of a live session: `Holly::session_info(&id)`**
([ADR-0211](../adr/archive/0211-idgen-context-and-tenant-prefix-inheritance.md)). A
resolver deciding whether a session's tool call belongs to a user (a
permission seam, a per-user MCP scope) reads the engine's own directory
synchronously — `SessionInfo { user, parent, predecessor, agent, root, .. }`
— instead of mirroring `SessionStarted` off the broadcast, which races the
first tool call. It is `Some` from before the session's `SessionStarted`
until the engine processes its `CloseSession` or hibernation, `None` for an
unknown, closed or hibernated id, and a resume (explicit or through the
loader above) re-registers the same lineage and `user` from the log. A
compaction successor reports its `predecessor` and the `user` it inherited
from it. A root's successor is persisted under its **own** root id, so your
sink receives its records keyed by the successor id — tenant-prefixed by the
default generator (§1), which is what lets your loader find it again. For
routing *events*, key on the prefix rather than `session_info`: a session's
trailing `SessionEnded` arrives after its directory entry is gone. `parent`
is the one field that can change: when a session compacts, its live sub-agents
move under the successor (`OutEvent::ParentChanged`, ADR-0234), and
`Holly::successor_of(id)` names the session a compacted id became
(`Holly::lineage_head(id)` the id it started as, `Holly::predecessors_of(id)`
every id it succeeded, nearest first, ADR-0242). The runtime's executor
treats every session that starts with a `parent` as that parent's sub-agent:
when it has not launched it itself (a resumed sub-agent, or a child your head
spawned directly with `InMsg::Spawn { parent }`), it registers it so the
parent's `poll`, `agent_send` and `ListOperations` reach it.

**A compaction onto a new system prompt** (#1047,
[ADR-0274](../adr/0274-host-compaction-with-a-successor-prompt.md)). To let
a user switch a chat's agent (and so its prompt) mid-chat, send the trusted
`InMsg::Compact { session, system_prompt: Some(new), .. }` over `Holly::send`.
The summary runs under the old prompt; the successor's start block (after
its `SessionStarted { predecessor }`) holds a `SystemPromptChanged` record,
which your sink persists with the successor's own log — a resume runs on it,
and it wins over your `system_prompt_resolver`, so keep no "pending successor
prompt" of your own. A failure — a blank `system_prompt` included — is
`Error` + `Done` on the source, which stays live on its old prompt: retry or
roll your UI back. Only one compaction of a session can win (a lineage is
linear); a `Compact` sent while a turn runs waits for it, and one the source
can no longer run because it forked first (the turn overflowed, or an
earlier compaction won) gets an `Error` naming the successor plus a `Done`
— resend it there. That answer lands on the source after its `Compacted`:
**after `Compacted`, a source's later `Error`/`Done` only answer commands
queued behind the fork** — if you wait for a turn's `Done`, keep following
the successor (`SessionStarted { predecessor }`) and ignore them. A pin is never cleared: every later successor and fork
keeps it (#1085), and since the prompt is your fixed text, a date your
resolver would stamp into a new session's prompt (ADR-0202 §5) stays the one
you pinned.

**A finished sub-agent: keep, hibernate or close it** (#1026). Out of the
box a sub-agent whose answer its parent collected stays live — its context
in memory until its root's `idle_ttl` sweep, a `CloseSession`, or
`Holly::shutdown` (which *ends* it, so it is no longer resumable by id,
#1093). Choose otherwise on the builder:

```rust,ignore
use entanglement_runtime::subagent::FinishedSubagent;

Engine::builder(llm, tools, resolver, sink)
    .unknown_session(UnknownSession::Resume(Arc::new(MyLoader { .. })))
    .finished_subagents(FinishedSubagent::Hibernate) // or Close; default Keep
    .build()?;
```

- **`Hibernate` — prefer it when children should stay reachable.** Once its
  answer is recorded, the child gets a `HibernateSession`: you see
  `SessionHibernated { session: child }` (persist it like any record) and
  its memory is freed. The parent's `agent_send` to it resumes it through
  your `SessionLoader` — resume by its own id from the root's log (above) —
  with its whole context; a load you refuse is the call's tool error, and
  its last answer stays pollable (one with no word within 30 s is a tool
  error too, but the prompt stays queued and the answer is recorded for
  `poll` once the child runs). Its
  log survives a clean shutdown resumable by id, so your own
  `Holly::resume` (or a prompt to its id) reaches it in a later process —
  but its parent's `agent_send`/`poll` there do not know it yet (#1098).
  `build` refuses `Hibernate` without
  `UnknownSession::Resume` (`ConfigError::Conflicting`): nothing else could
  bring it back.
- **`Close`** — the child gets a `CloseSession`: you see `SessionEnded`, the
  id is spent (ids are single-use), `agent_send` to it is refused with a
  message pointing at a fresh `agent` call. Its answer stays readable by the
  parent's `poll` either way.

The policy only touches a *finished* child: its turn ended in a `Done` with
an answer and no turn error (a child parked on an approval card or a
question is not finished, and a failed or empty turn keeps it for its parent
to steer), and nothing runs under it — no running sub-agent, background
`script` or background job anywhere in its sub-tree, since a hibernate or
close cascades over it. Such a child is kept, and left to `idle_ttl` (#1097); its
sub-agents settle on their own as they finish. A child that compacted is
settled as its successor. The policy is applied before the parent gets the
answer, so by the time the parent's next round runs, the event is out. A
`Prompt` your head sends straight to the child in that window is not
ordered against it: its turn is cut off by the teardown (under `Close` the
child is gone), or, arriving after, it resumes the child (`Hibernate`) or is
refused (`Close`).
What it is: [engine §sub-agents](../architecture/engine/subagents-and-plans.md).

**The loader is reachable from the wire.** `Prompt`, `SetModel` and the other
covered frames are wire-allowed, so a client relayed via `send_from_wire`
triggers your `load` for **any** id it names — one loader task per distinct
id, no concurrency cap in core, and the per-id queue of frames waiting on a
load is unbounded. Worse, a resumed session restores its `user` from its own
log: a frame naming another tenant's *evicted* session would bring it back with
that tenant's history and provider key (under `SpawnBlank` it got a blank
session with `user = None`). The rule from §2 therefore applies to evicted ids
too: **validate ownership of the id in your head before `send_from_wire`** —
its tenant and, with several users per tenant, its owning user (the `user` on
its `SessionStarted` row). The loader gets no provenance and needs none if the head
does; bound its I/O (and rate-limit, if your store needs it) inside `load`.

[`examples/embedded_lifecycle.rs`](../../entanglement-runtime/examples/embedded_lifecycle.rs)
wires a `RecordSink` (an in-memory stand-in for a DB), reads its own log back
through `pair_records`, and drives the full round-trip end to end.

---

Previous: [§1–§2 — Many tenants & a custom head](tenants-and-heads.md) · Next: [§4 — Custom tool execution / policy](tool-execution.md)
