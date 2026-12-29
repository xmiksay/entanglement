# Gates & host tools §8 — Script surface

> Part of the [gates & host tools module](../gates-and-host-tools.md) of the [architecture overview](../../architecture.md).

### Script surface — namespaces, `http()`, skill libraries — [ADR-0227](../../adr/archive/0227-one-binding-path-namespaces-http-skill-libraries.md) (#819)

**The dispatch seam.** `tool_runner::dispatch` splits the old
`run_and_reply` into `Dispatcher::run` (grade + execute → `Outcome::Refused`
/ `Outcome::Ran` / `None` on Stop) and `Dispatcher::dispatch` (reply to
core). A model call takes both; a script binding takes only `run` and gets
its outcome over the bridge (`script::service`), so core never sees a nested
call. The ladder (`dispatch/gates.rs`): script reachability → resolve the
tool (`dispatch/resolve.rs`: the session's MCP scope overlay, lazy connect — a
script waits on it no longer than its budget, §Dispatch-time lazy connect) → `Control` bypass
(every Control-only tool but `agent`/`agent_send`, ADR-0232) →
grade + grants (an embedder's resolver runs inside the grade — `skutter`'s
`pre_tool_use` veto, [§9](hooks-and-seams.md), and its escape-root check,
[§8](host-tools.md), #968) → resolver deny → credentialed-`http` gate → run / unattended collapse / park
(`dispatch/decision.rs`; "unattended" is the mode's `question_timeout` and
no head watching the call's ancestor chain, and an attended park has no
deadline — `run_limits::unattended`/`expiry`,
[ADR-0247](../../adr/archive/0247-attended-sessions-wait-for-their-approver.md)) →
execute (`dispatch/execute.rs`: state tools,
arg validation, in-call grader, `FileChange` capture, script budget, loop
breaker).

**Live nested-call reports** ([ADR-0233](../../adr/archive/0233-live-only-nested-call-events-for-rhai-scripts.md), #821,
`script::activity`). The bridge's service loop is the one place every binding
of every run passes, skill-library and `mcp::` calls included. It times each
`Dispatcher::run` and reports it as a live-only `OutEvent::NestedCall`:
`parent_request_id` (the `rhai` call's id), a 1-based `index`, the tool, an
args summary, wall-clock `duration_ms` including any approval wait, and
`is_error` for a refusal, timeout or failed run. The first
`NESTED_CALL_EVENT_CAP` (50) calls of a run are reported one by one; later
ones are only counted. When the run ends, one
`NestedCallSummary{suppressed, errors}` follows if any were held back. The
reporter emits it on drop, so a `Stop` that aborts the bridge task mid-call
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
[protocol §live-only events](../protocol/messages.md)). The TUI folds them into their
`rhai` op, which shows every line while expanded and only the latest line
while collapsed, with a `· N calls` count in its header. An export leaves them
out. A
resumed transcript shows the script's call and result without them.

**Namespaces** (`script::namespaces`), generated per run:
`mcp::<server>::<tool>(#{…})` for every tool of a server of the session's
MCP scope connected at launch (ADR-0188, #941) — graded and executed under
the real `mcp__<server>__<tool>` name. The launch (`script::mcp_launch`)
first connects, concurrently and within half the run's budget, the scope
servers whose `mcp::<segment>` the script's text names, following its
`skill::<skill>` calls into those skills' `lib.rhai` (a text scan; a match in
a comment only connects early) — so a skill library wrapping an MCP tool
works in a fresh process. A server still unconnected has no module: the
script's "module/function not found" error for an `mcp::<segment>` path
becomes a runtime error naming `mcp_tools {"name": "<server>"}` (or
`list_mcp`, for a segment no server maps to). `skill::<skill>::<fn>(…)` for every
skill's `lib.rhai` — every skill is model-visible, there is no hidden-skill
filter ([ADR-0229](../../adr/archive/0229-every-skill-is-model-visible-user-only-removed.md)). Identifier mapping (`rhai_ident`): non-identifier
characters → `_`, a result with no letter before its first digit (or no
letter at all) gets a `t_` prefix, a Rhai keyword/reserved word a `_` suffix
— validity per Rhai's own `is_valid_identifier`/`is_valid_function_name`; one
shared pass (`rhai_ident::plan_mcp`/`plan_skills`) drives registration and
the `mcp_tools`/`load_skill` listings, so a collision logs, skips the later
entry and lists it as `no rhai name (collides with <winner>)`.
`mcp_tools` renders each tool signature-first — `in rhai: mcp::…(#{…})`, the
`mcp {…}` call line, then the schema.

**Tool bindings** (#933, `host_ns::ScriptBinding`). The library's engine binds
no file or process function of its own. A registered tool whose
`Tool::script_binding` returns a `ScriptBinding` is a plain function under
its own name: one overload per parameter list, each positional argument
marshalled under its input key (`Str`/`Int`/`Bool`/`StrList`), a `json`
reply parsed into a Rhai value (a non-JSON reply throws), and an optional
`budget_key` set to the run's remaining whole seconds — the engine's
interrupt cannot reach a call in flight, so a tool that bounds itself gets
the bound in its input. Its `doc` line joins the `rhai` spec's host
bindings, so the spec lists exactly what a run binds (`script::spec::reference`).
A tool whose name is not a Rhai function name, or is `http` or one of the
converters, is skipped with a `tracing` warning — neither bound nor listed.
A call climbs the same seam as every binding. `skutter`'s host tools declare
theirs in `skutter::host::script_bindings` (`read`, `read_raw`, `glob`,
`grep`, `glob_json`, `grep_json`, `edit`, `write`, `bash` with `timeout` as
its budget key) — the script surface 0.7 had. Host namespaces (`<ns>::<fn>`,
ADR-0249) cannot carry it: they take one argument map and dispatch to a
single backing tool.

**`http(method, url, #{headers?, body?})`** — the registered, never-advertised
`http` tool (`http_tool`, beside its `http_gate`; `Capability::Exec`). Permission argument
`"{METHOD} {url}"` (normalized as sent): `http(GET https://api.github.com/*)`
allows reads only, `http(* https://api.github.com/*)` every method. Rides
`web_fetch`'s SSRF-guarded client (`WebFetcher::request`); every redirect hop
is graded as a fresh `http` call (ADR-0225's `check_hop`), `Ask` stops it.
Returns the body (cut at `HttpGate::max_bytes`, default 256 KiB, at most
10 MiB; a run that can call `http()` sets its engine string cap to the
gate's cap plus room for the cut note — 256 KiB plus that room by default,
[ADR-0268](../../adr/0268-http-gate-hop-check-and-body-cap.md));
a non-2xx status is an error (thrown in the script). The embedder's optional
`HttpGate::with_hop_check` ([ADR-0268](../../adr/0268-http-gate-hop-check-and-body-cap.md))
always comes last — redirects: SSRF URL check → grading → embedder check;
hop 0: grading (by the dispatcher) → SSRF URL check → embedder check — so it
only ever sees a hop the other two passed and can refuse but never allow — its refusal is a plain tool error
naming the embedder's policy, never a card
([embedding §4](../../embedding/tool-execution.md#tightening-http--hop-check-and-body-cap)).

**Hidden credentials — `config.yml` `http_auth:`** (the plain
`http_auth::HttpAuth` the embedder hands `http_gate::HttpGate`; `skutter`
reads it from `config.yml`, `skutter::config::http_auth`): host → `headers:`/`cookies:`,
values held as `SecretString` (#997, `Debug` shows names only), with `${VAR}`
resolved at send time through the secret lookup the embedder hands
`HttpGate::new` — the library never reads the process env for it (#976);
`skutter`'s lookup is the process env, where the managed `.env` lands at
startup. **User layer only** —
a project layer's is dropped before the merge with a warning. Matched on host
only (exact or dot-boundary suffix, longest key wins), injected per hop over
https to the original host only — a redirect elsewhere goes bare — each
injected value marked sensitive (never HPACK-indexed or `Debug`-printed). A
script-supplied `Authorization`/`Cookie`/`Proxy-Authorization`/`Host`/
`X-Forwarded-Host` header or URL userinfo is refused; a map/array body is sent
as JSON with `Content-Type: application/json` unless the script set one;
response headers never reach the script; error text is scrubbed of every
expanded `${VAR}`, cookie value and whole header value (a token echoed in a
successful body is out of reach — accepted). Every referenced `${VAR}` is
scrubbed from every child's environment (`secret_env`, hidden when the gate
is built: `bash`, MCP stdio, hooks, status line, editor/clipboard/browser),
since `skutter`'s managed `.env` exports it into this process. The managed `.env` file and
the parent's `/proc/<pid>/environ` remain readable by the exec tools — an
accepted risk shared with provider keys, tracked in #832. A credentialed call **forces one
approval per host per session** regardless of the mode grade (card:
`authenticated for <host>`; approving it also earns the script cache entry
and any wider grant); in an unattended mode it is refused unless an explicit,
argument-scoped `http(...)` rule allows it (`mode::rules::scoped_grade`),
provenance tracked per mode: a rule only a project layer declares grades but
never unlocks (load warning); the same rule in the user config does. `ToolExecutorBuilder::http_gate` registers
the `http` tool over the same gate the seam checks — one source. `http_auth`
is read at startup only (not live-reloaded); a key with a scheme, port, path
or wildcard warns at load. `web_fetch` never injects.

**Skill libraries** (`skills::lib_rhai`): a `lib.rhai` beside `SKILL.md`
(any layer, foreign dirs included) compiles once at discovery into an
encapsulated static module, registered as `skill::<skill>`; only `fn`
definitions — a top-level statement rejects the whole lib with a warning.
Live-reloaded with the skill registry; `load_skill` lists the public
signatures after the body, each with its `///`/`/** */` doc comment (read
by a text pass, `skills::lib_docs` — not Rhai's `metadata` feature, which
rejects any doc-style comment not followed by `fn`, [ADR-0228](../../adr/archive/0228-rhai-path-and-args-skill-tools-frontmatter-removed.md)).

**`rhai(path)` and `args`** ([ADR-0228](../../adr/archive/0228-rhai-path-and-args-skill-tools-frontmatter-removed.md),
`script::input`/`script::gate`): `path` names a script file — relative paths
are rewritten onto the session workdir first (ADR-0224) — that the runtime
reads off the async runtime (256 KiB cap on the bytes read) *before* the
card, shows on the launch card (headed `// path: "<quoted>"`/`// args:`)
and evaluates verbatim; the model never reads it. An inline script's card
opens with the runtime's own `// inline script` line instead, so script
text can never pass itself off as a path card. A head tells the two apart
by the card's `reason` (`script_launch` / `inline_launch`), and an inline
card's `scopes` are `[once]`, so no path grant is offered for it
([ADR-0230](../../adr/archive/0230-structured-card-reason-and-honest-scopes-on-tool-request.md)). The read canonicalizes
once, opens that canonical path (non-blocking, no final-symlink follow — a
FIFO is refused as "not a file" instead of hanging the launch), checks the
opened file's `(dev, ino)` against the canonical path's and reads from that
descriptor; on Linux the canonical path is then re-read from the descriptor
itself (`/proc/self/fd`), so an intermediate directory swapped for a symlink
between canonicalize and open cannot split the two (elsewhere that narrow
residual window remains). Trust is judged on that canonical path, so the
trust decision and the text come from one file. **Only a script is ever
run by `path`**: a `path` without a `.rhai` extension (any case) is declined
at validation, and a canonical target without one (a `x.rhai` symlink to
`x.txt`) is refused at the read — so trust never extends to a non-script
file in a trusted folder (`rhai_trust::is_script`, shared with the write
floor).

**The launch** (`script::gate`) is graded like any tool
([ADR-0228](../../adr/archive/0228-rhai-path-and-args-skill-tools-frontmatter-removed.md)):
`Dispatcher::grade` — the mode's rules, the ceiling and grants (and any
resolver veto, such as `skutter`'s `pre_tool_use`) — before the file is
opened. The rule/grant argument is the script's **canonical** `path`,
root-relative inside the root and absolute outside it (`permission_arg` +
`permission_path::rooted_script`, which canonicalizes — a plain path
argument goes through the lexical `rooted_path`; the
gate rewrites the input's `path` to that form before grading, against the
builder's `.root` or, with none wired, the launch's project root), so
`rhai(scripts/deploy/*)` matches and a link in `scripts/deploy/` grades as
where it points; the file read must be the file graded. An inline script
matches only a bare `rhai` rule. Then:

| grade / script | launch | nested calls |
| --- | --- | --- |
| Deny (mode, ceiling, a resolver veto such as `skutter`'s `pre_tool_use` hook) | refused, a catchable error — a trusted path too | — |
| `path` inside a trusted folder (`TrustedFolders::runs_trusted`) | no card | force-allowed (`Posture::Trusted`) |
| Allow (mode rule, grant) | no card | graded like direct calls (`Posture::AskPerCommand`) |
| Ask | one card: **Run all** · **Ask per command** · **Reject** (`InMsg::Approve.run_all`) + scope | Run all → force-allowed (`Posture::RunAll`); Ask per command → graded like direct calls |

A `Session`/`Always` approval of an `Ask` card records a grant for the
**exact path** (`rhai`, the canonical root-relative path), so the next
launch grades Allow — no card, Ask per command; an inline script's
approval is once only, and `run_all` is never recorded. Built-in grades:
`build` asks (`prompt: [rhai]` — a prompt wins over the class allows,
[agents & permissions](../agents-and-permissions.md)), `research`/`plan`
deny (class `write` deny), `auto` allows. **No answerer**: an `Ask` card
waits for the head unless the mode has `question_timeout` and no head
watches the session (ADR-0247); on that timeout it runs Ask per command —
unless the resolver gave a reason for asking (`skutter`'s out-of-root
launch, #968), which silence never approves: that launch is refused.
`skutter run` answers a launch card at once with Ask per command and rejects
every nested card. It decides on the card's `reason`, never its text
(`pending::headless_starts`, [ADR-0230](../../adr/archive/0230-structured-card-reason-and-honest-scopes-on-tool-request.md)):
only `script_launch`/`inline_launch` start, so an out-of-root launch
(`launch_escape`) is refused.

*Force-allowed* is a branch of the shared seam (`Dispatcher::clear` with a
`run_all` script): a mode/ceiling/resolver
`Deny` still refuses (a catchable exception), and every later gate passes — a
graded `Ask` (a resolver's reasoned one included, such as `skutter`'s
escape-root check), the credentialed-`http` per-host approval — except a **floored
write** under Run all, which gets its own nested card (below).
`rhai.trusted` (`config::rhai_trusted` → `rhai_trust::TrustedFolders`) is
read from the user **and** project layers — the lists add up, project
entries relative to the root, user entries to the user config's folder (`~`
expands) — and canonicalized at load, so a symlink inside a trusted folder
pointing out is judged by its target. A **user-layer** folder is not
trusted in a mode the project config gives `prompt:` rules — in every mode
when the project's `permissions:` ceiling has a `prompt` list or
`default: prompt`. The whole script is then graded and carded like any
other. Project-layer trust always applies, and a folder both layers list is the project's. Read at
startup only. This deliberately lets a repository unlock credentialed
`http()` for its trusted scripts (amends ADR-0227 §4). In `skutter` a
non-trusted `path` outside the root asks through the escape-root check
(#968): the launch card carries `launch_escape` and the warning (an Allow
grade then asks too). The library itself keeps no containment: with no
such check wired, an out-of-root `path` grades like any other. A trusted / Run-all script's in-call grader (`CallGrader::run_all`)
passes an `Ask`-graded `http()` redirect hop the way the call itself
passed; a `Deny` hop still stops it. `skutter inspect config` lists each
trusted folder with the layer that listed it, and the modes where the
user layer's trust is suppressed.

**Trusted folders must not be agent-writable.** A script inside one runs
force-allowed, and a skill's `SKILL.md`/`lib.rhai` is loaded by every later
session, so writing one is as good as running it: a `write`/`edit`/
`apply_patch` (or any other path-writing tool) whose target is a `*.rhai` file inside a trusted folder, or a
`SKILL.md`/`lib.rhai` inside any user or project skill layer dir
(`skills::skill_dirs` — `.entanglement/skills`, `.claude/skills`,
`.agents/skills`, the user dirs or `ENTANGLEMENT_SKILLS_DIR`; wired by
`ToolExecutorBuilder::skill_dirs`) — canonical comparison, a missing file
by its nearest existing ancestor, a symlink by where the write lands — is
graded at least `Ask` — the write is a call to any registered tool that
declares `Capability::Write` and a path argument (#968): never auto-allowed by a mode rule or a grant, and
no wider grant is recorded for it; an explicit `Deny`
stays `Deny`; unattended, the `Ask` collapses per the mode
(`rhai_trust::floored_write` in `grade_call`). The floor holds inside a
**Run-all** script (its own nested card) but not for a **trusted** script's
own writes, and it applies in every mode, `auto` included (unattended it
collapses to a refusal, then parks up to `question_timeout` on a repeat). Other files in the folder grade normally — safe because a
non-`.rhai` file can never run by `path`. When a resolver's reason (the
escape-root check) is what parks a floored write, its reason names the floor
too. A floored card
carries `reason: floored_write` (which outranks `root_escape`) and
`scopes: [once]`, because a wider approval would never be consulted
([ADR-0230](../../adr/archive/0230-structured-card-reason-and-honest-scopes-on-tool-request.md)). A `bash` command
cannot be parsed reliably, and an **MCP filesystem
server**'s writes are not host-tool writes, so neither is covered: a
trusted folder the agent can reach that way is effectively an auto-allow
for anything it writes there. Keep trusted folders outside what the agent's
mode lets `bash` (or an MCP server) write — a project-layer entry may name
any folder, so this
is the repository owner's call. `args` is pushed into the scope as a constant (the source is
compiled without the scope, so Rhai cannot constant-fold it into a panic on
assignment). `script` XOR `path`, the field types and unknown keys are
validated before the launch. A background run detaches after the launch and
the read; its listing label is `rhai: <path>`. After its session compacts,
a background run's nested calls grade, grant and park as the successor
([ADR-0241](../../adr/archive/0241-background-script-follows-compaction.md)). A
background run holds a `SeqLease` on its session, and on each successor it
follows, until it ends, so a card it parks after those sessions retired
keeps a real seq however many other sessions retire meanwhile
([ADR-0244](../../adr/archive/0244-seq-order-leases-and-one-task-per-id.md)). Every
run, blocking or background, re-reads its session's mode before each nested
call, so a `SetMode` mid-run changes its grant scope and the run's earlier
approvals lapse
([ADR-0243](../../adr/archive/0243-running-script-reads-mode-and-overlay-epochs.md)). Separately, for every tool, an
escape card that also cleared a graded `Ask` records both grants on a
`Session`/`Always` approval.

---

Previous: [§8 — One advertised surface, error taxonomy & removed sources](one-surface.md) · Next: [§9 — Lifecycle hooks & pluggable policy seams](hooks-and-seams.md)
