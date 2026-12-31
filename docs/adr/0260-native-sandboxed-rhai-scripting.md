# 0260. Native, sandboxed `rhai` scripting through the dispatch seam
- Status: Proposed — Amended by ADR-0268, ADR-0269, ADR-0273, ADR-0278
- Date: 2026-12-01

## Context

The agent needs a way to chain many tool calls, transform their results and
reach deep tools without a model round-trip per call — the job a coding
agent usually gives to Python or JavaScript. An external interpreter cannot
be sandboxed natively and bypasses the permission model. Before 0.8 `rhai`
was an optional Cargo feature, the library bound file and process functions
by host-tool name, scripts could import modules, and bindings had grown
several paths around the executor.

## Decision

1. **`rhai` is native in the library.** No Cargo feature (#933). The engine
   runs with operation, time and size limits; `import` and `eval` are
   disabled, so a script is one file (#926).
2. **Every binding call runs the executor's dispatch seam.** A nested call is
   graded and executed exactly like a model's direct call, under the deep
   tool's own name, and reported as a live-only `NestedCall` event (first 50
   per run, then one `NestedCallSummary`), never persisted.
3. **The library binds no file or process function.** A registered tool
   declares its own script function through `Tool::script_binding`;
   `skutter`'s host tools declare `read`/`read_raw`/`glob`/`grep`/
   `glob_json`/`grep_json`/`edit`/`write`/`bash`. A library-only engine
   gets `Function not found` for all of them.
4. **The library's own surface:** `mcp::<server>::<tool>` for the session's
   MCP scope, `skill::<skill>::<fn>` from a skill's `lib.rhai`, embedder
   host namespaces `<ns>::<fn>(#{…})`, `http()` with user-layer-only
   `http_auth` credentials added at send time (the secret lookup comes from
   the embedder), and JSON/YAML helpers.
5. **The launch is graded like any tool.** A script is inline `script` or a
   script file `path`; `args` is a constant map. The launch grades on its
   `path`: on Allow the script runs and each nested call is graded on its
   own (ask per command); on Ask one card offers Run all / Ask per command /
   Reject.
6. **Background and trusted scripts stay in the library** (#933 option A).
   `background: true` joins with `poll` and is killed cooperatively; a
   script in a `rhai.trusted` folder runs force-allowed with no card. Writes
   of trusted scripts and of skill files always ask, in every mode; the
   floor covers any tool that declares the Write capability and a path
   argument (#968). A tool can opt out of the script bridge clock
   (`Tool::script_unbounded`).

## Consequences

- An embedder gets safe scripting by default: a script can do nothing its
  session could not do with direct calls, and touches files or processes
  only through tools the embedder registered.
- Hundreds of tools are usable from one advertised `rhai` tool
  ([ADR-0256](0256-one-advertised-tool-surface.md)).
- An embedder that wants no scripting filters out the `rhai` spec and denies
  `rhai` in its resolver (migration note, #933).

## Alternatives considered

- **Python or JavaScript.** Rejected: no native sandbox, an external
  runtime, and calls that bypass the permission model.
- **`rhai` behind a feature flag.** Removed (#933): two build shapes for no
  gain once the library binds no file or process function.
- **Host namespaces for the file/exec bindings.** Rejected (#933): a
  namespace cannot carry positional `read(path)`, `*_json` returning a map,
  or `bash` stamping the remaining budget into `timeout`.
- **Importable modules.** Removed (#926): a script that pulls other files
  defeats grading on its `path`.

## Archived ADRs covered

This topic ADR takes over these archived ADRs' subject; each one's
status (current, superseded, removed or changed by a cleanup PR) is in
[`archive/MAPPING.md`](archive/MAPPING.md). Read them for history, not
for current behaviour.

- [ADR-0046](archive/0046-rhai-sandboxed-script-tool.md) — `rhai` host tool — embedded, capability-sandboxed script engine
- [ADR-0098](archive/0098-rhai-json-yaml-loader-and-read-raw.md) — `rhai` JSON/YAML loader (`parse_json`/`to_json`/`parse_yaml`/`to_yaml`) and the `read_raw` binding
- [ADR-0115](archive/0115-rhai-exec-bindings-call-bash.md) — `rhai` exec bindings: `exec`/`bash`, gated by the Call capability
- [ADR-0119](archive/0119-rhai-bindings-route-through-the-escape-root-gate.md) — `rhai` file/exec bindings route through the escape-root gate
- [ADR-0129](archive/0129-thread-the-skill-mask-into-rhai-binding-resolution.md) — Thread the skill `allowed_tools` mask into `rhai` binding resolution
- [ADR-0130](archive/0130-rhai-exec-bindings-marshal-workdir.md) — `rhai` `exec`/`bash` bindings marshal `workdir`
- [ADR-0185](archive/0185-rhai-joins-background-and-poll.md) — `rhai` joins `background`/`poll` — cooperative kill, own handle kind
- [ADR-0206](archive/0206-script-facing-structured-search-bindings.md) — Script-facing structured search bindings: `glob_json` / `grep_json`
- [ADR-0227](archive/0227-one-binding-path-namespaces-http-skill-libraries.md) — One binding path: every rhai call through the dispatch seam, `mcp::`/`skill::` namespaces, `http()` with hidden credentials, endpoint tools removed
- [ADR-0228](archive/0228-rhai-path-and-args-skill-tools-frontmatter-removed.md) — `rhai` gains `path` and `args`; skill `tools:` frontmatter is removed; `load_skill` lists documented `lib.rhai` signatures
- [ADR-0233](archive/0233-live-only-nested-call-events-for-rhai-scripts.md) — Live-only `NestedCall` events report a script's binding calls
- [ADR-0248](archive/0248-importable-rhai-library-modules.md) — Importable `rhai` library modules
- [ADR-0249](archive/0249-in-process-mcp-servers-and-per-session-skills.md) — Per-call tool grading, host script namespaces and per-session skills
