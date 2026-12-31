# Wire protocol §2 — Trust split, session lifecycle & single-shot ops

> Part of the [wire protocol module](../protocol.md) of the [architecture overview](../../architecture.md).

**Trusted/untrusted frame split** (#155, [ADR-0069](../../adr/archive/0069-trusted-untrusted-wire-frame-split.md)).
`InMsg` has two entry points. `Holly::send` is **privileged in-process**: an
embedder holding a `Holly` (a head, the runtime tool executor) authors any
frame. `Holly::send_from_wire` is the **untrusted** path a wire head (stdio
`pipe`, WebSocket `serve`) calls after deserializing a line — it enforces the
engine's `EngineConfig::wire_policy` (#937), whose default is the
`InMsg::wire_allowed()` allowlist, and refuses (`WireError::Privileged`, not
routed) the trusted-only variants: `ToolResult` (a forged one resolves
a parked turn on `request_id` alone, bypassing execution *and* permission),
`Spawn` (bypasses the tool path's `spawn_refusal` gate, #119), `Resume`
(internal, `#[serde(skip)]`), `HibernateSession` (an embedder memory-eviction
control — a wire head must not evict another session's in-memory state, #318),
`SetMode` ([ADR-0207](../../adr/archive/0207-permission-modes-replace-agent-borne-authority.md):
the mode *is* the session's authority, so a forged one widens every later
tool grade — e.g. into `auto` — with no approval; the model's own way to
widen is the force-parked `request_mode` tool, and the TUI `/mode` sends over
`Holly::send`),
`RevertFiles` (#731, [ADR-0212](../../adr/archive/0212-undo-rewind-via-per-write-file-backups.md):
it rewrites and deletes files in the user's working tree from the session's
backups), `ForkSession` (#786, [ADR-0223](../../adr/archive/0223-non-compacting-session-fork.md):
it mints a session, so it stays a trusted head's call like `Spawn`), `SetWorkdir` (#764,
[ADR-0224](../../adr/archive/0224-session-working-directory.md): its `approve` records an
escape-root grant), `Compact` (#1047, [ADR-0274](../../adr/0274-host-compaction-with-a-successor-prompt.md):
its `system_prompt` replaces the successor's whole instruction set; a wire
head keeps `Oneshot { op: "compact" }`, whose args never carry one). A refused frame is `WireError::Privileged`. The MCP
admin frames left the engine protocol for `skutter`'s coding extension
(#939); its wire heads apply the same split to them — `McpAdd`/`McpRemove`/
`McpAuth` trusted-only ([ADR-0124](../../adr/archive/0124-wire-refused-mcp-mutation-and-stdio-key-scrub.md),
[ADR-0153](../../adr/archive/0153-mcp-server-oauth.md)), `McpList` wire-allowed
([heads §6](../heads/stdio-and-serve.md#skutters-coding-protocol-extension-939)).
`wire_allowed`
is an explicit exhaustive allowlist `match`
(ADR-0124), so a new variant is wire-refused until deliberately opted in — a
compile error to skip, mirroring `session()`/`variant_name()`.
**Per-variant wire policy** (#937): an embedder whose own head
authenticates and gates a trusted-only frame admits it by its `kind` tag —
`WirePolicy::default().allow("set_mode")?` on `EngineConfig::wire_policy`
(nexial gates the mode a user may switch to, then relays `set_mode`);
core then routes it from the wire exactly as from `Holly::send`. `allow`
takes only the trusted-only kinds above except `resume` (internal, never
on a wire) and fails with `ConfigError::NotWireAdmittable` otherwise, so a
typo never leaves the frame silently refused. A new trusted-only variant is
unadmittable until added to the policy's opt-in list. `skutter`'s heads
keep the default. The executor
folds a completed tool round-trip back
over the named privileged handle `Holly::submit_tool_result` (used by
`seam::reply_content`, the single fold-back site). Under the local single-user
`serve` scope ([ADR-0048](../../adr/archive/0048-serve-head-local-trust-model.md)) this is
robustness/UX — which cooperating local client owns a frame — not defence against
a remote attacker; the WS head routes every inbound frame through
`send_from_wire` and implements per-connection `Approve` ownership (#402,
[ADR-0107](../../adr/archive/0107-ws-per-connection-approval-ownership.md)).

**Session lifecycle** (✅ #21, [ADR-0028](../../adr/archive/0028-session-lifecycle-enumeration-and-backpressure.md)).
`ListSessions` and `CloseSession` are **supervisor-global**: the supervisor
answers/acts on them directly rather than routing to a session task.
`ListSessions` returns one `SessionList` snapshot of the live
`SessionInfo{session,parent?,predecessor?,agent,root,user?}` set (`predecessor`: a compaction successor's source, ADR-0211; the same record `Holly::session_info` reads synchronously; `parent` is the one field that can change later, on a `ParentChanged`, ADR-0234) — a reconnecting
head enumerates in one round-trip instead of folding the whole broadcast. Both
the query and the reply carry an opaque **`correlation_id`** the head mints and
the reply echoes — not an overloaded `SessionId` (#160, [ADR-0072](../../adr/archive/0072-protocol-warts-settled-before-serve.md)),
so `InMsg::session()`/`OutEvent::session()` return `Option<&SessionId>` and are
`None` for these session-less queries (a head's event router drops a `None`
rather than keying a phantom per-session view). The **`profile_detail`** field
this paragraph used to describe (**#189**, on `AgentChanged`/`SessionInfo`) is
**deleted entirely** — [ADR-0207](../../adr/archive/0207-permission-modes-replace-agent-borne-authority.md)
retired the `mode`/tool-mask/`PermissionProfile` posture it carried along
with `Agent`'s authority fields, so there is nothing left to resolve
into it. A head wanting a session's permission posture reads `ModeChanged`
(the opaque `mode: String`, fired once at session start and again on every
live `SetMode`) and, for the mode's actual rules, `skutter inspect modes
<name>` — there is no wire query for the resolved rule table itself yet.
`CloseSession` drops the session's command
channel so its task exits and emits `SessionEnded` — the explicit destroy `Stop`
(cancel-semantics, ADR-0017) does not perform. It **cascades** over the spawn
sub-tree (**#180**): the supervisor walks the child→parent links and closes every
transitive descendant alongside the target, so a spawned sub-agent is never left
orphaned — running with no consumer for its answers and burning provider tokens.
(This is the explicit-destroy path only; a parent `Stop` still does *not* cascade
to un-polled `agent { background: true }` children, ADR-0026 — collected via `poll`, #605.) Session ids are single-use: after
`SessionEnded`, mint a fresh id — `SessionId::new_uuid()` (kept name for
call-site compatibility; it mints the ADR-0164 `s-<hex>` scheme, not an actual
UUID; it is `mint_id(IdKind::Session, None)`, [ADR-0164](../../adr/archive/0164-short-sortable-kind-tagged-ids.md))
— rather than reuse a closed id (which would restart `seq` at 0). The supervisor routes to sessions with a
non-blocking `try_send` + bounded retry, shedding to a saturated session rather
than parking its single loop and stalling every other session.

**Session hibernation** (#318, [ADR-0077](../../adr/archive/0077-session-hibernation-evictable-resumable.md))
is a **third lifecycle state** between `live` and the terminal `closed`
tombstone. `HibernateSession{session}` (trusted-only — an embedder memory-eviction
control, not wire-allowed; `Holly::hibernate` is the wrapper) tears the session
task + its spawn sub-tree down (the same cascade `CloseSession` uses) and drops
each `Context`, but records **no** tombstone in the `closed` set — the map entry is
removed (memory released, gone from `ListSessions`) yet the id stays **resumable**:
a later `Holly::resume(id, records)` rebuilds it from the embedder's event log
exactly like the restart path, re-offering a turn parked mid-approval
([ADR-0061](../../adr/archive/0061-parked-turn-state-batch-tool-resolution.md)/[ADR-0071](../../adr/archive/0071-parked-turn-reoffer-timer.md)).
The task emits a distinct lifecycle `SessionHibernated{session,ts}` (no `seq`) so
heads/persistence taps tell eviction from termination; the runtime executor
releases its per-session bookkeeping on it as on `SessionEnded`. Hibernating a
turn **parked on approval** is safe (re-offer); a turn **mid-stream** is
*stop-then-hibernate* — the supervisor's command-sender drop cancels the round
(ADR-0017 cancel semantics), and its uncommitted text-only tail is discarded
exactly as `Session::replay` drops such a tail, so resume is lossless w.r.t. the
log. `closed` ids stay terminal (`resume` still refuses them); the embedder is
expected to `resume` before re-prompting a hibernated id. Core snapshots nothing —
rebuild is the embedder's log replay, keeping the no-DB-in-core boundary intact.
An **optional idle-TTL sweep** now drives `HibernateSession` automatically
(#363, [ADR-0090](../../adr/archive/0090-idle-ttl-auto-hibernation.md)): `EngineConfig.idle_ttl`
(`None` by default — eviction stays embedder-driven when unset) arms a
supervisor-level poll that auto-hibernates a **settled** root (and its whole
spawn sub-tree) once idle past the TTL — see the engine doc for the mechanism;
a hibernated descendant counts as settled, one still loading does not
([ADR-0246](../../adr/archive/0246-resume-under-ancestors-and-the-teardown-tail.md)).
**A resumed sub-agent answers to its ancestors**
([ADR-0246](../../adr/archive/0246-resume-under-ancestors-and-the-teardown-tail.md)):
on every resume path its replayed mode is clamped to its nearest ancestor's
current mode (live, else logged) when that is provably stricter, once (a
later widening of the ancestor does not undo it), and an ADR-0210 load that
finishes with an ancestor closed, or with the id itself or an ancestor
hibernated while it ran and still down, refuses its queued sends instead of
starting it.

**Late-subscriber history fetch** (#160, [ADR-0072](../../adr/archive/0072-protocol-warts-settled-before-serve.md)).
The event log belongs to the embedder (core holds no log, and since #932 the
library stores none), so the history query is the log owner's frame, not the
engine's (#939): `skutter`'s coding extension carries
`ReplayFrom{session,correlation_id,after_seq}` → one
`History{correlation_id,session,events}` snapshot of every persisted content
event whose `seq` exceeds `after_seq`, answered by `skutter/src/history.rs`
from the session's own file in its conversation — that session's events
only, a root's or a sub-agent's, never its sub-agents'
([ADR-0277](../../adr/0277-skutter-conversation-store.md),
[heads §6](../heads/stdio-and-serve.md#skutters-coding-protocol-extension-939)).
An embedder with its own log answers its own head's equivalent. Neither frame is
persisted nor folded on replay.

- **Session-multiplexed** like the `agent` reference's `task_id`: one connection
  routes many sessions by `SessionId`.
- **Monotonic `seq`** on content events so a head can dedupe against replayed
  history (`agent`'s pattern); lifecycle/query frames (`Status`, `AgentChanged`,
  `SessionList`, …) carry no `seq`. `OutEvent::seq()` returns
  `Option<u64>` — `None` for those — so the real seq-`0` sentinel below is a
  distinct `Some(0)`, not confused with "no seq" (#160, [ADR-0072](../../adr/archive/0072-protocol-warts-settled-before-serve.md)).
- **`(session, seq)` is unique across every authored content event** (#157). The
  seq comes from **one per-session counter** (`Arc<SeqCell>`), shared by the
  core session task and the runtime through a supervisor-held registry: a session
  task registers its counter on start / retires it on exit, and a runtime service
  authoring an event for a *parked* session — an approval `ToolRequest`/
  `UserQuestion`, a `Plan`/`TaskList` snapshot, a `FileChange` — mints a **fresh**
  seq from that same counter via `Holly::emit_for_session` instead of reusing the
  parked `ToolExec` seq (the pre-#157 defect that split authorship across crates
  and made a strict `seq > last` dedupe drop every approval prompt). The seq-less
  `Status` transitions the runtime emits around a parked call go through
  `Holly::emit_status`; the raw outbound sender is no longer exposed.
  - **Delivery order is seq order** (#893,
    [ADR-0244](../../adr/archive/0244-seq-order-leases-and-one-task-per-id.md)). Every
    emitter mints the seq and broadcasts the event inside the session's own
    `SeqCell` lock (`SeqCell::emit` in the session task, `emit_for_session`
    and supervisor errors through the registry), so two emitters for one
    session can't deliver seq 6 before seq 5. The lock is per session and the
    broadcast `send` never blocks.
  - **A retired session keeps its counter** (#884,
    [ADR-0239](../../adr/archive/0239-retired-session-keeps-a-seq-high-water.md)).
    Retiring a session (hibernate, end or close) moves its cell to the
    registry's `retired` map. Detached work still running for the id (a
    background script's card, ADR-0237) mints above every seq already used,
    and a resume (or re-spawn) gets the same cell back, raised to the replay's
    highest seq, so no seq is reused even when the log missed those events.
    `Holly::is_live` reads only the live counters, so a retired cell never
    makes an id live. The map keeps 4096 unpinned ids and evicts the one
    touched longest ago; a cell held outside the registry is pinned and never
    evicted, and with every entry pinned the map grows past the cap. A
    background `script` run holds a `SeqLease` (`Holly::seq_lease`) on its
    session, and on each compaction successor it follows, until it ends
    (#891, ADR-0244).
  - **One task per id** (#892, ADR-0244). A hibernate leaves the old task's
    exit signal in the supervisor's `retiring` map. A task started for the
    id meanwhile (a `Resume`, a lazy prompt, a load, a `Spawn`) is live to
    the supervisor at once (routing, `ListSessions`/`session_info`,
    cascades) but waits on that signal before it registers its seq cell or
    emits anything, so `Holly::is_live` reads `false` until it starts; what
    it is sent buffers in its inbox in order. Closed or hibernated before it
    ran, it ends silently: no `SessionEnded`, and its buffered frames get no
    reply.
    The supervisor never waits, and a close is never blocked. A resume
    cascade leaves a still-retiring child hibernated, as the complete log
    (which will hold its `SessionHibernated`, unless its task panicked)
    would.
  - **The teardown tail** (#906,
    [ADR-0246](../../adr/archive/0246-resume-under-ancestors-and-the-teardown-tail.md)).
    The exit signal carries every outbox event for the id except live-only
    ones from the `Hibernate` send to the old task's exit (at most 1024;
    none after a panic or a lagged tap), and the old task's final mode,
    which the new task takes as it is. A resumed task re-folds its records plus the part of
    that tail they don't hold through `Session::replay` before it starts, so
    a late `FilesReverted` (or mode/workdir switch) reaches its context as a
    later replay of the log would. Events emitted before the `Hibernate` but
    after the head read its records are the head's concern.
  - **Seq `0` is the sentinel for an id with no sequence**: an `Error` the
    supervisor emits for an id that **never started** (a refused spawn, a
    `SessionLoader` answering `None` for an unknown id), or one whose unpinned counter
    was evicted (ADR-0244), has no counter to draw from, so it carries
    `seq == 0` — a value no counter mints, so it can't collide with content —
    and a head renders it **unconditionally** (the seq-`0` bypass) rather than
    dropping it under a `seq > last` dedupe (ex-#159, the reason
    supervisor-shed errors were invisible in the TUI). No entry is created for
    such an id. A supervisor error for a live or retired session (a saturated
    channel, a `Prompt` racing behind a close) mints a real seq and takes its
    ordered place in that stream.

**Single-shot session ops — `InMsg::Oneshot`** (#324, [ADR-0082](../../adr/archive/0082-single-shot-session-ops-and-persisted-compaction.md)).
A generic **wire envelope** — `{session, op: String, args: Value}` — for a single
out-of-band LLM call outside the turn loop, not a plugin registry: the
genericity lives in the wire shape, so a future op needs no new `InMsg`
variant/`wire_allowed`/`SessionCmd`, just a new `match` arm in
`session::ops::run_oneshot`. `"compact"` (session compaction via LLM
summarization) is the first and only op today; an unknown `op` is a
recoverable `Error`. Wire-allowed (mutates only the caller's own session) and
deferred while a turn is live via the same stash gate as `SetModel`
(unlike `SetMode`, which applies immediately, #560)
— a oneshot never runs concurrently with a turn, which is what lets it reuse
the session's `&mut Llm` handle directly instead of racing the turn loop's
inbox `select!`. On success it emits the **persisted, seq-bearing**
`OutEvent::Compacted{session,seq,summary,kept,auto,mode}` — persistence and
`skutter`'s `ReplayFrom` history cover it for free (both are variant-agnostic over any
`seq()`-bearing event). **Every compaction forks a successor and retires this
session** ([ADR-0205](../../adr/archive/0205-every-compaction-forks-a-successor-session.md),
generalizing ADR-0101/0110): the source's `Context` is **never** mutated on any
path, so this event is always a *report*, and `Session::replay`'s `Compacted`
fold is a **no-op** in every case — including legacy `auto: true` records, whose
in-place mutation is deliberately not replayed, because the log still holds the
history the retired source actually had.

The engine mints the successor itself (`session/fork.rs`): it sends
`InMsg::Spawn { parent: None, predecessor: Some(source), agent: <source
profile>, prompt: <summary> }` followed by `InMsg::CloseSession { source }`.
**A head learns the successor's id from that successor's own
`SessionStarted { predecessor: Some(source), .. }`**, not from a field here —
the lineage edge already existed (ADR-0110) and is the one authoritative
statement of the relationship. A head tracking a single session rebinds to the
successor on that event, since the turn and its `Done` land there; a head that
just relays (`pipe`, `serve`) needs no change at all. A `ToolResult` still
addressed to the retired source is redirected to its successor by the
supervisor rather than refused as a closed id; `Holly::successor_of` reads the
same source → successor chain synchronously, and `Holly::predecessors_of`
walks it backwards, nearest first ([ADR-0242](../../adr/archive/0242-compaction-heals-walk-the-whole-chain.md)).

**Sub-agents survive the fork** ([ADR-0234](../../adr/archive/0234-live-sub-agents-survive-compaction.md)).
While handling the successor's `Spawn`, before the source's `CloseSession` is
dequeued, the supervisor moves the source's live direct children under the
successor and announces each with `ParentChanged{session,parent}`, so the close
cascade ends only the source. A sub-agent's own successor starts under that
sub-agent's parent (`SessionStarted{parent: Some(p), predecessor: Some(source),
root: false}`), so it needs no extra event. `/fork` moves nothing.

**The host's typed compaction — `InMsg::Compact`** (#1047,
[ADR-0274](../../adr/0274-host-compaction-with-a-successor-prompt.md)). The
same op as `Oneshot`'s `"compact"` (typed `instructions`/`kept`), plus an
optional `system_prompt` the successor runs on. The summary request is made
under the source's own prompt; the successor's `Spawn` carries the new one
in-process and the successor announces it, at its fresh start only, as
`SystemPromptChanged{session,system_prompt}` — the record its log keeps, so a
replay or resume runs on it with no resolver state. A pinned prompt wins over
`system_prompt_resolver` and the agent's own (`modes_preamble` is still
appended), and is carried on by every later successor or `/fork` of the
session. Failure is the ordinary `Error` + `Done` on the source, which stays
live on its own prompt — the host retries or rolls back; nothing is left
pending anywhere. A blank `system_prompt` fails that way. A `Compact` (or
`Oneshot` compaction) the source can no longer run because it forked first —
queued behind an earlier compaction, or stashed behind a turn that
overflowed — is answered on the source with an `Error` naming the successor
plus a `Done`, right after its `Compacted` and before its `SessionEnded`;
a closed or unknown id refuses one with an `Error` + `Done` too. **After
`Compacted`, a source's later `Error`/`Done` only close the compaction op
itself (a manual compaction's own `Done`) or answer commands queued behind
the fork, never the turn a head is following** — a host waiting for its own
`Compact` takes the first `Done` after its `Compacted`: the turn goes on in
the successor, so a head waiting for it ignores them and follows
`SessionStarted { predecessor }` (`skutter run` and the runtime's sub-agent
answer collector do). The successor's records come after the source's
`SessionEnded`. A pinned prompt is not re-announced on resume (it would
re-log the whole prompt each time); replay restores it from the log. A pin is never cleared (#1085). Trusted-only (admittable with `WirePolicy::allow("compact")`).

`kept` (#397, ADR-0102) is how many trailing messages ride verbatim inside
`summary` rather than being paraphrased — clamped to the nearest safe turn
boundary by `Context::safe_kept`; `0` (the default) means the whole history was
summarized with no verbatim tail, matching every pre-#397 record.

`auto` and `mode` (`#[serde(default)]`, so every older record deserializes
unchanged) name which path ran: `auto: false` + `mode: summary` is the manual
`/compact` op; `auto: true` + `mode: summary` is auto-summarize on context
overflow (#398, [ADR-0103](../../adr/archive/0103-auto-summarize-on-context-overflow.md));
`auto: true` + `mode: prune` is the prune-only fallback, which has no LLM
summary — `summary` then carries the placeholder-pruned transcript that seeds
the successor. That last case is new wire surface: ADR-0121 had the prune stay
silent, which ADR-0205 retires, because a head cannot follow a session id
change it is never told about.

---

Previous: [§2 — Message types, questions & queries](messages.md) · Next: [§2 — Live generation & metadata](live-settings.md)
