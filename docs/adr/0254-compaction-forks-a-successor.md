# 0254. Every compaction forks a successor the engine creates
- Status: Proposed — Amended by ADR-0274
- Date: 2026-12-01

## Context

A long session outgrows the model's context window and must be compacted.
Rewriting a live context in place breaks the guarantee that a log replays
exactly ([ADR-0252](0252-deterministic-turn-loop.md)) and busts the
provider's cached prefix. Older releases compacted in place on overflow and
left the manual `/compact` successor to the head; site (pinned to 0.6) still
builds that successor by hand. #938 asked for the engine to create the
successor and to drop the inheritance rules that existed only for
background scripts.

## Decision

1. **No path rewrites a live context.** Manual `compact` (a `Oneshot`),
   auto-summarize on overflow and the prune-only fallback all fork a
   successor session through one engine function (`fork_successor`): the
   source emits `Compacted` as its last content event, the successor is
   spawned with `predecessor: Some(source)` and the source is closed. The
   successor is seeded with the summary (or the pruned clone) plus a
   verbatim keep-tail.
2. **The engine creates the successor; embedders never do.** This is true
   since 0.7.0. A hand-built second successor is refused. A head follows the
   change through `SessionStarted.predecessor`. `InMsg::Spawn.predecessor`
   stays on the trusted protocol (maintainer decision on #938, option A).
3. **The successor takes the source's place.** It inherits user, mode, model
   and workdir, keeps the source's place in the spawn tree and adopts its
   live sub-agents (`ParentChanged`). It also inherits the source's
   background work — `bash` jobs, retained outputs and background scripts —
   and a background script's parked card moves to it; a running script
   from then on grades and grants as the successor. These rules stay
   because background scripts stay in the library
   ([ADR-0260](0260-native-sandboxed-rhai-scripting.md), #933 option A).
4. **A lineage is linear.** A compacted-away session is not resumable;
   heals walk the whole chain. `/fork` is the non-compacting copy: a new
   session with the same history and no retirement.

## Consequences

- Every log replays exactly, compacted sessions included; replay's
  `Compacted` fold is a no-op.
- A head must follow a session-id change on every compaction, which the
  `predecessor` link makes mechanical.
- site's hand-built successor is adoption work in the site repository
  (tracked in #914), not a library change.

## Alternatives considered

- **In-place compaction** (the old auto-summarize and the silent prune).
  Rejected: live and replayed histories diverge, and the cached prefix is
  lost silently.
- **Let the embedder build the successor.** Rejected: every embedder would
  reimplement placement, adoption and inheritance, and the engine already
  does it in one place.
- **Remove `predecessor` from the public `Spawn`** (#938 option B).
  Rejected: it changes the wire shape and removes a test seam for no
  behaviour gain.
- **Drop the inheritance rules** (#938 part 2). Void: background scripts,
  `bash` jobs and retained outputs still rely on them.

## Archived ADRs covered

This topic ADR takes over these archived ADRs' subject; each one's
status (current, superseded, removed or changed by a cleanup PR) is in
[`archive/MAPPING.md`](archive/MAPPING.md). Read them for history, not
for current behaviour.

- [ADR-0082](archive/0082-single-shot-session-ops-and-persisted-compaction.md) — Single-shot session ops (`InMsg::Oneshot`) and persisted compaction
- [ADR-0101](archive/0101-compaction-forks-into-a-new-session-copy-on-write.md) — Compaction forks into a new session (copy-on-write)
- [ADR-0102](archive/0102-compact-keep-tail-verbatim-in-the-fork-prompt.md) — `/compact` keep-tail: a verbatim tail composed into the fork prompt
- [ADR-0103](archive/0103-auto-summarize-on-context-overflow.md) — Auto-summarize on context overflow, in place — distinct from `/compact`'s copy-on-write
- [ADR-0110](archive/0110-compaction-successor-closes-predecessor.md) — `/compact` forks a *successor* and retires the source — and each session tracks its lineage
- [ADR-0121](archive/0121-prune-only-compact-stays-silent.md) — Prune-only `Context::compact` stays silent — accepted live/replay divergence
- [ADR-0205](archive/0205-every-compaction-forks-a-successor-session.md) — Every compaction forks a successor session; no log is ever rewritten in place
- [ADR-0223](archive/0223-non-compacting-session-fork.md) — Non-compacting session fork (`/fork`)
- [ADR-0231](archive/0231-compaction-successor-inherits-background-work.md) — A compaction successor inherits its predecessor's background work
- [ADR-0234](archive/0234-live-sub-agents-survive-compaction.md) — Live sub-agents survive compaction
- [ADR-0238](archive/0238-compaction-moves-a-background-scripts-card.md) — A compaction moves a background script's parked card to the successor
- [ADR-0241](archive/0241-background-script-follows-compaction.md) — A background script follows its session's compaction
- [ADR-0242](archive/0242-compaction-heals-walk-the-whole-chain.md) — Compaction heals walk the whole chain
- [ADR-0243](archive/0243-running-script-reads-mode-and-overlay-epochs.md) — A running script re-reads its mode and drops overlay entries by mode epoch
