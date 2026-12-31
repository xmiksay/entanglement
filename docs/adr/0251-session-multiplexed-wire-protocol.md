# 0251. Session-multiplexed wire protocol and the trust split
- Status: Proposed — Amended by ADR-0274, ADR-0275
- Date: 2026-12-01

## Context

The engine is an async actor (`Holly`) with a typed inbox (`InMsg`) and a
broadcast outbox (`OutEvent`). Every interface is an adapter over
`send`/`subscribe`: the in-process ABI, the stdio and WebSocket heads,
the TUI, and the embedders' own servers. In 0.7 the one protocol also
carried frames only `skutter` answered (MCP admin, history replay), wire
admission was one fixed allowlist, and several wire variants had no
remaining user (`PauseSession`/`ResumeSession`, `RetractQuestion`/
`ReplaceQuestion`, `SetToolOverlay`). nexial gates `SetMode` with its own
auth but could not admit it from the browser.

## Decision

1. **One engine protocol.** `InMsg`/`OutEvent` in `entanglement-core` are the
   only engine types every head uses. A frame that only one head answers is
   that head's extension, never an engine variant: `skutter`'s MCP admin
   frames (including its list query) and `ReplayFrom`/`History` live in
   `skutter::protocol` on a `CodingBus` (#939).
2. **Session-multiplexed and ordered.** Every frame carries a `SessionId`;
   `(session, seq)` is unique per authored event and delivered in seq
   order; one task per session id; detached work leases seqs; a retired
   session keeps its seq high-water. Ids are short, sortable and kind-tagged,
   minted by the engine; children and successors keep the tenant prefix.
   There is no pluggable id generator (#928).
3. **Trusted/untrusted split, per variant.** `Holly::send` is privileged.
   `send_from_wire` admits only what `EngineConfig::wire_policy` admits. The
   default is the fail-closed allowlist `InMsg::wire_allowed`; an embedder
   that gates a trusted-only frame itself admits it per variant
   (`WirePolicy::allow`, e.g. `set_mode`, #937). `Resume` is never
   deserialized, so no wire can forge it.
4. **Listing stays on the wire.** `ListSessions`, `ListQuestions`,
   `ListOperations` and `ListPending` are correlation-id query frames
   (maintainer decision on #937): three of the four answer executor state,
   `skutter serve`'s reconnect-and-wake flow is built on them, and
   `ListPending` is answered on the same loop as `Approve`/`Reject`, so a
   listing after an answer never shows the answered call.
5. **Outputs are structured data.** A tool result carries `is_error`,
   `duration_ms`, `exit_code` and an envelope as fields; `Usage` carries
   normalized stop reasons and cost; `FileChange` is path + kind + hash;
   messages carry multimodal content blocks; session display metadata is
   settable. Heads read fields, never parse text.
6. **Removed from the wire in 0.8:** `PauseSession`/`ResumeSession` (#921),
   `RetractQuestion`/`ReplaceQuestion` (#922), `SetToolOverlay` (#923).

## Consequences

- Adding a head never touches the engine, and a coding-only frame never
  widens the engine protocol embedders must handle.
- An embedder with its own authentication can open exactly the variants it
  gates; the default stays safe for a head that does not.
- Wire listing keeps its ordering guarantee and the reconnect path; core
  gains no query slot into the runtime.

## Alternatives considered

- **`List*` as `Holly` methods** (the original #937 ask). Dropped: core does
  not hold the data for three of them, so it would need a `dyn` query slot
  filled by the runtime; the wire heads would lose listing and with it the
  reconnect-and-wake path; and a direct read races an `Approve` still in the
  inbox.
- **A single "trusted head" flag** instead of per-variant admission.
  Rejected: too coarse — nexial wants `SetMode` from the browser, not
  `ToolResult` or `Spawn`.
- **Keep the coding frames in `InMsg`.** Rejected (#939): every embedder
  would carry variants it can never answer.

## Archived ADRs covered

This topic ADR takes over these archived ADRs' subject; each one's
status (current, superseded, removed or changed by a cleanup PR) is in
[`archive/MAPPING.md`](archive/MAPPING.md). Read them for history, not
for current behaviour.

- [ADR-0002](archive/0002-session-multiplexed-protocol.md) — Session-multiplexed wire protocol
- [ADR-0055](archive/0055-usage-cost-and-stop-reason-surfacing.md) — Usage/cost surfacing + normalized stop reason (`OutEvent::Usage`)
- [ADR-0060](archive/0060-filechange-audit-via-executor-as-path-kind-hash.md) — `FileChange` audit is emitted by the executor as `path + kind + hash`
- [ADR-0064](archive/0064-message-content-blocks.md) — `Message`/`Prompt` carry multimodal content blocks
- [ADR-0068](archive/0068-shared-per-session-seq-counter.md) — Shared per-session `seq` counter: runtime mints fresh seqs via `Holly::emit_for_session`
- [ADR-0069](archive/0069-trusted-untrusted-wire-frame-split.md) — Trusted/untrusted wire-frame split: privileged in-process `ToolResult`/`Spawn`
- [ADR-0072](archive/0072-protocol-warts-settled-before-serve.md) — Protocol warts settled before `serve` freezes the wire
- [ADR-0139](archive/0139-visible-session-states-working-and-waitingagent.md) — Visible session states — `Working` + `WaitingAgent`, and `Done` as the resting state
- [ADR-0151](archive/0151-settable-session-metadata.md) — Settable session display metadata (name + action)
- [ADR-0164](archive/0164-short-sortable-kind-tagged-ids.md) — Short, sortable, kind-tagged ids behind a pluggable generator
- [ADR-0176](archive/0176-structured-tool-result-is-error-and-duration-fields.md) — Structured tool-result channel: `is_error`/`duration_ms` as fields
- [ADR-0186](archive/0186-exit-code-joins-the-structured-tool-result-side-channel.md) — `exit_code` joins the structured tool-result side channel
- [ADR-0211](archive/0211-idgen-context-and-tenant-prefix-inheritance.md) — `IdGen` receives a lineage context; children and successors keep the tenant prefix
- [ADR-0239](archive/0239-retired-session-keeps-a-seq-high-water.md) — A retired session keeps a seq high-water
- [ADR-0244](archive/0244-seq-order-leases-and-one-task-per-id.md) — Seqs in delivery order, leased by detached work, one task per id
