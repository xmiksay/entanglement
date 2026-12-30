---
name: script
description: >-
  Long-form guide to the `script` tool (Rune): worked examples plus the detail
  behind the signature list the tool spec already carries — permission
  grading, escape-root gating, running a `.rn` file by `path` with `args`, the
  `fs`/`host`/`process`/`http` modules, the `mcp::` namespace, script libraries,
  chaining calls, background runs, output and limits. Load it when a script
  needs more than the signatures.
---

# `script` guide

The tool spec itself carries the full signature list — this is the detail behind
it, plus worked examples.

Scripts are Rune (https://rune-rs.github.io): Rust-like syntax (`fn`, `let`,
`match`, `for`, closures, template strings `` `x=${x}` ``, objects `#{a: 1}`,
vectors `[1, 2]`) but dynamically typed. A script is **one file**: no `mod`
files, no `use` of crates, no eval. The value of the last expression is the
result.

Every binding is **async** — call it with `.await` — and resolves to
`Ok(value)` or `Err(e)`: handle it with `?` (a top-level `?` on an `Err`
ends the script with that error) or `match`. `e.code` is one of `denied`,
`rejected` (a human said no), `invalid` (bad arguments), `timeout` (cut at
the script's budget), `tool_error`, `too_large` (arguments over 64 MiB of
text, or too many un-awaited calls holding big arguments — await calls as
you make them); `e.message` (or `${e}`) says why. There
is no try/catch. Running out of instructions, memory or time ends the
script — no `match` catches that. Calls run one at a time.

## `script` or `path`, and `args`

Pass exactly one of `script` (inline source) or `path` (a `.rn` file —
project-relative or absolute). With `path` the runtime reads and runs the
file; you never need to read it first. Launching a script is
permission-checked like any other tool call, on its `path` (an inline
script only by a plain `script` rule): denied, it fails with an error you can
read; allowed, it runs and each call inside it is checked as if you made it
directly; otherwise the user sees it once and runs it whole, has each
command asked as it comes, or rejects it. A script in a folder the user
trusts (their `script.trusted` config) runs **without asking**, every call in
it allowed except what the user's rules explicitly deny. Writing or editing
a `.rn` file inside a trusted folder, or a skill's `SKILL.md`/`lib.rn`,
always asks the user first.

`args` (an object) is available in the script as `args`, for both kinds —
`#{}` when you pass none. Each run gets its own copy; pass values into your
own functions explicitly — a function body cannot see `args`:

```json
{"path": "scripts/report.rn", "args": {"days": 7}}
```

```rune
// scripts/report.rn
fn since(days) { `--since=${days}.days` }
let c = process::Command::new("git");
c.args(["log", since(args.days), "--oneline"]);
c.output().await?.stdout
```

`process::Command` quotes each argument for you. `host::bash(command)` runs
its string through `sh -c`: never splice free text from `args` into it
unvalidated — a quote in the value breaks out and runs as shell.

A skill's own scripts run the same way: `load_skill` prints the skill's
`skill_dir` and lists its files, so `{"path": "<skill_dir>/check.rn"}`.

## Host I/O bindings

Each binding call goes through **the same dispatch path as the equivalent tool
call** (the session's permission mode, the config ceiling, grants, the
escape-root gate for an out-of-project path, argument validation, `FileChange`
events) and resolves to that tool's text output. A refusal (denied, rejected)
is an `Err`. An approval covers a repeat of the exact same call in the same
run; any other target asks again.

- `fs::read_to_string(path)` — exact file content (as `rune-modules`' `fs`);
  use this before `json::from_string`/`yaml::from_string`. Graded as `read`.
  Project root only: a path outside it is an `Err`, use `host::read` there.
- `fs::write(path, contents)` — replace the whole file.
- `host::read(path)`, `host::read_with(path, #{offset, limit})` —
  `"{lineno}: {line}"` text, **not** parseable as JSON/YAML; a path outside
  the project root asks first.
- `host::glob(pattern)`, `host::glob_with(pattern, #{path, exclude})`
- `host::grep(pattern)`, `host::grep_with(pattern, #{path, exclude, case_insensitive})`
- `host::glob_json(pattern)` / `host::glob_json_with(...)` — the same walk as
  `glob`, but structured: `#{files: […], notices: […]}` (path strings +
  diagnostics) instead of newline-joined text. Prefer it whenever the script
  consumes the result rather than echoing it.
- `host::grep_json(pattern)` / `host::grep_json_with(...)` — the same scan as
  `grep`, structured: `#{matches: […], notices: […]}` where each match is
  `#{path, lineno, line}`.
- `host::edit(path, old, new)`, `host::edit_with(path, old, new, #{replaceAll: true})`
- `host::bash(command)`, `host::bash_in(command, workdir)` — `sh -c`.
- `process::Command::new(program)` with `.arg(a)`, `.args([..])`,
  `.current_dir(dir)`, then `.output().await` → `Output` with `.stdout`,
  `.stderr` (each whole, byte-capped), `.status.code()`,
  `.status.success()` (false when killed at its timeout). It runs once
  as a `bash` call on the quoted command line; a non-zero exit is still `Ok`.

`workdir`/`current_dir` is what a workdir-scoped permission rule
(`tool{pattern}`) matches, and also feeds the escape-root gate. Command
timeouts are clamped to the script's own remaining wall-clock budget; every
other nested call except `fs::write`/`host::edit*` is cut off shortly before
the script's budget runs out — the cut is an `Err`, and its outcome (did it
take effect?) is unknown.

