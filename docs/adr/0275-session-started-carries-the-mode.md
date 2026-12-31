# 0275. `SessionStarted` carries the session's mode; pre-0.9 logs are not resumed
- Status: Proposed
- Date: 2026-12-31

Amends [ADR-0253](0253-session-lifecycle-and-persistence.md) (what a log
must hold to resume) and [ADR-0251](0251-session-multiplexed-wire-protocol.md)
(one more field on a wire event) (#1027, #1102, epic #1018).

## Context

Since #638, `SessionStarted` carries the session's agent, so replay never
needs the start-up `AgentChanged`. The permission mode had no such record.
Only the start-up `ModeChanged` right after the start recorded it. A log
that lost that one record rebuilt the session under the default `build`.
Such a log can come from a persistence-tap hole kept in a
`resumable_prefix` cut (the `Gap` tombstone lands after the hole), a
filtered slice or a crash between the two records. A `plan` or `research`
session then resumed wider than it ran. An embedder carried a
`repair_profile` workaround for this (#1027).

A first fix refused such a log by position: a session whose last start came
after some `ModeChanged` with none of its own since. That rule had to exempt
pre-modes 0.6 logs, which record no mode at all. Because of that exemption
it could not catch a session whose lost record would have been the log's
first `ModeChanged`, such as a fresh root's (#1102).

## Decision

1. **`OutEvent::SessionStarted { mode }`** is a required field. Every start
   announces the mode it starts in: a fresh spawn, a resume's re-announce,
   a compaction successor, a `ForkSession` copy and a `resume_copy`. For a
   resume this is the mode after the ADR-0246 ancestor clamp. The start-up
   `ModeChanged` is still emitted; the executor's mode map and the TUI
   seed a session's mode from its start too, so a lagged-away
   `ModeChanged` leaves neither without one.
2. **Replay takes a session's mode from its last `SessionStarted`**, then
   folds the `ModeChanged`s after it. A mode from an earlier run never
   outlives a later start. The supervisor reads an ancestor's logged mode
   for the ADR-0246 clamp the same way.
3. **No backward compatibility.** A `SessionStarted` without `mode` does
   not decode. The runtime types the case: `LogRecord::decode` returns
   `RecordError::Unsupported` (only for a start missing exactly `mode`;
   any other bad row is `Corrupt`), `resumable_prefix` cuts there as
   `Truncation::Unsupported`, and `skutter` refuses such a file with it
   rather than reading it as corruption. A pre-0.9 log is not resumed, and
   nothing falls back to `build`. The positional mode-record check is not
   shipped.
4. **A log must start what it resumes.** A non-empty log that starts
   nobody — its start row lost, or a bare pre-0.9 log — is refused by
   `Holly::resume`/`resume_copy` and `Session::replay` instead of folding
   it whole under the default agent and mode. An empty log still starts a
   blank session.

## Consequences

- One rule: a session's mode always comes from its start record. No
  integrity check or embedder-side repair is needed for a lost
  `ModeChanged`.
- Logs written before 0.9 (0.6, 0.7, 0.8) do not load. The 0.6.0 log
  fixture and its tests are removed. Older tolerances that only such logs
  needed (retired frame kinds, retired-agent fallbacks) are now unused for
  pre-0.9 logs and are left for a separate cleanup.
- Every `SessionStarted` constructor names a mode. This is mechanical and
  mostly in tests.

## Alternatives considered

- **The positional `ModeFacts` refusal.** Rejected because of its blind spot
  (#1102) and its cost. It needed a per-session exemption for 0.6 logs, a
  `skutter` keep-down path for sub-agents and refusal plumbing in both
  resume paths.
- **An optional `mode` with a `build` default.** Rejected: an old log would
  silently resume wider than it ran, which is the bug this ADR removes.
- **Keep reading old logs through a compatibility path.** Rejected by the
  maintainer for 0.9. The embedders that matter resume from 0.9 logs, and
  every compatibility path has to be tested forever.
