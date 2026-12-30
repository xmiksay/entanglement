# Gates & host tools §8 — Script surface

> Part of the [gates & host tools module](../gates-and-host-tools.md) of the [architecture overview](../../architecture.md).

The `script` tool (`entanglement-runtime::script`) runs a
[Rune](https://rune-rs.github.io) script in one call, every binding call
climbing the same dispatch seam as a model call. This page covers the
language, the modules, the limits and the bindings. Continued in
[§8 — Script libraries](script-libraries.md),
[§8 — Embedder script bindings](script-bindings.md),
[§8 — Script `http` module & credentials](script-http.md),
[§8 — Script launch, trust & background runs](script-launch.md) and
[§8 — The scripting guide skill](script-guide.md).
Why Rune, and why this shape: [ADR-0260](../../adr/0260-native-sandboxed-rhai-scripting.md)
amended by [ADR-0269](../../adr/0269-rune-script-engine.md) (#1019).

### Script surface — namespaces, `http`, script libraries — [ADR-0227](../../adr/archive/0227-one-binding-path-namespaces-http-skill-libraries.md) (#819), Rune since [ADR-0269](../../adr/0269-rune-script-engine.md) (#1019)

**The dispatch seam.** `tool_runner::dispatch` splits the old
`run_and_reply` into `Dispatcher::run` (grade + execute → `Outcome::Refused`
/ `Outcome::Ran` / `None` on Stop) and `Dispatcher::dispatch` (reply to
core). A model call takes both; a script binding takes only `run` and gets
its outcome through `script::service`, so core never sees a nested
call. The ladder (`dispatch/gates.rs`): script reachability → resolve the
tool (`dispatch/resolve.rs`: the session's MCP scope overlay, lazy connect — a
script waits on it no longer than its budget, §Dispatch-time lazy connect) → `Control` bypass
(every Control-only tool but `agent`/`agent_send`, ADR-0232) →
grade + grants (an embedder's resolver runs inside the grade — `skutter`'s
`pre_tool_use` veto, [§9](hooks-and-seams.md), and its escape-root check,
[§8](host-tools.md), #968) → resolver deny → credentialed-`http` gate → run / unattended collapse / park
(`dispatch/decision.rs`; "unattended" is the mode's `question_timeout` and
no head watching the call's ancestor chain, an attended park has no
deadline — `run_limits::unattended`/`expiry`, [ADR-0247](../../adr/archive/0247-attended-sessions-wait-for-their-approver.md);
a retry of the exact call within one run never escalates, only the model's repeat or a relaunch does — [ADR-0273](../../adr/0273-read-graded-script-launch-and-model-only-repeat.md)) →
execute (`dispatch/execute.rs`: state tools,
arg validation, in-call grader, `FileChange` capture, script budget, loop
breaker).

**One run** (`script::engine`). The source runs as one function body
(Rune script mode): statements top to bottom, the value of the last
expression is the result. The VM is one future on the executor's task; a
`select!` loop serves its binding calls **one at a time** between polls
(`script::bridge`/`service`), watches the stop signal and the clock. Calls
are serialized by construction — a `std::future::join` in a script still
runs its calls one after another. Values are `!Send`, so the result is
rendered to text inside the VM future. A script is **one file**: no
`mod x;` loading (`script::source` installs a source loader that refuses
every load), no `use` of crates, no `eval`. A binding future the script
drops after its first poll (a `select` arm that lost) has queued its call;
the server skips a call nobody waits on, so it never runs. A binding's
`budget_key` is filled as the call **runs**, after its grading
(`ScriptCall::with_budget` in the dispatcher's execute step), from the
clock's remaining time then — a future awaited late cannot carry a budget
the clock has since spent, and the grading, the card and the run's
approval cache see the input as the script made it (an approved call
repeated after the clock ticked is not asked again).

**Errors are values.** Every binding is an `async` function the script
`.await`s; it resolves to `Ok(value)` or `Err(e)`, where `e` is a
`script::Error` (`script::failure`): `e.code` and `e.message`, displayed
(`${e}`) as its message. Handle it with `?` or `match`; a top-level `?` on
an `Err` ends the script with `script error: <message>`. The codes:

| `e.code` | when |
| --- | --- |
| `denied` | the mode or a rule denied the call, an unattended mode collapsed its `Ask`, or nobody answered its card in time |
| `rejected` | a human rejected its card |
| `invalid` | bad arguments (a wrong type, input the tool's schema declines), a tool this run cannot reach, a request builder misuse, a response that is not the JSON asked for |
| `timeout` | cut at the script's time budget (300 ms before it) mid-call — it may or may not have taken effect |
| `tool_error` | the tool ran and reported an error — an `http` non-2xx status among them |
| `too_large` | the arguments are past the host-copy cap (below), or the calls made and not yet awaited already hold too much input |

No `busy` code exists: calls are serialized, so none is ever busy; the
`http` tool cuts an oversized response body with a note (ADR-0268 §4)
rather than failing. A **run limit** — instruction budget,
memory, wall clock — or a `Stop`/`kill` is no `Err`: it ends the run and no
script code runs after it. There is no `try`/`catch`; `panic!` is
uncatchable. A compile error carries Rune's rendered diagnostics with
source snippets; an unknown item or function appends `Available script
functions:` and the binding reference (`script::spec::binding_hint`).

**Output** (`script::output`): a run has exactly two outcomes — success,
`=> <value as JSON>` (unit renders as `()`, a non-JSON value in Rune's
debug form, or its type name when it holds a native value the host cannot
inspect), or an error message (an uncaught `Err`, a limit, a compile
error). `print`/`println`/`dbg` output is **not** part of the result,
foreground or background (`poll`) — Rune's stdio is not installed; only an
embedder's [test run](script-check.md) captures it (#1042).

**Value walks are bounded** (`script::value`). Every host-side walk of a
script value — the result line, a binding's arguments, an `http` body,
`json`/`toml`/`yaml` `to_*` — first proves it acyclic, at most 128 levels
deep, at most 2^20 nodes and at most 64 MiB of string/bytes data (object
keys included), a shared value counted each time it appears — a 1 MiB
string in `[v, v]` nested 7 deep is 128 MiB once copied out, though it
costs the run 1 MiB; otherwise it is an `Err` (`is cyclic`, `is nested
deeper than 128 levels`, `is too large`; `too_large` from a binding),
never an unguarded recursion or an unbounded host copy.
**Host copies are bounded** (`script::bridge::Queued`): a binding copies
its arguments into host JSON when the script calls it (VM values never
leave the run's task), and every copy held by a call made but not yet
served counts against one 64 MiB cap per run — a call past it resolves
`Err(too_large)` — so a loop of un-awaited `fs::write(p, s)` futures
cannot make thousands of host copies of `s`. A native value a script
keeps (an `http` request builder, a `process::Command`) holds its words
and body as Rune-allocated script values, under the memory limit, and
copies them out only at `send()`/`output()`. Rune's own
`{:?}` formatting, `==`, ordering and hashing of a cyclic value still
recurse without bound inside the VM (upstream Rune 0.14) and abort the
process; and a cyclic value is reference-counted, so it outlives its run
(at most the memory limit's worth) unless the script breaks the cycle.

**`args`.** The call's `args` object (`#{}` when none) is bound as `args` —
a fresh copy per run (assigning to it or a field changes only the run's
copy). Functions defined in the script do not see it; pass values in. The
binding is an invisible prefix on line 1 (`let args = __script_args(); `,
no newline), so line numbers hold; column offsets on line 1 shift in error
snippets. A script body takes no `//!` inner docs (Rune's script mode
rejects an attribute on any statement, prefix or not).

### Limits

| bound | default | set by | when hit |
| --- | --- | --- | --- |
| instruction budget | 10 000 000 | `script_limits(ScriptLimits { instructions, .. })` on `ToolExecutorBuilder` or `EngineBuilder` (the engine default), or the session policy's `script_limits` ([session policy](session-policy.md)) | `script exceeded its instruction budget (N instructions)` |
| memory (heap a run's values hold at once) | 64 MiB | `script_limits(ScriptLimits { memory, .. })` | `script exceeded its memory limit (N bytes)` |
| wall clock (`timeout`) | 5 s, max 30; `background: true` 120 s, max 600 | the call's `timeout`, under an optional lower `ScriptLimits::wall_clock` ceiling | `script exceeded the Ns time limit` |
| host copy of a value (arguments, `to_string`, a body, the result) | 64 MiB of text, 2^20 nodes, 128 deep | fixed (`script::value::MAX_*`) | `Err(too_large)` / `is too large` |
| input held by calls not yet awaited | 64 MiB | fixed | `Err(too_large)` |
| source size (inline `script`, a `path` file, a script library) | 256 KiB | fixed (`script::nesting::MAX_SOURCE_BYTES`) | declined before the launch card / library left out |
| source depth (open brackets plus operators chained in one expression) | 128 | fixed (`script::nesting::MAX_DEPTH`) | declined before the launch card / lib refused |
| background kill (`poll` `kill`) | — | the model | `script error: script stopped` |

`ScriptLimits` is a plain struct (`Default` = the values above, no wall-clock ceiling);
a launch reads its session's limits, skills and libraries once, so a refresh reaches the next run, never a running one (its `mcp::` calls do read the current scope: a revoked server stops answering at once);
no Rune type is in the public API
([ADR-0269](../../adr/0269-rune-script-engine.md) §10). There are no
per-value caps (string/array/map) inside a run. The budget is Rune's
`runtime::budget`, the memory limit its `alloc::limit`, both wrapped around
the VM future.

**The source is bounded before Rune parses it** (`script::nesting`):
Rune 0.14's parser and compiler recurse on the host's stack once per
bracket and once per operator of a chain (`1 + 1 + …`, `!!…x`, `a.b.c…`,
`a[0][0]…`, `a = b = …`), and a few hundred levels overflow a 2 MiB
thread — an abort, not an error. A cheap lexical scan of every source a run
compiles (an inline `script`, a `path` file, each script library's check,
and the run's assembled source) refuses one over 256 KiB or deeper than
128 levels: the open brackets plus, per bracket, the operators its current
expression has chained (a `;`/`,` ends the chain, a `{…}` block ends a
statement unless an operator follows; a keyword leading an expression —
`if`/`while`/`match`/`in`/`select`, as in `if if if … {}{}{}` — chains a
level; literals and comments do not count).
Rune overflows between 400 and 600 such levels in a debug build.

**The clock pauses on a park** (`script::clock::RunClock`). While a nested
call's approval card waits (`Dispatcher::park` for a `Via::Script` call),
the run's clock is paused; parks nest. Network, host tools and
`time::sleep` count. A nested call's own timeout is the clock's remaining
time minus a 300 ms grace (`Via::budget`); a cut call is an `Err` whose
outcome is unknown. A tool with `Tool::script_unbounded` (one that bounds
itself, or a write a cut could leave half-done) runs past it; a binding's
`budget_key` hands such a tool the remaining whole seconds. The wall clock
is checked whenever the VM yields and before each nested call is served —
a script that keeps calling quick bindings still ends at its timeout.
**A CPU-bound loop cannot be interrupted between yields**: it holds its
tokio worker (and the timeout waits) until the instruction budget trips
(about 2 s for 10M instructions in a debug build, far less in release). An
embedder raising `instructions` far above the default lets one script stall
a worker that long.

**Stop drops the future.** A foreground run is registered with
`TaskCanceller::task`; a session `Stop` aborts it — the parked approval and
any in-flight nested call included — and the run ends with no reply of its
own (`Dispatcher::run` returning `None` mid-park ends it as stopped). A
background run's `kill` trips its `script_ops::StopSignal`, which the
driver selects on: the same immediate drop. No script code observes it.
**A dropped park still ends its card on the wire** (ADR-0240): the park's
wait (`PendingDecisions::await_timed`) holds a drop guard that takes the
card from the pending registry and emits `ApprovalResolved { Stopped }`
when the waiting future is dropped — a `kill`, an aborted run — so no card
is left with no end. A hibernate unwinds the turn's cards the same way
(`Stopped`, ADR-0232) and drops the foreground run.

**An interrupted run is answered, not re-run** (`script::interrupted`). A
hibernate or a process restart leaves the foreground `script` call
pending, and a resume re-offers it — running it from the start would
repeat every side effect it already had. The executor answers such a
re-offer with an error result instead (`script error: the script was
interrupted … not run again; side effects from before the interruption …
may already have happened`), so the log ends the call like any other and
replay matches. It knows a call was started two ways: a foreground run
dropped while its session is not live (a hibernate) is marked in process;
and on every `InMsg::Resume` (read off the inbound fan-out, biased ahead of
the outbox, before core re-offers anything) it scans the replayed records
for a pending `script` call with a nested card (`{id}:script:{tool}`)
logged after it — a restart — and ends any such card the log left without
an `ApprovalResolved` (`Stopped`). A call cut before any nested card (on
its launch card, or in an allowed call when the process died) leaves no
mark and is re-offered as any parked `ToolExec` is. A session an embedder
revives through a lazy `SessionLoader` (`UnknownSession::Resume`) replays
no `Resume` the executor sees: after a hibernate in the same process the
in-process mark still answers it, but after a restart nothing does and the
call re-runs (the restart gap; `skutter` always resumes explicitly).
One exception keeps undo whole (ADR-0212): a `script_unbounded` tool that
is no `Exec` command — a file write — runs on a task of its own once
graded (`Dispatcher::run_shielded`, the call's `ToolExec` scope carried
over), so a `Stop` or `kill` mid-write ends the script at once but the
write finishes and records its `FileChange` and backup. A command is not
shielded: its drop guard kills its process group.

### Modules

Ground truth is `script::context` (`LIBRARY_MODULES`) and the spec's
reference (`script::spec::reference`), which the tool description carries
in full.

| module | what | IO |
| --- | --- | --- |
| Rune std | the language's std, no stdio; `print`/`println` discarded | none |
| `json` | ours (`script::formats`), the `rune-modules` shape: `from_string`/`to_string`/`from_bytes`/`to_bytes`; `Err` is a message string, not `json::Error` | none |
| `toml` | ours, the same shape; no `toml::de`/`toml::ser` error types | none |
| `script` | ours: the `script::Error` type a binding's `Err` carries | none |
| `time` | `rune-modules`: `Duration`, `sleep`, `interval`, `Instant` | `sleep` counts on the clock |
| `rand`, `base64` | `rune-modules`, unrestricted | none |
| `yaml` | ours (`script::formats`): `from_string`/`to_string`, the `json`/`toml` shape, via JSON — non-string keys and tags unsupported, null ↔ `()` | none |
| `http` | ours over the `http` tool and `HttpGate` — [script `http`](script-http.md) | through the seam |
| `process` | ours: `process::Command` over the one tool declaring a `ScriptCommand` (absent when none) | through the seam |
| `mcp::<server>::<tool>` | generated per run from the session's MCP scope | through the seam |
| `<library>::<fn>` | the session's script libraries (ADR-0271) | whatever it calls |
| `<module>::<fn>` of a binding set | the session's embedder binding sets — [script bindings](script-bindings.md) (ADR-0272) | through the seam (a pure one: none) |
| `<ns>::<fn>` | an embedder's host namespaces (ADR-0249) | through the seam |
| `fs::…`, `host::…`, any other path | a registered tool's `ScriptBinding`s (`skutter`'s below) | through the seam |

`std json toml time rand base64 yaml http process mcp skill script` are the
library's own modules: no binding and no host namespace may claim one, so
`json::…` or `mcp::…` always means the library's.

### Deviations from the `rune-modules` IO APIs

The IO `rune-modules` (`fs`, `process`, `http`) are never enabled raw; what
a script finds under those names is ours, API-compatible where listed and
routed through the seam ([ADR-0269](../../adr/0269-rune-script-engine.md) §7).

| module | API kept | deviation |
| --- | --- | --- |
| all | — | every function is async (`.await`) and resolves to `Ok`/`Err`; a call is graded like the direct tool call and may park a card |
| `http` | `http::get(url)`, `Client::new()`, `.get/.post/.put/.patch/.delete/.head(url)`, `.header(k, v)`, `.body_bytes(bytes)`, `.send()`, `Response.text()`/`.json()` | a non-2xx status is an `Err` from `send` (no `status()`); `body_bytes` must be UTF-8; added `.body(text)` and `.json(value)` (sets `Content-Type: application/json` unless set); no `basic_auth`/`bearer_auth`/`version`/`fetch_mode_no_cors`/`bytes()`/`content_length()`; credentials only from `http_auth`, reserved headers refused |
| `process` | `Command::new(p)`, `c.arg(a)`/`c.args([..])` (mutate, return unit), `c.spawn()`, `c.output()`, `c.status()`, `child.wait_with_output()`, `child.wait()`, `Output { status, stdout, stderr }`, `status.code()`/`status.success()` | nothing runs until `output`/`status`/`wait*` is awaited — `spawn` only snapshots the command; it runs **once**, as the backing tool, with the words POSIX-shell-quoted into one command line, graded like the model's call on that line (a `bash(...)` rule matches it); `status.code()` is the tool's structured exit code and `stdout`/`stderr` its `ToolRun::streams` (for `skutter`'s `bash`: the two streams apart, untailed — `tail` trims only the model's text — each byte-capped, a capture warning or `[killed: …]` notice leading `stderr`), or, with no streams, the whole text as `stdout` and `""`; `success()` is exit 0 and no tool error — a command killed at its timeout (no code) is no success; a non-zero exit is still `Ok`; `c.args([..])` adds all words or none, and a non-string word poisons the command — its `output`/`status`/`wait*` are `Err(invalid)` and nothing runs; a program word with `=` is always quoted (never an env assignment); no stdio piping, `kill` or `id`; added `c.current_dir(d)`, an `Err` when the tool has no workdir key |
| `fs` (`skutter`) | `fs::read_to_string(path)` | project root only: out of the root is an `Err` with no escape-root card (use `host::read`); graded as `read` |
| `fs` (`skutter`) | `fs::write(path, contents)` (the `std::fs::write` shape `rune-modules` lacks) | resolves to `Ok(the tool's confirmation text)`, not `()`; never cut by the budget |
| `fs` (`skutter`) | — | every other `rune-modules` `fs` function is absent; the other file tools live under `host::` |

### Tool bindings (#933, #1019, `host_ns::ScriptBinding`)

The library's engine binds no file or process function of its own. A
registered tool returns `&'static [ScriptBinding]` from
`Tool::script_bindings`; each is an async function at its module path:

- `path` — `<module>::…::<fn>` of Rune identifiers, at least one module
  segment, the first not a library module;
- `params` — up to 4 `(input key, ScriptArg)` in call order (`Str`, `Int`,
  `Bool`, `StrList`, or `Map`: an object whose keys merge into the input —
  the optional parameters; a key a positional argument already set is
  refused). Rune has no overloading: one path is one parameter list;
- `json` — parse the reply into a script value (a non-JSON reply is an `Err`);
- `budget_key` — an input key set to the run's remaining whole seconds (at
  least 1) when the call is served, so a tool that bounds itself cannot
  outlive the script;
- `doc` — the line(s) the `script` spec lists under "Host bindings".

An unbindable binding (bad path, a library module, too many parameters) or
a second claim on a path (tools name-sorted, first wins) is skipped with a
`tracing` warning — neither bound nor listed. `Tool::script_command` returns
a `ScriptCommand { command_key, workdir_key, budget_key }`: the name-first
tool declaring one backs `process::Command`. A wrapping tool must forward
both (`skutter`'s `post_tool_use` wrapper does).

`skutter`'s host tools (`skutter::host::script_bindings`). Optional inputs
ride a trailing options object on a `<fn>_with` variant whose keys are the
tool's own input keys:

| path | tool | resolves to |
| --- | --- | --- |
| `fs::read_to_string(path)` | `read_raw` | the exact content (see deviations) |
| `fs::write(path, contents)` | `write` | the tool's confirmation text |
| `host::read(path)`, `host::read_with(path, #{offset, limit})` | `read` | `"{lineno}: {line}"` text; out of the root asks (escape-root) |
| `host::glob(pattern)`, `host::glob_with(pattern, #{path, exclude})` | `glob` | newline-joined paths |
| `host::grep(pattern)`, `host::grep_with(pattern, #{path, exclude, case_insensitive})` | `grep` | newline-joined lines |
| `host::glob_json(pattern)`, `host::glob_json_with(…)` | `glob_json` | `#{files, notices}` |
| `host::grep_json(pattern)`, `host::grep_json_with(…)` | `grep_json` | `#{matches: [#{path, lineno, line}], notices}` |
| `host::edit(path, old, new)`, `host::edit_with(path, old, new, #{replaceAll: true})` | `edit` | the tool's text; never cut by the budget |
| `host::bash(command)`, `host::bash_in(command, workdir)` | `bash` | the output text of `sh -c`; `timeout` = the remaining budget |
| `process::Command` | `bash` (`ScriptCommand { command_key: "command", workdir_key: Some("workdir"), budget_key: Some("timeout") }`) | `Output` |

`bash` takes no options map on purpose: its optional keys include
`background`, a detached job a script must not start, so `workdir` is
positional (`host::bash_in`). Host namespaces (`<ns>::<fn>`, ADR-0249)
cannot carry a binding: they take one argument map and dispatch to a single
backing tool.

### Namespaces and script libraries

**Namespaces** (`script::namespaces`), generated per run:
`mcp::<server>::<tool>(#{…}).await` (always one map — `#{}` for none) for
every tool of a server of the session's MCP scope connected at launch
(ADR-0188, #941) — graded and executed under the real
`mcp__<server>__<tool>` name. The launch (`script::mcp_launch`) first
connects, concurrently and within half the run's budget, the scope servers
whose `mcp::<segment>` the script's text names, following its calls into
the script libraries it calls (a library is reached by a path use of its
name; the `mcp::` scan is textual, a match in a comment only connects
early) — so a library wrapping an MCP tool works in a fresh
process. A server still unconnected has no module: the
"missing item" error for an `mcp::<segment>` path becomes a runtime error
naming `mcp_tools {"name": "<server>"}` (or `list_mcp`, for a segment no
server maps to). An embedder's host namespace is `<ns>::<fn>(#{…}).await`;
one named like a library module is skipped, and so is a function whose
`<ns>::<fn>` path a tool binding or an earlier host function already
claims (`page-edit` and `page_edit` meet at one identifier) — with a
warning, never a context that fails every script.

**Identifier mapping** (`script_ident`): non-identifier characters → `_`, a
result with no letter before its first digit (or no letter at all) gets a
`t_` prefix, a Rune keyword a `_` suffix (`match` → `match_`, `self` →
`self_`; `call`/`print` are plain names). One shared pass
(`script_ident::plan_mcp`) drives registration and the `mcp_tools`
listing, so a collision logs, skips the later
entry and lists it as `no script name (collides with <winner>)`.
`mcp_tools` renders each tool signature-first — `in a script:
mcp::…(#{…}).await`, the `mcp {…}` call line, then the schema; arguments in
examples are `script_ident::script_literal` (Rune syntax: `\u{..}` escapes,
`()` for null).

**Script libraries** (`<library>::<fn>`, #1020): named Rune source an
embedder hands the engine as data — prelude and per-session policy, how a
run reaches and compiles them, names and clashes — are their own page:
[§8 — Script libraries](script-libraries.md).

### Live nested-call reports — [ADR-0233](../../adr/archive/0233-live-only-nested-call-events-for-rhai-scripts.md) (#821, `script::activity`)

The service loop is the one place every binding of every run passes,
script-library and `mcp::` calls included. It times each `Dispatcher::run`
and reports it as a live-only `OutEvent::NestedCall`: `parent_request_id`
(the `script` call's id), a 1-based `index`, the tool, an args summary,
wall-clock `duration_ms` including any approval wait, and `is_error` for a
refusal, timeout or failed run. The first `NESTED_CALL_EVENT_CAP` (50) calls
of a run are reported one by one; later ones are only counted. When the run
ends, one `NestedCallSummary{suppressed, errors}` follows if any were held
back. The reporter emits it on drop, so a `Stop` that drops the run mid-call
still sends it, with the cut-off call counted as failed. `narrate` narrates
only a run's first report (`index == 1`).

The args summary never carries a secret:
- for `bash`, only the program's basename plus ` …`;
- for any other tool, its permission argument (a path, `{METHOD} {url}`), with
  every URL's userinfo, query and fragment cut;
- for a tool with no permission argument, the input's key names only.

It is one line of at most 80 characters, computed only for a reported call.
`http_auth` credentials never appear in a script's input, because the `http`
tool adds them at send time. The reports are never persisted or replayed (see
[protocol §live-only events](../protocol/messages.md)). The TUI folds them
into their `script` op, which shows every line while expanded and only the
latest line while collapsed, with a `· N calls` count in its header. An
export leaves them out. A resumed transcript shows the script's call and
result without them. A nested call's approval card is
`ApprovalKind::Script` with tool `<graded name> (script)` and request id
`<id>:script:<tool>`.

### Turning `script` off (#1029)

`script(false)` on `EngineBuilder`/`ToolExecutorBuilder` removes the tool
for an embedder that wants no scripting at all, with no surface or prompt
cost: `runtime_owned_specs`/`build_surface` leave the `script` spec out and
render `poll`/`list_skills` without script wording, the served
`load_skill` names no `.rn` run, `list_skills` lists no libraries or
binding sets (a session policy's own are ignored), `mcp_tools`/`list_mcp`
no script names, the `http` tool (script-only) is not registered, and
the default modes preamble (`modes_preamble_with(request_mode, false)`)
drops its script phrases — a script launch prompting in `build`,
credentialed `http` hosts and trusted-script writes asking in `auto`. A
`script` call — a replay, a re-offered interrupted call, a custom surface —
gets the unknown-tool reply, never a registered tool of the name
(`registry_specs` never advertises one either way). No run means no script
handle for `poll` and no script card. A mode rule naming `script` stays
inert, like one naming any absent tool. The script-only builder settings
(`binding_sets`, `script_libraries`, `host_namespace`, `http_gate`, an
explicit `script_limits`) contradict it: `Engine::build` refuses them with
`ConfigError::Conflicting`, a bare executor warns and ignores them.
`script_trusted` is no script-only setting: a write into a trusted folder
still always asks. A registered `load_skill` the executor does not shadow
should be built with `LoadSkillTool::script(false)` (its refs then name no
`.rn` run; `Engine::build` warns otherwise), and no guide skill is registered ([guide](script-guide.md)). An embedder that preloads skills into an
agent prompt renders them with `SkillRegistry::preload_body_for(name,
false)`; the TUI tool index takes the flag too (`discover::index_rows`).

---

Previous: [§8 — One advertised surface, error taxonomy & removed sources](one-surface.md) · Next: [§8 — Script libraries](script-libraries.md)
