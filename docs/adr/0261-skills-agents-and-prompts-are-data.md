# 0261. Skills, agents and prompts are data the embedder hands in
- Status: Proposed — Amended by ADR-0266, ADR-0270
- Date: 2026-12-01

## Context

Agents (a named system prompt with a model and a starting mode) and skills
(instructions plus code the model loads on demand) are what makes one engine
serve many products. Before 0.8 the library discovered them from disk —
including other vendors' directories — assembled the system prompt from
files and env vars, and let skills restrict tools (`allowed_tools`, `tools:`
frontmatter) or hide themselves from the model (`user_only`). Embedders
build their agents and skills in code and had to work around the disk
loader.

## Decision

1. **Definitions are data.** An agent is identity plus narrowing:
   `{ name, description, system_prompt, model?, provider?, default_mode?,
   disallowed_tools }`. A skill is a `SKILL.md` (frontmatter + body) with
   optional `lib.rhai` functions and script files.
2. **The library takes built values.** It takes an `AgentCatalog` and a
   `SkillRegistry` (optionally live, or per session through a
   `SkillResolver`), a system-prompt resolver called per turn, and the
   preamble/brief as plain values — never from the env (#975). File-based
   discovery, layering (embedded < user < project, the project trusted, the
   cross-vendor directories) and the system-prompt assembly are
   `skutter`'s (#932).
3. **Prompt assembly is deterministic.** The same definitions produce the
   same system prompt bytes, and a session's prompt is pinned for the cache
   ([ADR-0256](0256-one-advertised-tool-surface.md)).
4. **Skills are additive-only and all model-visible.** A skill never
   restricts tools; `tools:` and `user_only` frontmatter are removed (a
   parse error, #920). Disclosure is tier-1 (name + description);
   `load_skill` resolves deterministically, substitutes paths and lists the
   documented `lib.rhai` signatures, which the model then calls as
   `skill::<skill>::<fn>` ([ADR-0260](0260-native-sandboxed-rhai-scripting.md)).
5. **An agent may pin its model** (and generation), rebound when the active
   agent changes; its `default_mode` is only a starting hint
   ([ADR-0257](0257-permission-modes-and-one-precedence.md)).
6. **User slash commands are head-side prompt templates** (`skutter`), not
   engine messages.

## Consequences

- An embedder defines agents and skills in code with no files on disk;
  `skutter` is one loader among possible others.
- Skills are the route to hundreds of tools without context bloat: the
  model sees one line per skill until it loads one.
- Removing skill masks leaves authority in one place, the mode.

## Alternatives considered

- **Disk discovery in the library.** Moved to `skutter` (#932): embedders
  do not keep definitions on disk, and it pulled user-directory resolution
  into the library.
- **Skills that restrict tools** (`allowed_tools`, `tools:`). Removed:
  a second authority beside the mode, and per-skill advertised surfaces.
- **User-only skills.** Removed: a skill the model cannot see is a slash
  command, which already exists head-side.

## Archived ADRs covered

This topic ADR takes over these archived ADRs' subject; each one's
status (current, superseded, removed or changed by a cleanup PR) is in
[`archive/MAPPING.md`](archive/MAPPING.md). Read them for history, not
for current behaviour.

- [ADR-0034](archive/0034-file-based-agent-definitions.md) — File-based agent definitions — discovery, frontmatter, registry
- [ADR-0035](archive/0035-deterministic-system-prompt-assembly.md) — Deterministic system-prompt assembly
- [ADR-0036](archive/0036-skill-discovery-and-registry.md) — Skill discovery + registry — SKILL.md frontmatter, tier-1 disclosure
- [ADR-0037](archive/0037-load-skill-tool-deterministic-resolution.md) — `load_skill` tool — deterministic resolution, path substitution, provenance
- [ADR-0043](archive/0043-skill-preload-vs-access-independent-mechanisms.md) — Skill preload (`skills:`) vs access (`load_skill` mask) — independent mechanisms
- [ADR-0044](archive/0044-agents-skills-system-prompt-epic-synthesis.md) — Agents, skills & system prompt — epic synthesis (data-not-code subsystem)
- [ADR-0074](archive/0074-cross-vendor-skill-and-agent-discovery.md) — Cross-vendor skill & agent discovery (`~/.claude`, `.claude/`, `.agents/`)
- [ADR-0078](archive/0078-per-turn-dynamic-system-prompt.md) — Per-turn dynamic system prompt (`EngineConfig.system_prompt_resolver`)
- [ADR-0081](archive/0081-per-profile-model-pinning-and-rebind-on-set-agent.md) — Per-agent-profile provider/model pinning, and rebind on `SetAgent`
- [ADR-0106](archive/0106-skill-scoped-allowed-tools-enforcement.md) — Skill-scoped `allowed_tools` enforcement — a session-local runtime mask layered after the #116 agent mask
- [ADR-0194](archive/0194-skills-are-additive-only.md) — Skills are additive-only — the `allowed_tools` mask is removed
- [ADR-0221](archive/0221-user-slash-commands-are-head-side-prompt-templates.md) — User slash commands are head-side prompt templates
- [ADR-0229](archive/0229-every-skill-is-model-visible-user-only-removed.md) — Every skill is model-visible — `user_only` and the `disable-model-invocation` mapping are removed
