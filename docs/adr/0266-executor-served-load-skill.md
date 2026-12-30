# 0266. The executor serves `load_skill` when a skill resolver is set
- Status: Proposed — Amended by ADR-0270
- Date: 2026-12-29

Amends [ADR-0261](0261-skills-agents-and-prompts-are-data.md) (decisions 2
and 4: the per-session `SkillResolver` and `load_skill`).

## Context

A per-session `SkillResolver` reached the executor (`list_skills`, a
script's `skill::` namespaces) but not `load_skill`, which was whatever tool
the registry held — usually `LoadSkillTool::new(live)` over the global
registry. An embedder had to set the resolver twice, and when it set it once
a session could list a skill it could not load (#998). The registry is a
`SharedRegistry`: one embedder may share it between several engines, each
with its own resolver (one per tenant).

## Decision

1. **With a skill resolver set, the executor serves `load_skill` itself**
   (`LoadSkillTool::with_resolver` over the executor's `live_skills` and its
   resolver), built once per executor spawn. Without a resolver the
   registry's `load_skill` runs as before.
2. **The served tool beats a registered `load_skill`** at dispatch — it is
   laid over each call's registry snapshot — and on the advertised surface:
   the executor's route specs win the surface's name dedup, as `agent`/
   `agent_send` already win at dispatch by name
   ([ADR-0256](0256-one-advertised-tool-surface.md)). The model never sees
   a schema the call is not validated against.
3. **The shared registry is never written.** The served tool lives only in
   the executor and in the per-call snapshot, so engines sharing one
   registry each serve their own tenant's skills.
4. **`Engine::build` advertises it** among the executor's route specs when
   its default surface resolver is in use; an embedder with its own
   `tool_spec_resolver` or a bare `ToolExecutor` keeps advertising
   `load_skill` itself (any registered `LoadSkillTool` does).

## Consequences

- One `skill_resolver(r)` call is enough: `list_skills`, `load_skill` and
  `skill::` agree for every session.
- An engine that had no `load_skill` registered gains one on upgrade when a
  skill resolver is set, so its tools array (and the prompt cache keyed on
  it) changes once.
- A custom tool named `load_skill` is shadowed while a resolver is set; its
  skills must come through the resolver.
- Grading is unchanged: `load_skill` keeps the `Control` bypass.

## Alternatives considered

- **The builder registers `LoadSkillTool::with_resolver` into the
  `SharedRegistry`.** Rejected: the last engine built over a shared registry
  would serve its resolver to every engine sharing it — one tenant loading
  another's skills.
- **Keep registry precedence** (the registered `load_skill` wins, the
  embedder registers the resolver-aware one). Rejected: it leaves the
  mismatch with `list_skills` the default whenever the second registration
  is forgotten, which is the bug this fixes.
