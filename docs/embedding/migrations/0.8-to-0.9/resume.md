# Migration notes — 0.8 → 0.9: resuming a log (#1025, #1027)

> Part of the [0.8 → 0.9 migration notes](../0.8-to-0.9.md) of the [embedding guide](../../../embedding.md).

## Resume a sub-agent by its own id (#1025)

What it is now: [persistence §3](../../persistence.md),
[engine §unknown-session policy](../../../architecture/engine/bounds-and-compaction.md).

| 0.8 | 0.9 |
| --- | --- |
| core `InMsg::Resume { session, records: Vec<..> }` | `InMsg::Resume { session, records: Arc<[..]>, copy: bool }` — a `match` adds `..`; iterate `records.iter()` |
| `Holly::resume(fresh_id, records)` of a log that never names `fresh_id` | new `Holly::resume_copy(fresh_id, records)`; `resume` now refuses such a log |

- **`session_store::pair_records` pairs per session.** An `In` record now
  pairs with the next `Out` of its own `LogRecord::session`, not the next
  `Out` of any session. Drop any pre-filtering you did to work around it —
  hand it the root's whole log. A prompt no event of its own session
  follows is dropped, as one at the end of the log always was.
- **A `SessionLoader` returns the root's whole log for a sub-agent id.**
  Store the `root` `RecordSink::append` gets beside each row, map the id to
  the root holding its `SessionStarted` row, and return that root's records
  paired. A log that is not the id's own — one that starts others but never
  it, or an empty one for a sub-agent this engine knows — is refused with an
  `Error` per queued message (on `Holly::resume` too), instead of resuming a
  blank or foreign session under the id. So is one showing the id a
  sub-agent that ended (ids are single-use) or was compacted away (the error
  names the successor). A log with no `SessionStarted` at all still replays
  whole. Return `None`, never `Some(vec![])`, for an id you have no rows for.
- **A resume's log is fanned out on `subscribe_inbound` once admitted.**
  Loaded or explicit, core sends the records as an `InMsg::Resume` on the
  inbound bus after its refusal checks and the target's replay pass, before
  any of the resumed sessions' events — a refused or failed resume is no
  longer fanned out. The runtime's persistence tap learns the resumed
  sessions' roots from it, the executor its interrupted `script` calls.
- **The persistence tap holds back an unrooted inbound record**, and every
  later one of its session behind it, until the root resolves (a `Resume`
  seeding it, or the session's first `Out`), instead of appending it at once
  under its own id; at most 1024 are held, the oldest dropped past that and
  marked by a `Gap` in its root once that resolves. An `Error`/`Done` of an
  unrooted session is held with them, in order (a live lazy root's may
  arrive before its `SessionStarted`). What never resolves — a refused load,
  an unknown id — is dropped at shutdown, never handed to
  `RecordSink::append`.
- **`Holly::resume_copy(fresh_id, records)` resumes a copy of the log's
  root** — the `resumable_prefix` "resume into a fresh id" path: the root's
  conversation, agent and user, no `predecessor`, none of its sub-agents.
  Refused for an id the log names or the engine has already seen. The
  copy's own log starts at its new `SessionStarted`: store the prefix rows
  under the fresh id yourself (or prepend the source's prefix when loading
  the copy later).
- **`Holly::resume`/`resume_copy` take `impl Into<Arc<[(Option<InMsg>,
  OutEvent)]>>`**: a `Vec` still converts; a `.collect()` straight into the
  argument needs a `Vec<_>` annotation now.
- **Hibernate a tree you want to resume by sub-agent id before shutting
  down.** `Holly::shutdown` (and dropping the last handle) ends every live
  session, logging `SessionEnded`, and an ended sub-agent is not resumable
  by its id; a hibernated one is (#1093).

## A log that lost a session's mode is refused (#1027)

What it is now: [persistence §3](../../persistence.md).

A session's agent comes from its own `SessionStarted` (since 0.7, #638);
its permission mode only from the start-up `ModeChanged` right after it. A
log that starts a session but lost that record — a persistence-tap hole
kept in a `resumable_prefix` cut (the `Gap` tombstone lands after the
hole), a filtered slice, a crash between the two — used to resume it under
the default `build` mode. Now it is refused when the session's last
`SessionStarted` comes after some `ModeChanged` in the log and no
`ModeChanged` of its own follows that start:

- **`Holly::resume`, `Holly::resume_copy` and a `SessionLoader` load**
  answer with an `Error` ("…holds no `ModeChanged` for it since its last
  start…", naming the session — for a copy, the log's root) — one per
  queued message on the loader path — and start nothing.
- **A sub-agent its root's cascade would revive** gets that `Error` and
  stays down; the root (and its other sub-agents) still resume. `skutter`
  matches it: only the resumed root refuses the log; a sub-agent is listed
  in `ResumeCheck::down` and left down with a note.
- **`Session::replay`** returns the same error;
  `entanglement_core::session::ModeFacts` (fed event by event, to fold into
  a pass you already make) or `mode_missing(events, id)` is the check, for
  an embedder that wants to refuse before it resumes (`skutter` does).
- **Unchanged:** a session started before the log's first `ModeChanged`
  predates modes (0.6, ADR-0214) and still resumes under the default mode —
  per session, so a 0.6 sub-agent hibernated before a 0.9 resume of its
  root still resumes by id; a log that starts nobody (or none, a first
  message) still starts fresh; an unknown agent name still falls back to
  `general` (ADR-0214/0215).
- **Not caught (#1102):** a session whose lost start-up `ModeChanged` was to
  be the log's first — a fresh root's, cut by a `resumable_prefix` right
  after its start or lost before any other session's mode record, in a log
  of any size — cannot be told from a 0.6 one and resumes under the
  default.

Drop a `repair_profile`-style workaround that re-seeded a lost agent or
mode: the agent never needs one now, and a refused log is one to resume
from an intact copy, or not at all.

