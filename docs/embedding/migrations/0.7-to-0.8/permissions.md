# Migration notes — 0.7 → 0.8: one permission precedence (#936)

> Part of the [0.7 → 0.8 migration notes](../0.7-to-0.8.md) of the [embedding guide](../../../embedding.md).

## One permission precedence; agents only narrow (#936)

Every rule set — a mode, a `config.yml` `modes:` tuning, the `permissions:`
ceiling, an embedder's own rules graded as a `Mode` — resolves one way:
**deny > ask > allow, first match**. Any matching `deny` wins, else any
matching `prompt` (`Ask`), else any matching `allow`, else the default;
within the winning grade the first declared rule decides. Key length, key
kind (named / class / `*`) and order no longer weigh anything. An agent
narrows its session's mode with `disallowed_tools`, and a resolver learns
which session made the call. See
[agents & permissions §3](../../../architecture/agents/modes.md).

- **Removed items:**
  - `PermissionProfile::resolve`, `resolve_scoped`, `for_tool`,
    `scoped_grades`, `explicit_bare_deny` — `PermissionProfile` is plain
    rule data (`rules`, `default`, `new`, `with`) now. Grade one with
    `Mode::from_permission_profile(&profile).resolve(tool, caps, arg, kind,
    workdir)`; match a single key with the new
    `entanglement_runtime::mode::rule_matches`.
  - `PermissionResolver::resolve_with_capabilities` — the per-call
    capabilities ride on `ResolveCtx::capabilities`.
  - the `entanglement_runtime::tool_state` module (`ToolState`,
    `DispatchState`, `graded`).
  - `plan` mode's `write(.entanglement/plans/*.md)` allow — the plan is
    written through `propose_plan` (`content`), every write is denied.
- **New:** `entanglement_runtime::mode::rule_matches(key, tool, arg,
  workdir)` — the rule-key matcher, which was private to core's
  `PermissionProfile::resolve` and is runtime policy now;
  `entanglement_runtime::policy::ResolveCtx { session, origin, capabilities }`
  with `ResolveCtx::new(session)` and `is_origin()`;
  `Agent::disallowed_tools: Vec<String>` (serde default, skipped when
  empty) and the matching `disallowed_tools:` agent-file key in `skutter`.
- **Changed:**
  - `PermissionResolver::resolve(&self, ctx: &ResolveCtx<'_>, tool, input)`
    replaces `resolve(&self, session: &SessionId, tool, input)`. Read the
    graded session from `ctx.session`; `ctx.origin` is the session that made
    the call (the chain's first). Run a per-call side effect — an audit
    log, a hook — only when `ctx.is_origin()`.
  - `skutter`'s `pre_tool_use` hooks run once per call, on the caller's
    ask, and `ENTANGLEMENT_SESSION_ID` names the calling session (was: once
    per ancestor, naming each ancestor).
  - The executor wraps every resolver (the default and yours) so a
    session's agent `disallowed_tools` deny a matching call; an ancestor's
    list binds its sub-agents. Leave `disallowed_tools` empty and nothing
    changes.
  - A tuning `allow`/`prompt` that a class `deny` of the same mode shadows
    is still a load error, now worded "can never take effect"; a scoped
    `*` tuning rule is no longer refused.
  - `Agent` struct literals need `disallowed_tools: Vec::new()`.
- **Behavior you may have relied on:**
  - An `allow` no longer carves an exception out of a `deny` or `prompt`:
    `deny: [write]` + `allow: ["write(docs/*)"]` denies `docs/x`, and an
    `auto` tuning `allow: ["bash(rm -rf target)"]` no longer lifts the
    shipped `bash(rm -r*)` prompt. Narrow the broad rule instead, or answer
    the prompt with an "always" grant (a `rhai.trusted` folder for a
    script launch).
  - Such a now-inert tuning rule still loads. `skutter` warns at startup
    when a shipped *bare* same-tool rule outranks it (`build: allow:
    ["rhai(scripts/*)"]` under the shipped `prompt: [rhai]`); one shadowed
    by a *scoped* shipped rule (the `bash(rm -r*)` case above) loads
    silently — check your `modes:` allows against
    `skutter inspect modes <name>`.
  - A named rule no longer beats a class rule: `deny: [write]` +
    `allow: [edit]` denies `edit`.
  - An old mask-style `disallowed_tools:` list in a `skutter` agent file
    (rejected since ADR-0207) loads again, as deny rules in the mode
    grammar that bind the agent's session and its sub-agents — `bash`,
    `write`, `mcp__docs__search` keep meaning what they said. An entry that
    can never match — a tool-name glob (`mcp__docs__*`: the tool part is
    matched exactly), a non-maskable tool (`propose_plan`, `mcp`), an
    unknown name — is a load error naming the agent; spell the glob as one
    key per tool, or deny the class it belongs to.
  - Last-match code over `PermissionProfile` (put `*` first, specifics
    after) must become: deny/prompt what you mean to restrict, allow the
    rest.
