# Migration notes — 0.8 → 0.9: live and flush barriers (#1028, #1046)

> Part of the [0.8 → 0.9 migration notes](../0.8-to-0.9.md) of the [embedding guide](../../../embedding.md).

## Live and flush barriers, a configurable shutdown drain (#1028, #1046)

What it is now: [embedding §3a](../../barriers.md),
[heads §persistence](../../../architecture/heads/persistence.md).

All additive except `Engine::shutdown`'s return value and a
`spawn_persistence_subscriber_with_sink` caller that wants the barrier.

| 0.8 | 0.9 |
| --- | --- |
| — (poll `Holly::is_live` in a retry loop) | core `Holly::await_live(&id, timeout) -> Result<(), LiveError>`: `Ok` once the id is live (at once, or on its `SessionStarted`), `LiveError::Refused(message)` for a refused start, `Timeout`, `Closed` |
| — (poll your store until the rows appear) | runtime `Engine::flush(&id, FlushUpTo, timeout) -> Result<(), FlushError>` and `Engine::flush_handle() -> &FlushHandle` (`persistence::{FlushUpTo, FlushError, FlushHandle}`); `FlushUpTo::Seq(n)` / `Emitted`; `FlushError::{Degraded, Lost, Timeout, Closed}` |
| `persistence::spawn_persistence_subscriber_with_sink(holly, sink) -> JoinHandle<()>` | unchanged; new `persistence::spawn_persistence_tap(holly, sink) -> PersistenceTap { task, flush }` keeps the barrier |
| `Engine::shutdown(self)` waits a fixed 5 s for the tap, returns `()` | waits `EngineBuilder::persistence_drain(Duration)` (default 5 s) and returns `bool`: whether the tap finished in time |
| — | `Engine::shutdown_with_tap(self) -> JoinHandle<()>`: shut down, then await the tap under your own deadline |
| — | `entanglement-runtime` depends on `thiserror` (already in the tree through core) |

What an embedder does:

- Replace a fixed retry loop waiting for a lazy load or a resume with
  `holly.await_live(&id, timeout)`; a `Refused` carries the engine's
  `Error` text, so the loop no longer has to fold the broadcast for it.
- Replace polling the store for a turn's rows with
  `engine.flush(&id, FlushUpTo::Seq(done_seq), timeout)`, or `Emitted`
  after a close. The barrier confirms that `RecordSink::append` returned
  `Ok`: a sink queueing into its own writer task (the `DbSink` pattern)
  still confirms its inserts itself.
- A DB-backed sink that worked around the 5 s drain with its own wait after
  `shutdown` sets `.persistence_drain(..)` on the builder, or awaits
  `shutdown_with_tap()`'s handle under its deadline. `engine.shutdown().await;`
  still compiles: the new `bool` may be ignored.
