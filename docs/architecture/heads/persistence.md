# Heads & persistence §6b — Session persistence & resume

> Part of the [heads & persistence module](../heads-and-persistence.md) of the [architecture overview](../../architecture.md).

## 6b. Session persistence & resume — [ADR-0020](../../adr/archive/0020-event-sourced-session-persistence.md) (`persistence` + `session_store`)

The library's persistence tap (`entanglement_runtime::persistence`) hands
every record to a `RecordSink`; the record types and the pure resume helpers
(`LogRecord`, `LogPayload`, `pair_records`, `integrity_gap`,
`resumable_prefix`) are the library's `session_store`. Everything on disk is
`skutter`'s (#932): sessions are event-sourced to one JSONL file per **root**
session under `<data_dir>/entanglement/sessions/<safe-cwd>/<root_id>.jsonl`
(`skutter::session_store`). That directory is a `SessionStore` value handed to
every reader/writer — the file sink, the `ReplayFrom` responder
(`skutter::history`), the startup prune, resume and the TUI resume modal —
rather than re-resolved from the data dir at each call (#747): `skutter`
builds `SessionStore::for_cwd(<data_dir>/entanglement/sessions, cwd)` (the
layout above; `user_dirs::session_store`), a test pins `SessionStore::at(dir)`.
Under `cfg(test)` skutter's data-dir resolution panics, so a unit test can
never read, write or prune the developer's real logs.
`skutter::persistence::spawn_persistence_subscriber(holly, store)` runs the
library's tap over a `FileSink`; the tap taps **both** directions of the
ABI — `holly.subscribe()` for `OutEvent`s and `holly.subscribe_inbound()` for
`InMsg`s — and appends each frame as a `LogRecord { ts, session, payload }` where
`payload` is `LogPayload::In(InMsg) | Out(OutEvent) | Gap { dropped } | Retired { kind }`
(a tombstone and a read-only compat marker, both below). Logging inbound messages is
what makes a session resumable: `Session::replay` reconstructs user turns from
the logged `InMsg::Prompt` records, so without them a resumed context holds only
assistant/tool messages and the model appears to forget the conversation.

- **Inbound is biased ahead of outbound** so a prompt lands on disk before the
  events it produces (`pair_records`, the library's `session_store/pairing.rs`, queues the
  `Prompt`/`Stop` records replay reads first-in first-out **per session**
  (`LogRecord::session`) and pairs each with that session's next `Out`, so a
  prompt logged just before a `ToolResult` is not lost, and in a root log
  interleaving its spawn tree no session's prompt is claimed by another's
  event or replayed behind the reply it caused, #1025).
  `InMsg::Resume` is not logged (it carries the whole prior log →
  recursion/bloat); the tap only learns from it the root of every session
  the replayed log starts (`persistence/roots.rs`, never overriding one it
  knows; not from a `copy`), so a sub-agent resumed by its own id — its
  ancestors still down — keeps logging to the root it started under, even
  when its re-announced `SessionStarted` names a parent it was moved to
  (#1025). An inbound record of a session whose root the tap does not know
  yet (a lazy root's first prompt, a message queued behind a
  `SessionLoader`) is held back (`persistence/held.rs`, at most 1024, oldest
  dropped with a warning and tombstoned as a `Gap` in its root once that
  resolves, #723), every later record of that session queued behind it,
  until a `Resume` seeds the root or the session's first `Out` resolves it.
  An `Error`/`Done` of a session with no known root is held too, in order —
  a live lazy root's may beat its `SessionStarted` (a refused `SetWorkdir`).
  What never resolves (a refused load, an unknown id) is dropped with a
  warning at shutdown, never written under its own id, so a refused load
  leaves no stray root log; a crash mid-load loses held records (#1094).
  `InMsg::Spawn` is still never persisted verbatim (`roots` can't resolve the
  child to its parent's root file until the child's own `SessionStarted`
  arrives — logging it earlier would create a stray child root). Its `prompt`
  **is** captured, though (#421,
  [ADR-0113](../../adr/archive/0113-persistence-synthesizes-a-spawned-childs-initiating-prompt.md)):
  the tap caches it (`pending_spawn_prompts: HashMap<SessionId, String>`, keyed
  by child id) and, once that `SessionStarted` resolves `roots`, synthesizes an
  `InMsg::Prompt { session: child, .. }` record right after it — so replay
  reconstructs the task instruction that framed the child's first turn, not
  just its eventual reply. The cache entry is consumed on first use, so a
  resumed child's re-announced `SessionStarted` (resume never re-sends `Spawn`)
  never re-synthesizes or duplicates the record.
- **Spawned children fold into the root file** via a `roots` map built from
  `SessionStarted { root, parent }`, so each root file is a self-contained,
  replayable record of the whole session tree. A sub-agent's compaction
  successor starts under that sub-agent's parent, so it folds into the same
  root file like any sub-agent. **A session logs to the root it started under
  for life** ([ADR-0234](../../adr/archive/0234-live-sub-agents-survive-compaction.md)):
  when a parent's compaction moves a live child under the successor
  (`OutEvent::ParentChanged`), the child's records, the move included, keep
  going to the predecessor's file, and the tap appends a
  `LogPayload::Adopted { from }` pointer (record session = the child) to the
  successor's root file, deferred until that root resolves and skipped when
  both are the same file. Moving the history instead would need the tap to
  re-read its sink, which `RecordSink` (append-only) cannot.
- **The `<env>` date is pinned per session** ([ADR-0202](../../adr/archive/0202-prompt-cache-discipline-anchors-deferral-replay-compaction-date.md) §5,
  `env_date::EnvDatePins` on the shared `AdvertisingState`): the system-prompt
  resolver stamps the date a session first resolves and patches every later
  turn's `Date:` line back to it — even after midnight or a definitions reload
  re-bakes a newer one — so the cached system block stays byte-identical. The
  executor forgets the pin on `SessionEnded`/`SessionHibernated`; a resumed
  session re-pins to its resume day.
- **Resume** reads the root's tree (`SessionStore::read_tree`: the file, with
  each `Adopted` pointer resolved to the adopted sub-tree's records from the
  file it names, recursively, those records first — a session's records come
  from one file in order and a pointer always names an older file, so every
  session's history stays chronological; a pointer to a deleted or pruned file
  drops that sub-tree, including any post-resume records it wrote into this
  file, rather than resuming it from a partial history; a pointer the tap
  never wrote — it is held in memory until the successor's root resolves —
  is covered by also reading the resumed root's immediate predecessor's tree
  (with its pointers resolved) for sessions whose last `ParentChanged` names
  this tree — one hop, since
  only the newest compaction can lack its pointer; each file is read once
  per call; ADR-0234),
  `pair_records` builds the `(Option<InMsg>, OutEvent)`
  stream, and `Holly::resume` seeds a session from `Session::replay`. The CLI
  exposes `skutter run --resume <id>` and `skutter sessions` (lists the cwd's
  past conversations by head id, #1108); the TUI `/resume` modal restores the full visible
  transcript (`restore_from_records`) *and* reseeds engine context. **Resume
  cascades over the spawn sub-tree** (#415,
  [ADR-0112](../../adr/archive/0112-resume-cascades-over-the-spawn-subtree.md)): since a
  root file already carries every spawned child's interleaved records
  (previous bullet), the supervisor doesn't stop at re-materializing the
  requested id — it walks that session's replay-reconstructed `children` and
  recursively `Session::replay`s + re-spawns each one still "live" in the log
  (a `SessionStarted` with no matching `SessionEnded`/`SessionHibernated`),
  mirroring `CloseSession`/`HibernateSession`'s teardown cascade in reverse. A
  parent resumed after a crash/hibernation can still reach and continue its
  sub-agents instead of them silently vanishing (touching an untouched child
  id would otherwise hit the lazy-`Prompt` path's known-child refusal,
  [ADR-0168](../../adr/archive/0168-lazy-prompt-refuses-a-known-hibernated-child.md)/#639,
  rather than actually resuming it). Replay folds `ParentChanged`, so a moved
  child resumes under its successor parent, and the runtime's lifecycle loop
  registers each resumed sub-agent new to this process with the parent's
  `AgentRegistry` (under the handle the parent knew, `Holly::lineage_head`:
  the resume re-records every compaction lineage its log names) with a
  watcher for its next answer, so `poll`,
  `agent_send` and `ListOperations` reach it again. Resume and
  file-backup reads follow pointers (backups are still *written* per file;
  a revert reads them across the tree through `SessionStore::tree_files`
  and takes the changes whose recorded `ancestry` names its target,
  [ADR-0236](../../adr/archive/0236-rewind-follows-adopted-sub-agents.md));
  `skutter sessions` and `ReplayFrom` stay per file.
  **Listing** (#1108): `SessionStore::list_conversations` gives one
  `ConversationMeta` row per `conv/<C>/` — the head id (the resume key), the
  head's agent/model, created (first root's start), last active (newest
  session-file mtime), the name (latest set on a root), the first root's
  **first-prompt snippet** (#327, ~60 chars on a word boundary with `…`),
  "forked from" and the session and compaction counts. The structure comes
  from the journal's index; only the head file (to its `SessionStarted`) and
  the first root's (to its first prompt) are read. `skutter sessions`
  prints `ID AGENT MODEL CREATED ACTIVE SESS COMP DESCRIPTION`, most recent
  first (DESCRIPTION = name — first prompt (forked from X)); the `/resume`
  rows show the same. The in-memory `ListSessions`/`SessionList` supervisor
  query is unaffected.
- **Mid-turn tails are resumable** (#271/#272,
  [ADR-0061](../../adr/archive/0061-parked-turn-state-batch-tool-resolution.md)). A log
  ending after `ToolCall`/`ToolExec` with no matching `ToolOutput` replays into
  a **parked `TurnState`**: the completed assistant message commits, logged
  outputs fold, and the unanswered calls become `Session.turn.pending`. On
  resume the session **re-offers** each pending call as a fresh `ToolExec`
  (same `request_id`, fresh `seq`) — the tool executor, or any external
  resolver holding a `Holly` handle, answers it like a first offer;
  **at-least-once**, so a tool that ran before the crash but whose result never
  reached disk runs again. A drained tail (all results logged, next round never
  streamed) continues the turn directly; a text-only tail (mid-stream crash)
  stays dropped. This event-log + `Holly::resume` path is also the persistence
  seam for embedders of `entanglement-core`: records are serde values storable
  anywhere (a DB, a queue); the JSONL store here is the reference
  implementation. Resume restores every *replayable* piece of runtime-side
  state (mode, permission grants) but **not** MCP tool registration —
  `ToolRegistry` is process-lifetime, never logged; a re-offered
  `mcp__<server>__*` call connects its server lazily at dispatch time, like any
  first call
  ([ADR-0201](../../adr/archive/0201-unregistered-mcp-tool-dispatch-resolves-truthfully.md),
  [ADR-0226](../../adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md),
  §"MCP client" in [gates & host tools](../gates/mcp.md)).
- **Every compaction forks a successor — nothing is ever mutated in place**
  (#324, [ADR-0082](../../adr/archive/0082-single-shot-session-ops-and-persisted-compaction.md)
  → [ADR-0101](../../adr/archive/0101-compaction-forks-into-a-new-session-copy-on-write.md)
  → [ADR-0205](../../adr/archive/0205-every-compaction-forks-a-successor-session.md)).
  All three paths — the `"compact"` op, auto-summarize on overflow, and the
  prune-only fallback — emit `OutEvent::Compacted{summary,kept,auto,mode}`, an
  ordinary seq-bearing content event, so they needed **zero** persistence-tap
  code: the tap already appends every `OutEvent` with `session().is_some()`
  regardless of variant, and the `ReplayFrom` history responder
  ("Late-subscriber history fetch" in [protocol §2](../protocol/sessions.md))
  already includes every event with `seq().is_some()`. The source session is
  never mutated: the summary rides in the event, the engine forks it into a
  **successor** session and retires the source, and `Session::replay`'s
  `Compacted` fold is a **no-op on every path** — a source's log still
  reconstructs the full pre-compaction history it actually held. A truncated
  summary is refused outright (`StopReason::MaxTokens` → `Error`) so it never
  forks either.
  **Keep-tail** (#397,
  [ADR-0102](../../adr/archive/0102-compact-keep-tail-verbatim-in-the-fork-prompt.md)):
  `args.kept: u64` (optional, default `0`) requests that the last `kept`
  messages ride into the successor **verbatim** instead of being paraphrased
  into the summary. `Context::safe_kept` clamps the request to the nearest safe
  turn boundary — the tail must start at a `User` message, or a `Tool` reply
  could replay without its paired `Assistant` tool-call half, breaking
  providers' `tool_use`/`tool_result` pairing (ADR-0082's deferred-to-v1
  blocker). `compact_op` summarizes only the *head*, then appends the tail's
  rendered transcript after the summary — the composed text ships inside the
  same `summary` field and seeds the successor, so **no wire change** was
  needed. The TUI's `/compact [--keep N] [instructions]`
  (`tui::commands::parse_compact_args`) is the head-side entry point; the
  command-palette pick still defaults to `kept: 0`.
- **What a head must do about a compaction** (ADR-0205). The engine mints the
  successor, so a head neither forks nor closes anything — it **follows
  lineage**. The successor announces itself with
  `OutEvent::SessionStarted { predecessor: Some(source), .. }`, and a head that
  tracks one particular session (the one-shot `run` loop, the `agent` tool's
  child-answer collector, the TUI's active view) rebinds to the successor on
  that event, because the turn — and its `Done` — now land there. Between
  the two, the source's own `Error` + `Done` after its `Compacted` only
  answer compaction requests queued behind the fork (ADR-0274 §4), so `run`
  and the collector ignore them rather than ending the wait. `Compacted`
  carries the seed text for a head that wants to show what the new session
  continues from, and `mode` (`summary` | `prune`) says whether there is a real
  summary behind it. The TUI records the seed on `Compacted`, opens the
  successor's view on `SessionStarted`, seeds its transcript, and switches to
  it **only if the session that compacted was the active one** — a background
  session overflowing must not yank the user's view. `pipe` and `serve` are
  pure relays and need no change: they forward both events and their client
  follows the same lineage.
- **The automatic paths are not an exception any more** (#398,
  [ADR-0103](../../adr/archive/0103-auto-summarize-on-context-overflow.md), amended by
  [ADR-0205](../../adr/archive/0205-every-compaction-forks-a-successor-session.md)). A
  turn overflowing its context window used to mutate `Context` directly,
  because it had no head to fork into; the engine now forks for itself, so the
  overflow paths mark the same wire event `OutEvent::Compacted { auto: true,
  .. }` and take the identical successor lifecycle. `mode` separates the two:
  `summary` for the LLM-summarized fork, and `prune` for the placeholder-prune
  fallback, whose `summary` field carries the pruned transcript that seeds the
  successor rather than an LLM-authored summary (ADR-0121's silence retired).
- **Pluggable append target — `RecordSink`** (#313,
  [ADR-0086](../../adr/archive/0086-recordsink-pluggable-persistence-append-target.md)).
  The tap's *what to persist*
  (route each record to its root, tombstone lag gaps) is split from its *where to
  persist*: it appends every finished `LogRecord` through a
  `RecordSink { fn append(&self, root: &SessionId, record: &LogRecord) }`, and an
  embedder swaps in any target without forking the subscriber (and so tracks
  upstream gap/lag fixes for free). The library ships no sink (#932);
  `skutter`'s `FileSink` is the JSONL store above, and its
  engine is built with `Engine::builder(.., Arc::new(FileSink::new(store)))`,
  which spawns the tap over it (#935); its `spawn_persistence_subscriber(holly,
  store)` is the same tap for a bare `Holly` in tests.
  `append` is **synchronous** — `skutter`'s file sink is one `writeln!`. A sink whose
  store can block (DB, network) must **not** block the tap: that starves the
  broadcast receiver and manufactures the very `Gap` tombstones the tap exists to
  avoid. Such a sink puts a bounded channel + writer task behind `append` and
  returns immediately, surfacing back-pressure as an `Err` (dropped past the
  bound) rather than awaiting. `skutter`'s `SessionStore::read` and the
  library's `pair_records` are the read helpers; resume already accepts records from anywhere
  (`Holly::resume(root, records)`), so no read-side trait is needed.
- **One-shot flush**: a `run` invocation ends the moment the turn does, so `main`
  aborts the tool executor and drops its `Holly` handle to close the broadcast
  channels, then awaits the persistence task so buffered events reach disk before
  the process exits. `Engine::shutdown` waits for the tap at most the
  `EngineBuilder::persistence_drain` (5 s by default, #1046);
  `Engine::shutdown_with_tap` hands its task to the embedder's own deadline.
- **Flush barrier** (#1028, `persistence/barrier.rs`). `Engine::flush(id,
  FlushUpTo::{Seq(n), Emitted}, timeout)` asks the tap over its own channel,
  taken ahead of inbound and outbound, so `Emitted` snapshots what the
  receivers still queue (at most one request per record while records are
  queued, so requests never starve them). It answers once the tap consumed
  what it waits for and the session has no write deferred until a root
  starts (held records, a spawn prompt, an adoption pointer): `Ok`, or
  `Degraded`/`Lost` when the root is in an outage or lost a record since
  this engine started (its `Gap`) — those at once, reached or not —
  `Closed` at tap end, `Timeout` behind a stalled sink or for a seq that
  never comes
  ([embedding §3a](../../embedding/barriers.md)).
- **Log integrity — never resume a hole** (#104). The persistence tap reads
  Holly's *lossy* broadcast, so a fast turn that outruns disk appends can drop a
  contiguous run of events (`RecvError::Lagged`) — a well-formed file whose
  history is silently incomplete. On lag the tap writes a `Gap { dropped }`
  tombstone into every known root file (a lag can't say *which* session lost
  records, so all are marked). A record the `RecordSink` *refuses* (`append`
  returns `Err`: full backlog, failed insert) is the same kind of hole (#723):
  the tap's `GapWriter` tombstones it as `Gap { dropped: 1 }` in its root, and
  if the tombstone write fails too it keeps the count pending per root and
  writes it before that root's next record — later records for the root count
  into the pending gap rather than land after an unmarked hole — with a final
  retry at tap shutdown; a lasting outage logs one error at its start and one
  warning on recovery (with the gap size), retries only at debug. Those same
  two transitions reach the heads (#767), on ADR-0141's `Throttle` model:
  `OutEvent::PersistenceDegraded{root,error}` on an outage's first failure and
  `PersistenceRecovered{root,lost}` when its tombstone lands — one pair per
  outage per root, none while the sink is healthy (a lag whose tombstone lands
  first try is loss, not an outage). A successful append also retries every
  *other* root's pending tombstone, so a root that ended or hibernated
  mid-outage still recovers once the sink heals. `error` is the sink's
  `RecordSink::public_error` (default: top-level message, control chars
  stripped, ≤200 chars; the full chain stays in `tracing`). Both are engine-global (no `seq`,
  `session()` is `None`, `root` is payload), so the tap — which skips
  session-less events — never writes its own signal into the failing sink.
  The tap emits through a `PersistenceSignal` (`Holly::persistence_signal`), a
  *weak* hold on the outbox rather than a `Holly` clone, so it never keeps the
  engine's channels open past shutdown. Heads: the TUI raises a `⚠ log`
  status-line counter (`status.attention`, `⚠ log×N` for several roots) until
  every root recovers, plus one transcript line per transition (in that
  root's view if open, else the focused one). A root that ends or hibernates
  while degraded leaves the badge with a "may end without a gap marker" note,
  and a lagged TUI receiver clears the badge with a note, since a missed
  `Recovered` cannot be re-derived; `run` prints
  one stderr line per transition (any format — stdout's NDJSON stays clean);
  `pipe`/`serve` forward both like any event (read-only, wire-allowed). The tap owns
  gap-marking for every `Err` and lag; a sink that loses a record after
  returning `Ok` must write its own `Gap` *at the hole*, holding that root's
  later rows back until it lands.
  `integrity_gap` detects it and both resume paths
  (`skutter run --resume`, the TUI modal) **refuse** rather than fold an
  incomplete context. An embedder that prefers resuming the intact head uses
  `session_store::resumable_prefix(rows)` instead: it takes one
  `Result<LogRecord, E>` per stored row, `E` any error convertible into a
  `Box<dyn Error + Send + Sync>` (`Err` = undecodable; `LogRecord::decode`
  gives the typed `RecordError`, found through any wrapping by
  `is_unsupported`) and returns the
  records before the first gap/corrupt/pre-0.9 row plus an
  `Option<Truncation>` (`Gap`/`Corrupt`/`Unsupported`; `Retired` is not a
  hole); it and `integrity_gap` share
  `LogPayload::gap_dropped` as the one definition of a hole. Before a session
  resumed from a truncated prefix writes again, the embedder deletes the rows
  from `Truncation::index()` onward (or resumes into a fresh id with
  `Holly::resume_copy`, a copy of the log's root, #1025) — else the
  old tombstone stays the first gap and the next load drops the new work.
  `session_store::read_path` (behind `SessionStore::read`) likewise distinguishes a
  crash-truncated *tail* line (tolerated with a warning) from *interior*
  corruption (a hole → hard error), and `list_sessions` skips-and-warns per bad
  file instead of aborting the whole enumeration — a pre-0.9 file is warned
  about once per process, not per refresh, and retention pruning (stat-only)
  removes it like any other.
- **Log compatibility — logs from 0.9 onward load**
  ([ADR-0275](../../adr/0275-session-started-carries-the-mode.md)). A
  session's permission mode rides its `SessionStarted { mode }`, a required
  field: a pre-0.9 start does not decode — `LogRecord::decode` returns the
  typed `RecordError::Unsupported` (text `session_store::PRE_0_9_LOG`) — and
  `read_path` refuses such a file with it in the error chain instead of
  reading it as corruption; there is no fallback to `build`. A non-empty log
  that starts nobody (its start row lost) is refused by core too (#1027), so
  every resumed session folds its start. The executor's mode map and the
  TUI's view seed a session's mode from its `SessionStarted` as well, so a
  lagged-away start-up `ModeChanged` leaves neither without it.
  Within 0.9 a protocol change still never strands a persisted log: a removed
  field is ignored (no protocol type denies unknown fields), and a removed
  variant's tag is appended to core's `RETIRED_IN_MSG_KINDS`/
  `RETIRED_OUT_EVENT_KINDS`. `LogPayload` decodes such a frame as
  `Retired { kind }` — every consumer skips it and `integrity_gap` does not
  count it, since it is an intentional retirement, not lost data; any
  *other* undecodable frame still fails as corruption. The live enums carry
  no catch-all, so the wire stays strict. Because `LogRecord` is the serde
  type, an embedder decoding its own rows inherits the same rules. The tags
  listed today (`set_agent`, the bash toggles, 0.7's `history`, #939) are
  pre-0.9 and kept only until a cleanup (#1110).
  **Pre-0.9 only, pending removal (#1110):** the retired built-in *agent*
  fallback ([ADR-0214](../../adr/archive/0214-retired-agent-logs-resume-as-general.md),
  [ADR-0215](../../adr/archive/0215-resume-fallback-per-session-and-read-only-narrowing.md),
  [ADR-0216](../../adr/archive/0216-resume-modes-ride-the-replay.md)) —
  `check_for_resume`'s `fallbacks`, the read-only narrowing to `research`
  and `ResumeCheck::paired_for_resume`'s synthetic `ModeChanged`s — fires
  only for a session last named `build`/`explore`/`research` that the
  catalog no longer carries — the built-ins a 0.6 log names. Such a log no
  longer loads, so from a 0.9 log the path is reached only by a user agent
  of one of those names that was since removed; otherwise
  `resume_with_mode` simply sends the cascading `SetMode` for
  `--mode`/config `mode:`.
  The logic is the pure `skutter::session_store::check_for_resume`, which also
  refuses a gap; `SessionStore::load_for_resume` and `resume_with_mode` wrap it for the
  heads. `load_for_resume` also refuses a compacted-away root, one a later
  root log's own `SessionStarted` names as its predecessor
  (`SessionStore::compacted_into`), naming the end of its chain to resume
  instead. `resume_with_mode` also resumes, parents first, every sub-agent
  the root's own hibernate put down (`session_store::revived_with`,
  [ADR-0247](../../adr/archive/0247-attended-sessions-wait-for-their-approver.md)),
  which core's cascade skips, so their parked cards come back on every
  resume path — the TUI, `run --resume`, the `serve` wake. The TUI resume
  modal and `skutter sessions` list conversations by head, never a
  compacted-away root or a sub-agent; a refusal that still happens is a TUI
  status line
  ([ADR-0243](../../adr/archive/0243-running-script-reads-mode-and-overlay-epochs.md)).
- **Deletion + startup auto-prune** (Issue 4, #1108). A conversation is
  deleted whole — `conv/<C>/` with its backups — by `d`/`Delete` on the TUI
  resume modal (by head id; the sessions modal refuses its live rows). It
  is **refused**, as a status line, while any of its sessions is in the
  TUI's live set or a writer holds its lock: "conversation `C` is open in
  this skutter" / "… open in another skutter". There is no CLI delete.
  Conversations also age out: `SessionStore::prune(retention_days)` runs
  **best-effort at startup** (`main.rs`, before any head, so the resume
  modal and `skutter sessions` reflect it), removing every conversation
  whose newest file is older than the window from **the current project's
  store only** — stat-only, skipping (debug line) one another skutter holds
  locked. The window resolves `config.yml`'s `session_retention_days` > the
  embedded default `30` ([ADR-0213](../../adr/archive/0213-prune-env-vars-and-catalog-knobs.md));
  an unreadable entry is a warn-and-skip, never fatal.
- **Pre-0.9 layout** (#1108). Root logs (`<store>/*.jsonl`) and the old
  `backups/` directly under the store are never read, modified, pruned or
  deleted: `skutter sessions` prints one stderr notice ("N logs at <dir> use
  the pre-0.9 layout this release cannot read; left untouched, delete them
  by hand"), the TUI resume modal shows it as a status line, the startup
  prune logs it at debug, and `run --resume <id>` / `inspect session <id>`
  of such an id fail with "session `<id>` is a pre-0.9 log at <path> …".

---

Previous: [§6c–§6d — Managed key file, onboarding & auxiliary models](keys-and-aux-models.md)
