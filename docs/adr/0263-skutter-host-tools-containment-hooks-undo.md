# 0263. Host tools, filesystem containment, hooks and undo are `skutter`'s
- Status: Proposed — Amended by ADR-0268, ADR-0277
- Date: 2026-12-01

## Context

A coding agent reads, edits and writes files, runs a shell, fetches URLs,
confines itself to a project root, runs user hooks around tool calls and
lets the user rewind edits. Up to 0.7 all of this sat in the library: the
host tools, the root containment and escape-root gate as executor rungs,
the bubblewrap sandbox, the hook runner inside the executor and the backup
store. Embedders registered their own tools (both site and nexial bring
their own `web_fetch`) and used none of it, yet the library named these
tools in its permission pipeline. An argv `call` tool duplicated `bash`.

## Decision

1. **The host tools are `skutter`'s** (#968): `read`, `edit`, `write`,
   `apply_patch`, `bash`, `glob`, `grep`, `web_fetch`. Each describes
   itself through the `Tool` trait — permission argument, path-ness,
   working-directory scope, advertised flag, script binding, script-clock
   exemption ([ADR-0250](0250-crate-layering-and-the-library-boundary.md)).
   Output is bounded, an empty result is never silent, the search walk is
   single-pass, `.gitignore`-aware and budgeted, and `read` returns images as
   content blocks.