## `http`

`http::get(url).await?` or
`http::Client::new().post(url).header("Accept", "application/json").json(#{q: 1}).send().await?`
resolves to a response whose `.text().await` / `.json().await` read the body;
a non-2xx status is an `Err` (the message carries the status and body).
`GET`/`HEAD` are graded as reads, other methods as writes.
Methods: get, head, post, put, patch, delete. Private and loopback addresses
are refused, like `web_fetch`.

Graded as `http` with the argument `"{METHOD} {url}"`, so a rule can allow
reads only: `http(GET https://api.github.com/*)`. Every redirect hop is graded
the same way and stops the request if it would need approval.

Credentials are never the script's business: the user maps hosts to headers
or cookies in their own config (`http_auth:`), and the runtime adds them at
send time over https — never visible to the script or in the environment of
a process it starts, never sent to another host on a redirect. Setting
`Authorization`/`Cookie`/`Host`/`X-Forwarded-Host` yourself, or putting
`user@` in the URL, is refused. The first authenticated call to a host in a
session always asks the user (the card says `authenticated for <host>`).

## Namespaces: `mcp::<server>::<tool>` and script libraries

Every MCP tool the session can see is callable as
`mcp::<server>::<tool>(#{arg: value}).await` (`#{}` with no arguments), graded
as the `mcp__<server>__<tool>` tool it is; it resolves to the text result
(`json::from_string` it if JSON). Names are mapped to identifiers: other
characters become `_`, a name starting with a digit gets a `t_` prefix
(`2fa` → `t_2fa`), a keyword a `_` suffix (`match` → `match_`) — `mcp_tools`
shows each tool's script name. A server's `mcp::` functions exist only once it
is connected: a script's launch connects the servers its text (and each
library it calls) names, and `mcp_tools {"name": "<server>"}`
or an `mcp(...)` call connects one too. A server the launch could not connect
has no module — the script's error says so and names the `mcp_tools` call
that connects it (or says why it cannot).

A **script library** is named Rune code the session gets: its `pub fn`s are
called under the library's name, `<library>::<fn>(...)` (`.await` an
`async fn`), so two libraries' same-named functions never meet. `list_skills`
lists the session's libraries with each function's signature and the `///`
doc comment written above it. A skill that ships a `lib.rn` next to its
`SKILL.md` supplies the library named after the skill — lowercased, other
characters as `_` (`git-tools` → `git_tools::changed(rev)`). A library holds
only functions (it calls its own bare or as `self::f()`) and can call every
binding, namespace and other library above; only those calls are graded, never the library function itself. A
library that does not compile in a run is left out of it alone — a script
calling it gets the compile error. The 0.8 `skill::<skill>::<fn>` namespace
is gone.

A nested `script`, the `mcp` envelope and the session tools (`agent`,
`agent_send`, `poll`, `ask_user`, `propose_plan`, `request_mode`,
`update_tasks`, `list_*`, `load_skill`, `mcp_tools`) cannot be called from a
script.

## Chain calls in one script

The point of a script is to do several calls in **one** round: pass one
call's result straight into the next instead of returning it to yourself.

```rune
// search, then read the best hit — one tool call, not two rounds
let hits = json::from_string(mcp::docs::search(#{query: "retry policy"}).await?)?;
let page = mcp::docs::read(#{id: hits[0].id}).await?;
page
```

```rune
// find the files, then edit each
for f in host::glob_json("src/**/*.rs").await?.files {
    if fs::read_to_string(f).await?.contains("old_name(") {
        host::edit_with(f, "old_name(", "new_name(", #{replaceAll: true}).await?;
    }
}
"renamed"
```

## Pure modules

No IO, no permission check: Rune's std, `json::from_string`/`to_string`,
`toml::from_string`/`to_string`, `yaml::from_string`/`to_string`, `time`
(`Duration`, `sleep`), `rand`, `base64`. `from_string` is an `Err` on invalid
input (usable as a validator). JSON/YAML `null` becomes `()`. `to_string`
refuses a value that contains itself or nests deeper than 128 levels.

## Output and limits

The last expression's value is returned (as JSON), or the error. Nothing
else: `print`/`println` output is not part of the result — return what you
want to see. Bounded by an instruction budget, a memory limit and a
wall-clock timeout (`timeout` argument, default 5s, max 30s) — time parked on
an approval card does not count. A source (inline or file) is at most 256 KiB
and nested at most 128 levels — each open bracket, and each operator chained
in one expression (`a + b + …`, `x.f().g()…`), is a level: split a long chain
into `let` steps. An `http` `GET`/`HEAD` takes no body. A script cut off by a
hibernate or restart is not run again on resume: its result is an error
saying so — check what it already did before re-running it.

## Background scripts

`background: true` returns an `x-` handle immediately instead of the result;
join with `poll`, which, once the script finishes, carries its final
`=> value` (or error) line. A background script
gets a longer budget (`timeout` default 120s, max 600s). `poll kill=true`
stops it at once. Bindings grade exactly as in a blocking run — an
`Ask`-graded binding still prompts for approval mid-run. Use `background` for
long multi-step scripts; prefer the default blocking form for anything that
fits the 30s cap — it returns the result in one round-trip.

## Worked example

```rune
// `host::glob` returns newline-joined text; `host::glob_json(...).files` is
// a vector of path strings.
let out = [];
for f in host::glob_json("*.rs").await?.files {
    if f.contains("test") {
        out.push(f);
    }
}
out
```
