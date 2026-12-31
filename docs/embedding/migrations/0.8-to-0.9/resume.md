# Migration notes — 0.8 → 0.9: resuming a log (#1025, #1027, #1102, #1110)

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
  names the successor). A non-empty log with no `SessionStarted` at all is
  refused too (#1027, below), as is one that names the id but lost its
  start; an empty one starts a blank session. Return `None`, never
  `Some(vec![])`, for an id you have no rows for.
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

## A session's mode rides its `SessionStarted`; pre-0.9 logs do not load (#1027, #1102)

What it is now: [persistence §3](../../persistence.md),
[ADR-0275](../../../adr/0275-session-started-carries-the-mode.md).

| 0.8 | 0.9 |
| --- | --- |
| `OutEvent::SessionStarted { session, parent, predecessor, agent, model, root, ts, user }` | adds a required `mode: String` — the mode the session starts in |
| replay took the mode from the start-up `ModeChanged` only; a log that lost it resumed under `build` | replay takes it from the session's last `SessionStarted`, then folds later `ModeChanged`s |
| 0.6/0.7/0.8 logs loaded | not supported: a `SessionStarted` without `mode` does not decode |

- **Constructing `SessionStarted`** (a test, a synthetic log): add
  `mode: "build".into()` or the mode it should start in. A `match` that
  lists every field adds `mode` or `..`.
- **Drop a `repair_profile`-style workaround.** It re-seeded a lost agent or
  mode. The agent has come from `SessionStarted` since 0.7 (#638), and now
  the mode does too, so a lost start-up `ModeChanged` no longer resumes
  anything under the default `build`. The ADR-0246 clamp still narrows a
  resumed sub-agent to its nearest ancestor's mode. That mode is read the
  same way: the ancestor's last start, or a `ModeChanged` after it.
- **Old logs are not supported.** No compatibility path: a pre-0.9
  `SessionStarted` fails to decode. Tell it apart by type, not error text:
  `LogRecord::decode`/`from_value` (new) return
  `RecordError::Unsupported` for it and `RecordError::Corrupt` for any
  other bad row, and `skutter` refuses such a file with that error in the
  chain. `resumable_prefix` now cuts there as the new
  `Truncation::Unsupported { index }` — for a prompt-started root the prefix
  is the opening `Prompt` (logged ahead of the start) and the cut at index
  1; a `Spawn`-started root logs its prompt after the start, so its cut is
  at index 0 with an empty prefix. Refuse the log on it;
  never resume or copy that prefix. Keep a 0.8 build around if you must
  read an old conversation, or start fresh sessions.
- **`resumable_prefix` takes any row error that converts into a
  `Box<dyn Error + Send + Sync>`**: `anyhow::Error`, `io::Error`,
  `sqlx::Error` or your own `Error + Send + Sync` type, `String`, `&str`, a
  box — no impl on your side. An infallible row source passes
  `Ok::<_, Infallible>` (`()` is no error type and no longer fits). It cuts
  as `Unsupported` when `session_store::is_unsupported` (new) finds a
  `RecordError::Unsupported` anywhere in the error's source chain — so
  decode with `LogRecord::decode` and keep its error as your error's
  `#[source]`/`#[from]` (or an `anyhow` context) — else as `Corrupt`. A
  `match` over `Truncation` adds the `Unsupported` arm.
- **A non-empty log that starts nobody is refused (#1027).** A bare log —
  no `SessionStarted` at all, e.g. its start row lost — no longer replays
  whole under the default agent and mode: `Holly::resume` and `resume_copy`
  answer it with an `Error`, as does an `UnknownSession::Resume` load. An
  empty log still starts a blank session. A test fixture that fed a bare log
  puts the session's `SessionStarted` in front.

## The pre-0.9 log tolerances are gone (#1110)

What it is now: [persistence §3](../../persistence.md),
[heads §log compatibility](../../../architecture/heads/persistence.md).
Only pre-0.9 logs needed them, and those no longer load (ADR-0275).

| 0.8 | 0.9 |
| --- | --- |
| `entanglement_core::RETIRED_IN_MSG_KINDS` / `RETIRED_OUT_EVENT_KINDS` | removed |
| `LogPayload::Retired { kind }` — a `set_agent`, bash-toggle, tool-overlay or 0.7 `history` frame read back as it | removed: such a frame is `RecordError::Corrupt` (`Truncation::Corrupt` in `resumable_prefix`) |
| `SessionInfo` accepted a 0.6.0 `profile` for `agent` | `agent` only; a `profile` key alone fails to decode |

- **Exhaustive matches** over `LogPayload` drop the `Retired` arm. Any
  code that named the two constants drops them.
- **`skutter`** (not embedder API, `publish = false`): `check_for_resume`
  notes a session for *any* agent the catalog no longer carries (a
  `Fallback` names it in `missing`; `note()` takes no argument), and the
  retired-name read-only narrowing is gone — `ResumeCheck::paired_for_resume`,
  `Fallback::forced_mode` and `LaunchMode::explicit` are removed, and
  `resume_with_mode(holly, root, records, mode)` loses its `check` and
  `explicit_mode` arguments.
