# 0269. The script tool runs Rune: async bindings, a paused clock, a budget sandbox
- Status: Proposed — Amended by ADR-0271, ADR-0272, ADR-0273
- Date: 2026-12-30

Amends [ADR-0260](0260-native-sandboxed-rhai-scripting.md) (the native
sandboxed script tool — every section but the dispatch seam, which stays) and
supersedes [ADR-0268](0268-http-gate-hop-check-and-body-cap.md) §5 (the run's
string cap follows `HttpGate::longest_result()`) and the clause of §4 that
makes `DEFAULT_HTTP_MAX_BYTES` the script string cap (#1019, epic #1018).

## Context

The script tool ran Rhai: a synchronous engine on a blocking thread, its
binding calls carried back to the executor by a channel bridge. That shape
cost us three things. A nested call that parked on an approval card held a
blocking thread and kept the run's wall clock ticking, so a human slower than
the timeout killed a script that was waiting for them. `Stop` could only be
honoured at the engine's next interrupt check. And the sandbox was a set of
per-value caps (string, array, map sizes) whose string cap had to be coupled
to the `http` body cap (ADR-0268 §5), so a larger body cap raised the memory
every string of a run could hold.

The tool's name, its file extension, its config key, its rule name and its
wire card kind all said `rhai`, so the language leaked into every layer that
only cares that "a script" is running.

## Decision

1. **Rune replaces Rhai.** Rune (0.14) is Rust-like, dynamic, async-native
   and embeddable with an instruction budget and an allocation limit; its
   MSRV matches ours. Rhai leaves the workspace — no coexistence, no shim
   (precedent #920). Changing the language again is a breaking change.
2. **Neutral naming.** The tool is `script`; script files are `*.rn`, a
   skill library `lib.rn`, the trusted-folder key `script.trusted`, the
   permission rule `script(path)`, the wire card kind
   `ApprovalKind::Script` (`"script"`). Nothing in the public API is named
   after the language (`script_ident`, `script_trust`, `script_spec`,
   `SCRIPT_TOOL`). Every old name is a plain parse error or an unknown
   variant — a `rhai` permission rule included, since a `deny: [rhai]`
   that silently stopped denying would loosen authority.
3. **Async bindings, one call in flight.** Every binding is an async
   function the script `.await`s and resolves to `Ok(value)` / `Err(e)`,
   `e` a `script::Error` with a structured `e.code` — `denied`,
   `rejected`, `invalid`, `timeout`, `tool_error`, `too_large` — and
   `e.message`. A run
   limit (instruction budget, memory, wall clock) and `Stop` are not such
   values: they end the run, uncatchable. The VM is one future on
   the executor's task; its binding calls are served one at a time between
   polls, so they are serialized by construction (a `join` in a script still
   runs its calls one after another; concurrency is its own issue). The
   blocking-thread bridge is gone.
4. **A park pauses the clock.** While a nested call waits on an approval
   card the run's wall-clock `timeout` is paused; network, host tools and
   `time::sleep` count. Attended/unattended rules are unchanged
   ([ADR-0247](archive/0247-attended-sessions-wait-for-their-approver.md)):
   an unattended park still expires per the mode's `question_timeout`.
5. **`Stop` drops the future.** A `Stop` — or a background run's `kill` —
   drops the run, including a parked approval and an in-flight nested call.
   No script code can observe or catch it. Background kill is no longer
   cooperative (amends [ADR-0185](archive/0185-rhai-joins-background-and-poll.md)).
   A parked card the drop takes still ends on the wire
   (`ApprovalResolved { Stopped }`,
   [ADR-0240](archive/0240-approval-resolved-event.md)): the park's wait
   holds a drop guard.
   The one exception keeps undo whole
   ([ADR-0212](archive/0212-undo-rewind-via-per-write-file-backups.md)): a
   graded file write (`Tool::script_unbounded`, not `Exec`) runs on its own
   task, so the run ends at once but the write finishes and records.
   A hibernate or a process restart is no `Stop`: the turn stays parked on
   the `script` call, and re-running it on resume would repeat its side
   effects, so the executor answers that re-offer with an error result
   instead — a run it saw dropped by a hibernate, or one the replayed log
   shows started (a nested card logged after the call). Its card ends
   `Stopped`. No wire change: the answer is an ordinary `ToolResult`.
6. **The sandbox is a budget and a memory limit per run.** An instruction
   budget (default 10M) and a heap limit (default 64 MiB), both set by the
   embedder (`script_limits(ScriptLimits { instructions, memory })` on the
   executor or engine builder). The per-value caps are gone. What the
   limit cannot see is bounded on its own: a host copy of a script value
   (a binding's arguments, a `to_string`, a body, the result) holds at most
   64 MiB of text — a shared value counted each time it is reached — and
   the copies held by calls not yet awaited share one 64 MiB cap
   (`too_large`); a source (inline, a file, a `lib.rn`) is at most 256 KiB
   and 128 levels deep (brackets plus chained operators), checked before
   Rune's recursive parser sees it, since an overflow there aborts the
   process.
7. **The library modules.** Rune's std (no stdio — `print`/`println`
   output is discarded), the IO-free `rune-modules` without restriction
   (`time`, `rand`, `base64`) and our own `json`, `toml` and `yaml` in the
   `rune-modules` shape — ours because every host-side walk of a script
   value must refuse a cyclic or over-deep value rather than overflow the
   host's stack, and `rune-modules`' serializers do not. The IO `rune-modules` (`fs`, `process`, `http`) are never enabled
   raw: the runtime ships an API-compatible `http` module over `HttpGate`
   and a `process::Command` over the one tool that declares a
   `ScriptCommand`; a head binds `fs::…` (and anything else) through
   `ScriptBinding` module paths. Every call of every one of them climbs the
   dispatch seam — grading, cards, containment, undo. Every deviation from
   the `rune-modules` API is documented with the script surface.
8. **Bindings declare a module path.** `ScriptBinding { path, params, json,
   budget_key, doc }` binds a tool at `<module>::…::<fn>`; `Tool::script_bindings`
   returns several. The flat global functions (`read(path)`, `write(…)`,
   `bash(cmd)`, `http(…)`) are removed: one name per function, in a module.
9. **The `http` body cap stands alone.** `DEFAULT_HTTP_MAX_BYTES` (256 KiB)
   is the `http` tool's default body cap and nothing else;
   `HttpGate::longest_result()` is removed, since no string cap follows it.
   A larger cap is bounded by the run's memory limit like any other value.
10. **Rune stays an implementation detail.** No Rune type and no `rune`
    re-export appears in `entanglement-runtime`'s or `entanglement-core`'s
    public API; embedder-facing items (binding paths, limits, errors) are
    our own language-neutral types, so a Rune upgrade never breaks our
    semver.
11. **A run has two outcomes.** Success is the script's value,
    serialized; failure is one message (an uncaught `Err`, a limit, a
    compile error). What a script prints is in neither, foreground or
    background (`poll`); a print channel is separate work (#1042).
12. **`http` grades by method.** A `GET`/`HEAD` call is graded as a read,
    any other method as a write (`Tool::call_grading`), so a read-only mode
    lets a script fetch and not post — and a `GET`/`HEAD` carries no body
    (`invalid`). That bounds, not closes, what leaves under a read's grade:
    a `GET` still sends its URL — query string included — and its headers,
    so a script allowed to read can carry data out in them.
13. **0.8 logs naming `rhai` are not resumable.** There is no serde alias
    for the `rhai` tool or `ApprovalKind::Rhai`: a 0.8 session log holding
    either cannot be resumed in 0.9. The migration note says so.

## Consequences

- A script waiting on a human no longer races the clock; a slow approver
  never kills it.
- `Stop` drops a run parked on a nested call or a sleep at once, even
  mid-call; a tool that must not be cut keeps opting out of the
  remaining-time clamp (`Tool::script_unbounded`), and a file write among
  them outlives the dropped run instead of being cut.
- A CPU-bound loop of VM instructions cannot be interrupted between
  yields: it runs on the executor's worker until the instruction budget
  trips (about 2 s for 10M instructions in a debug build, far less in
  release). For such a loop the budget, not the wall clock, is what ends it.
- Accepted limitations, each tracked by its own issue:
  - A loop driven inside a native iterator (`iter().map(…)`, a range's
    `for_each`, …) runs in host code the budget, `Stop` and the timeout do
    not see until it returns (#1049).
  - Closure recursion has no call-depth cap: deep enough, it overflows the
    host's stack before the budget trips (#1050).
  - `Debug`, equality, ordering and hashing of a cyclic value recurse in
    Rune itself and can abort the host process — an upstream fix (#1051).
  - A run interrupted by a restart before its first card is re-run on
    resume, as is a lazy MCP loader's launch (#1052).
  - Memory outside the Rune allocation limit — cyclic values, the host-side
    result strings of nested calls — is bounded only by the other caps
    (#1053).
  - Performance and robustness cleanups left from the swap (#1054).
- Scripts written for 0.8 must be ported (`.await`, `?`/`match` instead of
  `try`/`catch`, module paths instead of flat functions); there is no
  compatibility layer.
- A doc comment on a statement (not an item) is a Rune compile error; the
  old guarantee that a stray doc comment never breaks a script is gone.

## Alternatives considered

- **Keep Rhai and add async around it.** Rejected: the engine is sync, so a
  park still holds a thread and a `Stop` still waits for an interrupt check.
- **Python or JavaScript** (embedded). Rejected for the reasons in
  ADR-0260: no native sandbox, a large runtime, calls that bypass the
  permission model.
- **Enable the raw `rune-modules` `fs`/`process`/`http`.** Rejected: they
  touch the host directly and would bypass grading, cards, containment and
  undo — the one property ADR-0260 §2 guarantees.
- **A serde alias for `rhai`.** Rejected by the maintainer: resuming a 0.8
  log would replay Rhai source into a Rune engine, which cannot run it.
- **Concurrent nested calls.** Deferred: serialized calls keep card order
  and grading deterministic; `join` support is its own issue.