2. **`bash` is the one exec tool**, registered unconditionally and graded by
   the mode like any tool; `call` is removed (#916). It may be confined with
   bubblewrap, chosen only by the env (`ENTANGLEMENT_SANDBOX`); a mode
   carries no sandbox posture (#978).
3. **Containment is a resolver wrapper.** Path resolution is canonical and
   symlink-safe inside the root. An out-of-root path is answered by
   `skutter`'s escape-root `PermissionResolver` wrapper with
   `Ask(RootEscape)` (#968 decision 1). Escape grants are keyed per (tool,
   input) and follow the resolver's mode and unattended semantics; the
   request-id binding of `Once` grants is gone. The library keeps no
   filesystem-root logic.
4. **A session has a working directory.** Core carries it (`Spawn.workdir`,
   `SetWorkdir`, `WorkdirChanged`); a tool rewrites its relative path
   arguments onto it before grading (`Tool::join_workdir`); the model learns
   it from the per-round notice; `/cd` resolution is `skutter`'s.
5. **Hooks are outside the library executor** (#964 decision B).
   `pre_tool_use` is a `PermissionResolver` wrapper that runs once per call
   for the originating session and returns its veto reason to the model
   (`Deny(reason)`). `post_tool_use` runs synchronously inside `skutter`'s
   own tools before the result returns, script calls included, never for a
   refused call; other tools' calls and `user_prompt_submit`/lifecycle hooks
   fire from an event subscriber.
6. **`web_fetch` is Exec-graded and SSRF-guarded**, and every redirect hop is
   graded against the session's rules.
7. **Undo/rewind is per-write backups, not git** (`skutter`'s). Exec changes
   are never tracked; replay never touches the disk; each change records the
   live tree it was made in, so a successor's rewind reaches its adopted
   sub-agents' writes. The library only scopes each call's `ToolExec` seq.

## Consequences

- The library has no host tool name, no root, no sandbox and no hook type;
  an embedder registers the tools it wants and expresses its own policy as a
  resolver.
- `skutter` keeps its coding behaviour; the accepted changes (escape grants
  per input and mode, hook reason reaching the model, `pre_tool_use` on
  redirect hops and `propose_plan`) are recorded in the migration notes.
- A formatter `post_tool_use` hook can no longer race the agent's next call.

## Alternatives considered

- **Keep the escape-root gate and its store in the library** (#968 options
  a/b). Rejected: filesystem policy is the coding agent's; the resolver
  seam with an ask reason carries it.
- **A hook trait on the executor** (#932 B i). Rejected: the resolver and the
  event stream already cover every hook point.
- **Git-based undo.** Rejected: it captures unrelated changes and needs a
  repository.
- **Keep `call` beside `bash`.** Removed (#916): one exec tool, one grading
  path.

## Archived ADRs covered

This topic ADR takes over these archived ADRs' subject; each one's
status (current, superseded, removed or changed by a cleanup PR) is in
[`archive/MAPPING.md`](archive/MAPPING.md). Read them for history, not
for current behaviour.

- [ADR-0008](archive/0008-host-tools-workdir-and-bounded-output.md) — Host tools: working-directory root + bounded output
- [ADR-0009](archive/0009-edit-and-bash-host-tools.md) — Host tools: `edit` (search/replace) and `bash` (subprocess + timeout)
- [ADR-0016](archive/0016-host-tool-empty-result-contract.md) — Host tools: empty-result contract (no silent zero-output)
- [ADR-0031](archive/0031-write-host-tool-whole-file.md) — Host tool `write`: whole-file create/overwrite (quartet → quintet)
- [ADR-0045](archive/0045-call-host-tool-argv-exec-tailed-output.md) — Host tool `call`: argv exec (no shell) with auto-tailed output
- [ADR-0054](archive/0054-canonicalizing-symlink-safe-root-containment.md) — Canonicalizing, symlink-safe host-tool root containment
- [ADR-0065](archive/0065-read-emits-image-content-blocks.md) — `read` emits image files as image content blocks
- [ADR-0066](archive/0066-lifecycle-hooks-as-runtime-interceptors.md) — Lifecycle hooks are runtime interceptors around tool dispatch and prompt ingress
- [ADR-0091](archive/0091-grep-file-scan-size-cap-decoupled-from-output-cap.md) — `grep` file-scan size cap decoupled from the output cap
- [ADR-0092](archive/0092-call-file-based-stdin-stdout.md) — `call` gains `input_file`/`output_file` for file-based stdin/stdout
- [ADR-0093](archive/0093-call-registration-independent-of-bash-opt-in.md) — `call` registers independently of `bash`'s opt-in gate
- [ADR-0099](archive/0099-glob-grep-exclude-and-default-git-exclusion.md) — `glob`/`grep`: default `.git` exclusion + caller `exclude` patterns
- [ADR-0104](archive/0104-bubblewrap-sandbox-for-bash-call.md) — OS-level process confinement for `bash`/`call` via bubblewrap — opt-in, fail-closed
- [ADR-0109](archive/0109-escape-root-access-via-approval.md) — Access outside the project root via per-tool approval — containment becomes subordinate to an explicit grant
- [ADR-0120](archive/0120-once-scoped-escape-root-grant-bound-to-request-id.md) — `Once`-scoped escape-root grants are bound to the approving `request_id`
- [ADR-0132](archive/0132-glob-grep-escape-root-search-via-durable-grant.md) — `glob`/`grep` reach outside the project root by riding an existing durable `read` grant
- [ADR-0133](archive/0133-live-bash-enablement-graded-by-permission.md) — Live bash enablement, graded by the permission model
- [ADR-0142](archive/0142-trusted-scratch-dir-and-plans-folder-carve-outs.md) — Trusted scratch dir + plans-folder carve-out
- [ADR-0150](archive/0150-search-tool-cli-ergonomics.md) — Search-tool CLI ergonomics: directory auto-expansion, brace sets, and no silent empty results
- [ADR-0170](archive/0170-gitignore-aware-glob-grep-walk.md) — `glob`/`grep`'s shared walk is `.gitignore`-aware
- [ADR-0178](archive/0178-single-pass-gitignore-pruned-walk-with-scan-budget.md) — Single-pass `.gitignore`-pruned walk with a total scan budget
- [ADR-0195](archive/0195-bash-is-the-default-exec-and-curated-read-only-rules.md) — `bash` is the default exec + curated read-only Allow rules
- [ADR-0212](archive/0212-undo-rewind-via-per-write-file-backups.md) — Undo/rewind of file edits via per-write backups
- [ADR-0220](archive/0220-web-fetch-ssrf-guard-and-clipboard-image-paste.md) — `web_fetch` is an Exec-graded, SSRF-guarded host tool; the TUI pastes clipboard images for vision models
- [ADR-0224](archive/0224-session-working-directory.md) — Session working directory (`/cd`, `Spawn.workdir`)
- [ADR-0225](archive/0225-web-fetch-grades-redirect-hops.md) — `web_fetch` grades every redirect hop against the session's rules
- [ADR-0236](archive/0236-rewind-follows-adopted-sub-agents.md) — Rewind follows adopted sub-agents' backups
