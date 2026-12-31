# Embedding §3a — Live and flush barriers

> Part of the [embedding guide](../embedding.md), next to
> [§3 — Custom persistence](persistence.md).

Three waits an embedder used to build from polling loops (#1028, #1046):
"is the session up yet", "is its log in my store yet", and "has shutdown
written everything". Each resolves on the engine's own facts and ends with
a typed outcome — never a hang.

## Waiting for a session to go live — `Holly::await_live`

```rust
use entanglement_core::LiveError;

holly.send(InMsg::prompt(id.clone(), text)).await?; // lazy root, a load, …
match holly.await_live(&id, Duration::from_secs(5)).await {
    Ok(()) => { /* SessionStarted seen, or it already was live */ }
    Err(LiveError::Refused(why)) => { /* the load/resume was refused: `why` is the Error */ }
    Err(LiveError::Timeout) => { /* neither a start nor a refusal in time */ }
    Err(LiveError::Closed) => { /* the engine shut down */ }
}
```

It resolves at once for a live id, else on the id's `SessionStarted` —
whatever starts it: a lazy root's first message (`UnknownSession::SpawnBlank`),
a `SessionLoader` load (`UnknownSession::Resume`), an explicit
`Holly::resume`, a sub-agent resumed by its own id (#1025). It subscribes
before it checks `is_live`, so a start racing the call is never missed; call
it before or after the `send` that starts the session — it only waits, it
starts nothing.

`Refused` is an `OutEvent::Error` for the id that arrives while the
supervisor is not starting it (`Holly::session_info` is `None`): a loader
answering `None` ("unknown session …"), a failed load, a log that never
starts the id, a closed id. An `Error` of a session already being started —
a resumed workdir that fell back to the project root, a `SetWorkdir`
refused right behind a lazy root's first prompt — keeps it waiting for the
start. A broadcast lag that skipped the start is covered (it re-reads
`is_live`); one that skipped a refusal waits out the timeout.

## Waiting for records to reach the sink — `Engine::flush`

```rust
use entanglement_runtime::persistence::{FlushError, FlushUpTo};

// After the turn's Done (seq `n`) reached your head:
engine.flush(&id, FlushUpTo::Seq(n), Duration::from_secs(5)).await?;
// After a close, to cover its seq-less SessionEnded too:
engine.flush(&id, FlushUpTo::Emitted, Duration::from_secs(5)).await?;
```

`Ok` once the tap handed every covered record of the session to your
`RecordSink::append` and it returned `Ok`:

- `FlushUpTo::Seq(n)` covers the session's content events up to seq `n` and
  every inbound record before them (the tap drains inbound first). It waits
  for a seq not emitted yet, so a barrier asked before the turn resolves
  once the turn got there. Seq-less events after `n` (`SessionEnded`,
  `ModeChanged`, `SystemPromptChanged`, …) are not covered.
- `FlushUpTo::Emitted` covers everything broadcast before the tap took the
  request, seq-less events included. An `InMsg` counts once the supervisor
  took it from the inbox (its fan-out), not when `send` returned — for a
  message you just sent, wait for an event it caused, then flush.

Records of a session whose root the tap does not know yet (held behind a
loader, `persistence/held.rs`) keep the barrier waiting until the root
resolves. A session the tap never saw answers `Ok`: nothing of it is due.
A barrier covers one session id; a sub-agent's records are its own (flush
each id you need, e.g. the root and the sub-agent).

The errors:

| `FlushError` | meaning |
| --- | --- |
| `Degraded { root }` | the sink is failing for the session's root right now (`PersistenceDegraded`): its records are counted into a pending `Gap`, not written |
| `Lost { root }` | the root's log has a hole — a failed append, a broadcast lag or a held record dropped past the cap, tombstoned as a `Gap` — so it resumes only up to there (`resumable_prefix`); every later barrier on that root says so |
| `Timeout` | not confirmed in time: the tap is behind a slow sink (or an `append` that never returns), the seq never came, or the records wait for a root that has not started |
| `Closed` | the tap ended (the engine shut down) before confirming them |

**`append` returned is the barrier's word, not "committed".** A sink that
queues into its own writer task (the `DbSink` pattern in §3) returns `Ok`
before the row is inserted; the barrier then confirms the queue, not the
database. To confirm the database too, let your writer task track what it
committed and wait on that after the barrier.

`Engine::flush_handle()` clones the barrier (`persistence::FlushHandle`) for
a task that does not hold the engine. An embedder spawning the tap itself
uses `persistence::spawn_persistence_tap(holly, sink)`, which returns
`PersistenceTap { task, flush }`; `spawn_persistence_subscriber_with_sink`
stays, returning the task only.

## Draining on shutdown — `persistence_drain` and `shutdown_with_tap`

`Engine::shutdown` stops the executor, shuts the engine down and waits for
the tap to write what is still buffered, at most the
`EngineBuilder::persistence_drain(Duration)` (default 5 s); it returns
whether the tap finished. Past the drain the tap is detached and keeps
writing for as long as the runtime runs. A store slower than that at
shutdown sets a longer drain, or calls `Engine::shutdown_with_tap()`, which
shuts down the same way but hands back the tap's `JoinHandle` to await
under the embedder's own deadline:

```rust
let tap = engine.shutdown_with_tap().await;
if tokio::time::timeout(my_deadline, tap).await.is_err() {
    tracing::warn!("session log not fully written");
}
```
