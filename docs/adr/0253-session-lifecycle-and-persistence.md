# 0253. Session lifecycle and event-sourced persistence
- Status: Proposed — Amended by ADR-0275, ADR-0277
- Date: 2026-12-01

## Context

Sessions form trees (a root plus spawned sub-agents and compaction
successors), live for hours, and must be resumable after a restart or an
eviction. Embedders keep their logs in very different places (files, a
database), while `skutter` writes JSONL. In 0.7 the on-disk store lived in
the library, and the lifecycle had grown states and policies no embedder
used: a pause state between cancel and hibernate, an unknown-session
`Refuse` variant and a pluggable id generator.

## Decision

1. **Hierarchical sessions.** Every session knows its parent and root.
   `CloseSession` and `Resume` cascade over the spawn sub-tree.
2. **Event-sourced persistence through a sink.** The library's persistence
   tap subscribes to both directions of the ABI (`OutEvent` and inbound
   `InMsg`) and appends `LogRecord`s to an embedder-supplied `RecordSink`
   (append-only). The record types and the pure resume helpers
   (`LogRecord`, `LogPayload`, `pair_records`, `integrity_gap`,
   `resumable_prefix`) stay in the library; everything on disk — the
   per-root JSONL store, its file sink and the `ReplayFrom` answerer — is
   `skutter`'s (#932). A spawned child's initiating prompt is synthesized
   from its `Spawn`, so a child's log replays its first turn. A sink outage
   is a wire-visible transition (`PersistenceDegraded`/`PersistenceRecovered`).
3. **Hibernate is eviction, not termination.** A hibernated session is
   resumed by the next message for it. `EngineConfig.idle_ttl` optionally
   hibernates settled sessions. A message for an unknown id follows the
   `UnknownSession` policy: `SpawnBlank` (default) or `Resume(loader)` from
   the embedder's log; `Refuse` is removed (#927). The lazy-prompt path
   refuses a known hibernated sub-agent rather than respawning it blank.
4. **Resume answers to the ancestors.** A resumed sub-agent is clamped to
   its nearest ancestor's mode and folds its predecessor's teardown tail; a
   log naming a retired agent resumes as `general`.
5. **No pause state.** `PauseSession`/`ResumeSession` are removed (#921):
   `Stop` (end the turn) and hibernate (evict) cover the lifecycle.

## Consequences

- An embedder chooses its storage by writing a `RecordSink` and, if it wants
  lazy resume, a loader; the library never touches the disk.
- A session tree replays from one root file in `skutter`, or from whatever
  the embedder's sink keeps.
- Fewer lifecycle states means fewer cross-product cases in the supervisor
  (hibernate × pause × compaction).

## Alternatives considered

- **Snapshot persistence** instead of an event log. Rejected: a snapshot
  cannot replay the exact request bytes, and it duplicates state the events
  already carry.
- **Keep the JSONL store in the library.** Rejected (#932): no embedder uses
  it, and it pulled user-directory resolution into the library.
- **Keep `Refuse` and the pause state.** Removed (#927, #921): an embedder
  that must not create sessions gates its own front door; pause had no
  user beyond `Stop` + hibernate.

## Archived ADRs covered

This topic ADR takes over these archived ADRs' subject; each one's
status (current, superseded, removed or changed by a cleanup PR) is in
[`archive/MAPPING.md`](archive/MAPPING.md). Read them for history, not
for current behaviour.

- [ADR-0020](archive/0020-event-sourced-session-persistence.md) — Event-sourced session persistence
- [ADR-0021](archive/0021-hierarchical-session-model.md) — Hierarchical session data model
- [ADR-0028](archive/0028-session-lifecycle-enumeration-and-backpressure.md) — Session lifecycle: enumeration, explicit close, non-blocking routing
- [ADR-0056](archive/0056-closesession-cascades-over-spawn-subtree.md) — `CloseSession` cascades over the spawn sub-tree
- [ADR-0077](archive/0077-session-hibernation-evictable-resumable.md) — Session hibernation — evict in-memory state without tombstoning, resumable later
- [ADR-0086](archive/0086-recordsink-pluggable-persistence-append-target.md) — `RecordSink` — pluggable persistence append target
- [ADR-0090](archive/0090-idle-ttl-auto-hibernation.md) — Optional `idle_ttl` — supervisor auto-hibernates settled sessions
- [ADR-0105](archive/0105-expose-idle-ttl-via-runtime-config.md) — Expose `EngineConfig.idle_ttl` via `config.yml` — an engine-global setting, not a `serve`-only flag
- [ADR-0112](archive/0112-resume-cascades-over-the-spawn-subtree.md) — `Resume` cascades over the spawn sub-tree; the re-announced `SessionStarted` carries the replayed `predecessor`
- [ADR-0113](archive/0113-persistence-synthesizes-a-spawned-childs-initiating-prompt.md) — Persistence synthesizes a spawned child's initiating prompt from the cached `Spawn`
- [ADR-0168](archive/0168-lazy-prompt-refuses-a-known-hibernated-child.md) — The lazy-`Prompt` path refuses a known hibernated sub-agent child instead of blank-respawning it
- [ADR-0208](archive/0208-pause-resume-a-hold-between-cancel-and-hibernate.md) — `PauseSession`/`ResumeSession` — a hold between cancel and hibernate
- [ADR-0210](archive/0210-unknown-session-policy.md) — Unknown-session policy: `SpawnBlank` \| `Refuse` \| `Resume(loader)`
- [ADR-0214](archive/0214-retired-agent-logs-resume-as-general.md) — Logs naming a retired agent resume as `general`
- [ADR-0215](archive/0215-resume-fallback-per-session-and-read-only-narrowing.md) — Resume fallback per session, with read-only narrowing
- [ADR-0216](archive/0216-resume-modes-ride-the-replay.md) — Resume modes ride the replay when any session is forced
- [ADR-0246](archive/0246-resume-under-ancestors-and-the-teardown-tail.md) — A resumed sub-agent answers to its ancestors, and inherits its predecessor's teardown tail
