# Gates & host tools §8 — Script launch, trust & background runs

> Part of the [gates & host tools module](../gates-and-host-tools.md) of the [architecture overview](../../architecture.md). Continues [§8 — Script `http` module & credentials](script-http.md).

### `script(path)` and `args` — [ADR-0228](../../adr/archive/0228-rhai-path-and-args-skill-tools-frontmatter-removed.md), [ADR-0269](../../adr/0269-rune-script-engine.md)

Input `{script | path, args?, timeout?, background?}` (`script::input`/
`script::gate`): `script` XOR `path`, the field types and unknown keys are
validated before the launch. An inline `script` is held to the same
bounds as a file — 256 KiB, nesting depth 128 (`script::nesting`, see
[script surface §limits](script-surface.md#limits)) — and declined before
any card. `path` names a `.rn` script file — relative
paths are rewritten onto the session workdir first (ADR-0224) — that the
runtime reads off the async runtime (256 KiB cap on the bytes read, the
same depth check on the text) *before* the card, shows on the launch card (headed `// path: "<quoted>"`/
`// args:`) and runs verbatim; the model never reads it. An inline script's
card opens with the runtime's own `// inline script` line instead, so
script text can never pass itself off as a path card. A head tells the two
apart by the card's `reason` (`script_launch` / `inline_launch`), and an
inline card's `scopes` are `[once]`, so no path grant is offered for it
([ADR-0230](../../adr/archive/0230-structured-card-reason-and-honest-scopes-on-tool-request.md)).
The read canonicalizes once, opens that canonical path (non-blocking, no
final-symlink follow — a FIFO is refused as "not a file" instead of hanging
the launch), checks the opened file's `(dev, ino)` against the canonical
path's and reads from that descriptor; on Linux the canonical path is then
re-read from the descriptor itself (`/proc/self/fd`), so an intermediate
directory swapped for a symlink between canonicalize and open cannot split
the two (elsewhere that narrow residual window remains). Trust is judged on
that canonical path, so the trust decision and the text come from one file.
**Only a script is ever run by `path`**: a `path` without a `.rn` extension
(any case) is declined at validation (`` `path` must name a `.rn` script
file`` — a 0.8 `.rhai` path included), and a canonical target without one
(an `x.rn` symlink to `x.txt`) is refused at the read — so trust never
extends to a non-script file in a trusted folder (`script_trust::is_script`,
shared with the write floor).

### The launch is graded like any tool

`script::gate` grades with `Dispatcher::grade` — the mode's rules, the
ceiling and grants (and any resolver veto, such as `skutter`'s
`pre_tool_use`) — before the file is opened. The rule/grant argument is the
script's **canonical** `path`, root-relative inside the root and absolute
outside it (`permission_arg` + `permission_path::rooted_script`, which
canonicalizes — a plain path argument goes through the lexical
`rooted_path`; the gate rewrites the input's `path` to that form before
grading, against the builder's `.root` or, with none wired, the launch's
project root), so `script(scripts/deploy/*)` matches and a link in
`scripts/deploy/` grades as where it points; the file read must be the file
graded. An inline script matches only a bare `script` rule. Then:

| grade / script | launch | nested calls |
| --- | --- | --- |
| Deny (mode, ceiling, a resolver veto such as `skutter`'s `pre_tool_use` hook) | refused, a tool error — a trusted path too | — |
| read-graded: a rule of the mode denies the `write` or `exec` class (`research`, `plan`; `Mode::read_grades_scripts`) | graded on `Read` alone: Allow → no card; Ask → one card whose **Run all** is not honored (its reason says so; a wider scope still grants the path); a trusted path is not trusted | graded like direct calls by the mode's rules (`Posture::ReadConfined`) — a write tool is a catchable `Err(denied)`, an exec the mode allows runs; after a switch to a mode that does not read-grade, every call but a read is refused `denied` (relaunch to act with that mode's authority) |
| `path` inside a trusted folder (`TrustedFolders::runs_trusted`) | no card | force-allowed (`Posture::Trusted`) |
| Allow (mode rule, grant) | no card | graded like direct calls (`Posture::AskPerCommand`) |
| Ask | one card (`ApprovalKind::Script`, tool `script`): **Run all** · **Ask per command** · **Reject** (`InMsg::Approve.run_all`) + scope | Run all → force-allowed (`Posture::RunAll`); Ask per command → graded like direct calls |

A `Session`/`Always` approval of an `Ask` card records a grant for the
**exact path** (`script`, the canonical root-relative path), so the next
launch grades Allow — no card, Ask per command; an inline script's approval
is once only, and `run_all` is never recorded. Built-in grades: `build`
asks (`prompt: [script]` — a prompt wins over the class allows,
[agents & permissions](../agents-and-permissions.md)), `research`/`plan`
read-grade it (their class `write` deny; `Dispatcher::read_grades`,
[ADR-0273](../../adr/0273-read-graded-script-launch-and-model-only-repeat.md),
#1048 — they used to refuse every launch) and allow it on their `read`
class allow (a tuned `prompt: [script]` cards it), `auto` allows. Only a
class rule of the session's mode decides read-grading — not its `default`,
a bare `script` rule or a scoped write deny: an agent's
`disallowed_tools: [write]` or a `write` ceiling deny refuses a launch in
`build`/`auto` as before. A running script whose session's mode — or any
ancestor's, the chain its calls are graded across
(`Dispatcher::chain_read_grades`) — read-grades loses its Run all /
trusted posture for the rest of the run (`ScriptCall::demote`, checked in
`follow_session` before every call); a mode change also forgets its
per-run approvals (its refusals stay, so its own retry still never parks). A read-graded launch is **read-confined**
for its whole run: while no mode on the chain read-grades any more, a
nested call graded as anything but `Read` is refused before grading
(`Dispatcher::script_refusal`) — it never passed the new mode's launch
card. The leaf-only launch decision vs the chain-wide `Read` grade is
#1082. A 0.8 `rhai`/`rhai(...)` rule
in `skutter`'s `modes:` or `permissions:` fails the config load — a
`deny: [rhai]` must not silently stop denying. **No
answerer**: an `Ask` card waits for the head unless the mode has
`question_timeout` and no head watches the session (ADR-0247); on that
timeout it runs Ask per command — unless the resolver gave a reason for
asking (`skutter`'s out-of-root launch, #968), which silence never
approves: that launch is refused. `skutter run` answers a launch card at
once with Ask per command and rejects every nested card. It decides on the
card's `reason`, never its text (`pending::headless_starts`,
[ADR-0230](../../adr/archive/0230-structured-card-reason-and-honest-scopes-on-tool-request.md)):
only `script_launch`/`inline_launch` start, so an out-of-root launch
(`launch_escape`) is refused.

*Force-allowed* is a branch of the shared seam (`Dispatcher::clear` with a
`run_all` script): a mode/ceiling/resolver `Deny` still refuses (an `Err`
in the script), and every later gate passes — a graded `Ask` (a resolver's
reasoned one included, such as `skutter`'s escape-root check), the
credentialed-`http` per-host approval — except a **floored write** under
Run all, which gets its own nested card (below). A trusted / Run-all
script's in-call grader (`CallGrader::run_all`) passes an `Ask`-graded
`http` redirect hop the way the call itself passed; a `Deny` hop still
stops it.

### Trusted folders — `script.trusted`

`script.trusted` (`skutter`'s `config::script_trusted` →
`script_trust::TrustedFolders`, handed to `script_trusted(..)` on either
builder) is read from the user **and** project layers — the lists add up,
project entries relative to the root, user entries to the user config's
folder (`~` expands) — and canonicalized at load, so a symlink inside a
trusted folder pointing out is judged by its target. A 0.8 `rhai:` key is a
plain unknown-field parse error. A **user-layer** folder is not trusted in
a mode the project config gives `prompt:` rules — in every mode when the
project's `permissions:` ceiling has a `prompt` list or `default: prompt`.
The whole script is then graded and carded like any other. Project-layer
trust always applies, and a folder both layers list is the project's. Read
at startup only. This deliberately lets a repository unlock credentialed
`http` for its trusted scripts (amends ADR-0227 §4). In `skutter` a
non-trusted `path` outside the root asks through the escape-root check
(#968): the launch card carries `launch_escape` and the warning (an Allow
grade then asks too). The library itself keeps no containment: with no such
check wired, an out-of-root `path` grades like any other. `skutter inspect
config` lists each trusted folder with the layer that listed it, and the
modes where the user layer's trust is suppressed.

**Trusted folders must not be agent-writable.** A script inside one runs
force-allowed, and a skill's `SKILL.md`/`lib.rn` is loaded by every later
session, so writing one is as good as running it: a `write`/`edit`/
`apply_patch` (or any other path-writing tool) whose target is a `*.rn`
file inside a trusted folder, or a `SKILL.md`/`lib.rn` inside any user or
project skill layer dir (`skills::skill_dirs` — `.entanglement/skills`,
`.claude/skills`, `.agents/skills`, the user dirs or
`ENTANGLEMENT_SKILLS_DIR`; wired by `ToolExecutorBuilder::skill_dirs`) —
canonical comparison, a missing file by its nearest existing ancestor, a
symlink by where the write lands — is graded at least `Ask` — the write is
a call to any registered tool that declares `Capability::Write` and a path
argument (#968): never auto-allowed by a mode rule or a grant, and no wider
grant is recorded for it; an explicit `Deny` stays `Deny`; unattended, the
`Ask` collapses per the mode (`script_trust::floored_write` in
`grade_call`). The floor holds inside a **Run-all** script (its own nested
card) but not for a **trusted** script's own writes, and it applies in
every mode, `auto` included (unattended it collapses to a refusal, then
parks up to `question_timeout` on the model's repeat — a direct call or a
relaunched script, never a retry within one run, ADR-0273). Other files in the folder
grade normally — safe because a non-`.rn` file can never run by `path`.
When a resolver's reason (the escape-root check) is what parks a floored
write, its reason names the floor too. A floored card carries
`reason: floored_write` (which outranks `root_escape`) and
`scopes: [once]`, because a wider approval would never be consulted
([ADR-0230](../../adr/archive/0230-structured-card-reason-and-honest-scopes-on-tool-request.md)).
A `bash` command (`host::bash`, `process::Command` included) cannot be
parsed reliably, and an **MCP filesystem server**'s writes are not
host-tool writes, so neither is covered: a trusted folder the agent can
reach that way is effectively an auto-allow for anything it writes there.
Keep trusted folders outside what the agent's mode lets `bash` (or an MCP
server) write — a project-layer entry may name any folder, so this is the
repository owner's call.

### Background runs — [ADR-0185](../../adr/archive/0185-rhai-joins-background-and-poll.md), changed by #1019

`background: true` detaches after the launch and the read and returns a
handle; `poll` reports the final value or error (never print output,
#1019). Its listing label is `script: <path>`. `kill` through `poll` trips
the run's `StopSignal` and drops it at once — including a parked nested card
and an in-flight call — with `script error: script stopped`; it is no longer
cooperative. A file write already running finishes on its own task and
records (see [script surface](script-surface.md)). A background run survives a session `Stop`, like a background
job. After its session compacts, its nested calls grade, grant and park as
the successor
([ADR-0241](../../adr/archive/0241-background-script-follows-compaction.md)).
A background run holds a `SeqLease` on its session, and on each successor
it follows, until it ends, so a card it parks after those sessions retired
keeps a real seq however many other sessions retire meanwhile
([ADR-0244](../../adr/archive/0244-seq-order-leases-and-one-task-per-id.md)).
Every run, blocking or background, re-reads its session's mode before each
nested call, so a `SetMode` mid-run changes its grant scope and the run's
earlier approvals lapse
([ADR-0243](../../adr/archive/0243-running-script-reads-mode-and-overlay-epochs.md)).
Separately, for every tool, an escape card that also cleared a graded `Ask`
records both grants on a `Session`/`Always` approval.

---

Previous: [§8 — Script `http` module & credentials](script-http.md) · Next: [§9 — Lifecycle hooks & pluggable policy seams](hooks-and-seams.md)
