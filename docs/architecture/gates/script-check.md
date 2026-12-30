# Gates & host tools §8 — Script check & test run (#1042)

> Part of the [gates & host tools module](../gates-and-host-tools.md) of the [architecture overview](../../architecture.md).

Two embedder-side calls on the built `Engine` let a head show a script's
or a [library](script-libraries.md)'s errors where they are written
(`engine/scripts.rs`); the embedding guide is
[§4b](../../embedding/script-check.md). Neither is a wire frame, and the
model sees neither.

### How they reach a session's configuration

The engine handle sends a `Probe` (`tool_runner/probe.rs`) on a channel
the executor loop serves beside its outbox and resume arms
(`tool_runner/lifecycle.rs`). The loop builds the very launch a `script`
call in that session would get (`ladder::graded::launch` — dispatcher with
the ancestor chain only the loop holds, claims, the session's binding sets
laid over the registry snapshot, its libraries, limits, workdir) and runs
the probe on its own task. With `script(false)` both answer `Err`.

The loop reads queued outbox events before a probe (a `SetMode` folded
ahead of a test run applies to it). A probe is neither a round nor a call
of the session (ADR-0270): the launch is built from **one** read of its
policy, `SessionPolicies::peek` (`session_policy/store/peek.rs`) — a live
session's stored snapshot as is, even when marked stale, else a throwaway
resolution — that nothing stores and no `PolicyChanged` announces. The
dispatcher is pinned to that snapshot (`Dispatcher::pinned`), so the MCP
scope a launch connects, lists and calls is that one too.

Probe tasks live in `ProbeTasks` (`ladder/probe.rs`), a `JoinSet` owned by
the loop: the loop's end (shutdown) aborts them all. Each also races its
reply's `closed()` — dropping the engine handle's future drops the run. A
test run against a live session is registered with the `Stop` canceller
and cancelled on its `SessionEnded`/`SessionHibernated` (a compaction
retires the predecessor with one).

### Check (`script::check`, `script/check.rs`)

Compiles without running: the run's context (`script/context.rs`) over a
bridge nobody serves, then the run's own compile (`script/source.rs`) —
the script prefixed with `args` and the libraries it reaches spliced in as
`mod`s — so a check fails exactly where a launch would. Like a launch, it
first connects the MCP servers the source names, within half a default
run's time. A fatal diagnostic inside the source becomes a `Diagnostic`
with its span mapped back to the source's own bytes (1-based line,
character column); a left-out library is a `Warning`. A library source is
checked by name (`check_name`), by the fn-only rule (`parse::parse_at`,
the offending item's span) and then compiled as the first `mod` beside
what it reaches (`source::compile_library`). Rune stops at a compile's
first error, and a method resolves only at run time. The pure
`script::check(source, kind, &ScriptCheckConfig)` builds the same base
context with a stub function at each configured path.

### Test run (`script/test_run.rs`)

The same run as a model's foreground script (`script/engine.rs`), with
`Posture::Test` and a print capture:

- **Read-only.** Before grading (`Dispatcher::test_refusal`, `gates.rs`)
  a call is refused `denied` when its session is not live (checked
  explicitly — the folded mode map keeps a closed id's last mode, so the
  grade alone would not fail closed) or when its graded capabilities
  (`CallGrading`, else the tool's) are empty or include `write`/`exec` —
  "a test run is read-only", whatever the mode; the resolver is never
  asked. Opt-in writes are a possible later feature (#1076).
- **Graded, not bypassed.** A read climbs the dispatch seam
  (`Dispatcher::run`); after the grade and the mode deny it runs only on
  `Allow` — anything that would ask is refused `denied`: no card is
  parked, no grant recorded, no repeat-denial counted. Run all/trusted
  never apply; the launch itself is not graded (the embedder asked).
- **No trace in the session.** Nothing it runs writes, so no `FileChange`
  or per-write backup arises; no `NestedCall` is reported (`NestedCalls`
  without a `Holly`), and no `ToolResult` is owed — the outcome goes back
  on the probe's reply only. Nothing is persisted.
- **Prints captured.** `std::io`'s `print`/`println`/`dbg` write into a
  64 KiB buffer (`context::Printed`) instead of discarding; `dbg` renders a
  value as JSON where it can, through the same bounded walk as the result
  line.
- **Outcome as data.** `Ok` is the value as JSON (a value with no JSON
  form: its debug text); `Err` carries a code — `compile`, `runtime`,
  `limit`, `timeout`, `error`, or a returned binding error's own.

A test run in flight is aborted by dropping its future, the executor's
shutdown, and — for a live session — its `Stop`, end, hibernation or
compaction.
