# 0257. Permission modes, one precedence, and resolver seams
- Status: Proposed — Amended by ADR-0267, ADR-0273
- Date: 2026-12-01

## Context

The permission model went through agent-borne authority (profiles that
carried masks, spawn rights and sandbox posture), capability keys, overlays
and per-skill masks before ADR-0207 moved authority to the session's
permission mode. By 0.7 two semantics still coexisted — a five-step rank and
last-match rules — about ten steps per call. Hooks and the filesystem
escape check ran as special rungs inside the library executor, and the
library hard-coded the argument shape of its host tools. Embedders (site)
want to narrow an agent's tools; `skutter` wants to veto a call from a hook
and to ask before a path outside the project root.

## Decision

1. **Authority is the session's permission mode.** Built-in modes are
   `research`, `plan`, `build` (default) and `auto` (allow all but its deny
   and prompt lists); an embedder may define more. A mode is a tool posture
   only; it carries no sandbox posture (#978).
2. **One precedence: deny > ask > allow, first match** (#936), over the
   mode's rules, the configured ceiling and the agent's narrowing: any
   matching deny wins, else any matching ask, else any matching allow, else
   the mode's default; within the winning grade the first declared rule
   decides. Key length, kind and order weigh nothing, so an allow never
   carves an exception out of a deny or an ask. Rules key
   on a tool name, an argument pattern `tool(pattern)`, a working-directory
   scope `tool{pattern}` or a capability class. A command argument is split
   into shell segments, each graded, and shell escape constructs fail
   closed.
3. **The tool describes its argument; the library names no tool.** The
   pipeline asks the registered tool: `permission_arg`, `permission_scope`,
   `call_grading` (per-call capabilities, e.g. a script's `read_raw` grades
   as `read`), `escape_target` (#962, #968). Rule validation happens where
   the registry is known.
4. **An agent only narrows.** Its `disallowed_tools` deny on top of any
   resolver, in its sub-agents too; its `default_mode` is a starting hint,
   not authority.
5. **Pluggable resolver and grant store.** The executor asks a
   `PermissionResolver` per ancestor with a `ResolveCtx { session, origin,
   capabilities }` and gets `Allow`, `Ask(Option<AskReason>)` or
   `Deny(Option<String>)`. A deny reason reaches the model verbatim and an
   ask reason reaches the approval card (#964 sign-off, #968). Hooks and the
   escape-root check are resolver wrappers in `skutter`, not library rungs
   ([ADR-0263](0263-skutter-host-tools-containment-hooks-undo.md)). Grants
   go through a `GrantStore` (in-memory by default, file-backed in
   `skutter`, #966); scopes are `Once`, `Session` and `Always`, mode-scoped.
   `ApprovalScope::SessionDir` is removed (#925).
6. **Spawning is graded; bookkeeping is not.** `agent`/`agent_send` climb the
   same ladder as any tool, graded on their target. `poll`, `ask_user`,
   `update_tasks`, `request_mode` and the discovery tools are never graded
   and are non-maskable.

## Consequences

- One rule an embedder can state in a sentence, and one evaluation per call.
- site can return to agent tool narrowing on the new precedence (adoption
  work in #914).
- A resolver veto or escape ask explains itself instead of the generic
  "use /mode" text.
- `pre_tool_use` runs once per call, naming the originating session.

## Alternatives considered

- **Keep rank + last match.** Rejected (#936): two semantics, and the order of
  rules changed outcomes in ways nobody could predict.
- **Agent-borne authority** (profiles, masks, spawn rights, sandbox per
  agent). Superseded by modes (ADR-0207): an agent could widen what its
  session was allowed.
- **A hook trait and an escape-root rung in the library** (#932 B, #968
  options a/b). Rejected: the resolver is the existing pluggable check
  before each call; the only library change needed was a reason on `Ask`
  and `Deny`.

## Archived ADRs covered

This topic ADR takes over these archived ADRs' subject; each one's
status (current, superseded, removed or changed by a cleanup PR) is in
[`archive/MAPPING.md`](archive/MAPPING.md). Read them for history, not
for current behaviour.

- [ADR-0003](archive/0003-agent-and-permission-profiles.md) — Agent + permission profiles (opencode-style)
- [ADR-0024](archive/0024-subagent-permission-gating.md) — Sub-agent spawn permission gating and privilege ceiling
- [ADR-0038](archive/0038-physical-per-agent-tool-restriction.md) — Physical per-agent tool restriction (allowlist/denylist mask)
- [ADR-0040](archive/0040-per-profile-spawn-control.md) — Per-profile spawn control (can_spawn + spawnable-agents allowlist)
- [ADR-0051](archive/0051-argument-scoped-permission-rules.md) — Argument-scoped permission rule keys (`tool(pattern)`)
- [ADR-0052](archive/0052-approval-scope-and-persisted-grants.md) — Approval scope (`Once \| Session \| Always`) + persisted tool grants
- [ADR-0079](archive/0079-pluggable-permission-resolver-and-grant-store.md) — Pluggable `PermissionResolver` + `GrantStore` seams in the tool executor
- [ADR-0083](archive/0083-in-app-tool-allowlist-editing-as-user-layer-materialization.md) — In-app tool-allowlist editing materializes a user-layer override
- [ADR-0114](archive/0114-capability-level-permission-keys.md) — Capability-level permission keys (`read`/`write`/`call`)
- [ADR-0116](archive/0116-workdir-scoped-permission-rules-for-bash-call.md) — Workdir-scoped permission rules for `bash`/`call` (`tool{pattern}`)
- [ADR-0125](archive/0125-permission-arguments-for-path-tools-are-normalized-root-relative.md) — Permission arguments for path tools are normalized root-relative
- [ADR-0126](archive/0126-session-scoped-directory-grants.md) — Session-scoped directory grants via `ApprovalScope::SessionDir` and TUI `/allow`
- [ADR-0134](archive/0134-per-profile-sandbox-scoping-and-spawn-chain-clamp.md) — Per-profile sandbox scoping for `bash`/`call`, with a spawn-chain confinement clamp
- [ADR-0137](archive/0137-explore-ask-grade-shell-access.md) — `explore` gains `Ask`-grade shell access (`call`/`bash`/`rhai`)
- [ADR-0138](archive/0138-sponsored-build-child-and-propose-plan-cycle.md) — Sponsored build child — plan acceptance spawns a clamp-exempt child
- [ADR-0148](archive/0148-glob-patterns-in-the-agent-tool-mask.md) — Glob patterns in the agent tool mask
- [ADR-0159](archive/0159-plan-mask-widened-for-explore-delegation.md) — `plan`'s own mask carries `call`/`bash` so its `explore` delegation isn't self-defeating
- [ADR-0166](archive/0166-migration-note-and-startup-warning-for-stale-tool-names.md) — Migration note + startup warning for stale tool names in masks and permission rules
- [ADR-0167](archive/0167-embedded-research-agent-profile.md) — Embedded `research` agent profile — a global read-only Q&A entry agent
- [ADR-0197](archive/0197-compound-bash-commands-grade-per-segment.md) — Compound bash commands grade per segment, shell escape constructs fail closed
- [ADR-0198](archive/0198-out-of-mask-tool-calls-are-approvable.md) — Out-of-mask tool calls are approvable
- [ADR-0207](archive/0207-permission-modes-replace-agent-borne-authority.md) — Permission modes replace agent-borne authority
- [ADR-0209](archive/0209-auto-mode-defaults-to-prompt-not-deny.md) — `auto` defaults to `prompt`, not `deny`
- [ADR-0218](archive/0218-agent-default-mode-is-a-starting-hint.md) — An agent's `default_mode` is a starting hint, not authority
- [ADR-0232](archive/0232-spawning-is-graded-bookkeeping-control-tools-non-maskable.md) — Spawning is graded; the bookkeeping Control tools are non-maskable
- [ADR-0235](archive/0235-scoped-spawn-rules-grade-the-target.md) — Scoped spawn rules grade the target
