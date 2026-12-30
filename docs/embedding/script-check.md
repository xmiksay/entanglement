# §4b — Script check & test run

> Part of the [embedding guide](../embedding.md).

Scripts and [script libraries](script-bindings.md) your users write — a
library kept on a wiki page, a script in an editor — should show their
errors where they are written, on save, not in a chat when the model first
calls them. Two embedder-side calls do that (#1042). Both are trusted
calls on the built `Engine`, never wire frames, and the model sees neither.

## Check: compile without running

```rust
use entanglement_runtime::script::{Severity, SourceKind};

let found = engine
    .check_script(&session, source, SourceKind::Library("pages".into()))
    .await?;
for d in found {
    // d.severity: Error | Warning; d.span: 1-based line/column + byte range
    let at = d.span.map(|s| format!("{}:{}", s.line, s.column)).unwrap_or_default();
    println!("{at} {:?}: {}", d.severity, d.message);
}
```

`check_script(session, source, kind)` compiles `source` against exactly
what a `script` call launched now in `session` would bind: the tool
bindings and host namespaces, the session's embedder binding sets, its MCP
scope, its script libraries (prelude + policy), `http`/`process` when a
tool backs them, and the built-in modules. Empty means it compiles.

- **`SourceKind::Script`** — a script as the tool runs it (`args` bound).
- **`SourceKind::Library(name)`** — a library under that name: the name
  rule, the fn-only rule (the offending item is the span), then its body
  compiled as a run that calls it would — replacing a same-named library
  of the session's, beside the libraries it calls. A name a binding owns is
  a `Warning` (the library is left out of every run).
- **Any session id works.** A live one reads its policy snapshot as it
  stands — a check never re-resolves one a `refresh` marked stale, never
  stores one and never emits `PolicyChanged`; one that is not live gets the
  policy a fresh session of that id would, thrown away after (your
  `SessionPolicyResolver` sees it — a tenant-prefixed id gets the tenant's
  libraries).
- **MCP:** like a launch, the check first connects the session's servers
  the source names (`mcp::<server>::…`), within half a default run's time;
  one it cannot reach is an error with the reason.

What a compile cannot see: a method call (`x.nope()`) resolves only at run
time, and Rune stops at a compile's **first** error — fix it and check
again. `Err` only when the `script` tool is off (`script(false)`) or the
engine is shut down.

### Without an engine: `script::check`

```rust
use entanglement_runtime::script::{check, ScriptCheckConfig, SourceKind};

let config = ScriptCheckConfig {
    functions: vec!["kb::search".into(), "mcp::gh::search_issues".into()],
    libraries: prelude.get().to_vec(),
    http: true,
    process: false,
};
let found = check(source, &SourceKind::Script, &config);
```

The pure variant compiles against a plain description instead of a
session: every other function a run binds by its full path (only the path
is checked, not its arguments), the libraries, and whether `http` and
`process` exist. Libraries resolve as a launch's do: a later one of a name
replaces an earlier one. A configured library that is refused, or whose
name a configured function owns, is a `Warning`.

## Test run: run it, read its prints

```rust
use entanglement_runtime::script::ScriptTest;

let ran = engine
    .test_script(&session, ScriptTest {
        source: r#"println!("n={}", args.n); pages::count(args.n).await"#.into(),
        args: serde_json::json!({"n": 3}).as_object().unwrap().clone(),
        timeout: None,
    })
    .await?;
match ran.outcome {
    Ok(value) => show(value),                    // the script's value as JSON
    Err(f) => show_error(&f.code, &f.message),   // compile | runtime | limit | timeout | error | denied | …
}
show_output(&ran.output, ran.output_truncated); // print/println/dbg, ≤ 64 KiB
```

`test_script(session, test)` runs a script against `session`'s
configuration — the same bindings, libraries, limits (`timeout` is the
tool's: 5 s default, 1–30 s, under the session's `wall_clock`) — and
returns its outcome plus everything it printed. A model's run discards
`print`/`dbg`; a test run is the one place they go.

**A test run is read-only, and not a bypass.** A binding call graded as a
write or an exec (its `CallGrading` capabilities, else the tool's) is
refused `denied` — "a test run is read-only" — whatever the mode, before
your resolver is asked; `http` and `process` are `exec`, so they never run
either. A read climbs the dispatch seam and is graded like any call of the
session, by your resolver and the session's mode, and runs only on
`Allow`:

| | `script` call | test run |
| --- | --- | --- |
| launch | graded (trusted folder, card) | not graded — you asked |
| write / exec call | graded, runs when cleared | refused, code `denied`, never graded or run |
| read graded `Ask` | approval card | refused, code `denied` (no card, no grant, no denial counted) |
| `NestedCall` events | live | none |
| result | the model's `ToolResult` | returned to you only |

So nothing a test run does changes the host or needs a record in the
session's log (no `FileChange`, no backup) — a `denied` outcome names the
call that was refused. A session id that is not live has no mode to grade
under: every graded call there is refused `denied` (fail closed, whatever
your resolver), while pure embedder bindings still run. The session's
policy snapshot is used as it stands, never re-resolved.

**Cancellation.** Dropping the `test_script` future aborts the run (the
script and any call in flight); so does the engine's shutdown, and — for a
live session — its `Stop`, end, hibernation or compaction. A cancelled run
answers `Err`.

Codes: `compile`, `runtime`, `limit` (instruction budget or memory),
`timeout` (wall clock), `error` (the script returned its own `Err`), or a
binding error it returned — `denied`, `rejected`, `invalid`, `timeout`,
`tool_error`, `too_large`. `ScriptTestRun`, `ScriptFailure` and
`Diagnostic` are serde types; no Rune type is in either API.
