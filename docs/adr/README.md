# Architecture Decision Records

An ADR records *why* a hard-to-reverse decision was made. The
[architecture docs](../architecture.md) describe *what is*; ADRs carry the
reasoning and the rejected alternatives they cannot.

## When to write one

Only for a **hard-to-reverse boundary, protocol or security decision**: a crate
boundary or the embedder API, a wire/protocol shape, the permission or trust
model. Not for a feature, a refactor, a bug fix or local naming, and not one
per PR.

ADRs are **topic ADRs**: one record per subject (the agent loop, the tool
surface, scripting, the provider layer, …). A topic ADR is amended by a new
ADR that links back to it, never edited per PR. It stays `Proposed` until the
decision is verified in practice (adoption or live runs), then `Accepted`.

## Format

File `NNNN-kebab-case-title.md`, numbered after the archive (the next is
`0279`), so `ADR-NNNN` stays unambiguous:

```
# NNNN. Title
- Status: Proposed | Accepted | Amended by ADR-XXXX | Superseded by ADR-XXXX
- Date: YYYY-MM-DD

## Context
## Decision
## Consequences
## Alternatives considered
```

## Index

One line per ADR.

| # | Title | Status |
| --- | --- | --- |
| [0250](0250-crate-layering-and-the-library-boundary.md) | Crate layering and the library boundary | Proposed |
| [0251](0251-session-multiplexed-wire-protocol.md) | Session-multiplexed wire protocol and the trust split | Proposed — Amended by ADR-0274, ADR-0275 |
| [0252](0252-deterministic-turn-loop.md) | A deterministic turn loop with tool execution as a protocol round-trip | Proposed |
| [0253](0253-session-lifecycle-and-persistence.md) | Session lifecycle and event-sourced persistence | Proposed — Amended by ADR-0275, ADR-0277 |
| [0254](0254-compaction-forks-a-successor.md) | Every compaction forks a successor the engine creates | Proposed — Amended by ADR-0274 |
| [0255](0255-provider-layer-owns-llm-communication.md) | The provider layer owns all communication with LLM APIs | Proposed |
| [0256](0256-one-advertised-tool-surface.md) | One advertised tool surface; hundreds of tools behind skills | Proposed — Amended by ADR-0278 |
| [0257](0257-permission-modes-and-one-precedence.md) | Permission modes, one precedence, and resolver seams | Proposed — Amended by ADR-0267, ADR-0273 |
| [0258](0258-approvals-questions-and-plans.md) | Approval cards, questions and plans are protocol data | Proposed |
| [0259](0259-sub-agents-and-background-work.md) | Sub-agents and background work: one launcher flag, one join | Proposed |
| [0260](0260-native-sandboxed-rhai-scripting.md) | Native, sandboxed `rhai` scripting through the dispatch seam | Proposed — Amended by ADR-0268, ADR-0269, ADR-0273, ADR-0278 |
| [0261](0261-skills-agents-and-prompts-are-data.md) | Skills, agents and prompts are data the embedder hands in | Proposed — Amended by ADR-0266, ADR-0270, ADR-0271 |
| [0262](0262-mcp-through-session-scopes.md) | MCP only through session scopes and the `mcp` envelope | Proposed — Amended by ADR-0270, ADR-0276 |
| [0263](0263-skutter-host-tools-containment-hooks-undo.md) | Host tools, filesystem containment, hooks and undo are `skutter`'s | Proposed — Amended by ADR-0268, ADR-0277 |
| [0264](0264-skutter-heads-config-and-local-trust.md) | `skutter`'s heads, layered config and local trust | Proposed |
| [0265](0265-embedding-api-and-multi-user.md) | One engine builder; multi-user is an embedder API | Proposed — Amended by ADR-0278 |
| [0266](0266-executor-served-load-skill.md) | The executor serves `load_skill` when a skill resolver is set | Proposed — Amended by ADR-0270 |
| [0267](0267-request-mode-knob-and-configured-ladder.md) | `request_mode` is an embedder knob and widens along the configured ladder | Proposed |
| [0268](0268-http-gate-hop-check-and-body-cap.md) | `HttpGate` takes an embedder hop check and a body cap | Proposed — Amended by ADR-0269 |
| [0269](0269-rune-script-engine.md) | The script tool runs Rune: async bindings, a paused clock, a budget sandbox | Proposed — Amended by ADR-0271, ADR-0272, ADR-0273 |
| [0270](0270-session-policy-snapshot.md) | One `SessionPolicy` snapshot per session, refreshed only on request | Proposed — Amended by ADR-0271, ADR-0272 |
| [0271](0271-named-script-libraries.md) | Named script libraries replace the `skill::` namespace | Proposed — Amended by ADR-0272 |
| [0272](0272-embedder-script-bindings.md) | Embedder script bindings: typed Rust functions graded at the seam | Proposed — Amended by ADR-0278 |
| [0273](0273-read-graded-script-launch-and-model-only-repeat.md) | Read-graded script launches in read-only modes; only the model's repeat escalates | Proposed |
| [0274](0274-host-compaction-with-a-successor-prompt.md) | A host compaction can start its successor on a new system prompt | Proposed |
| [0275](0275-session-started-carries-the-mode.md) | `SessionStarted` carries the session's mode; pre-0.9 logs are not resumed | Proposed |
| [0276](0276-mcp-header-values-are-literal.md) | MCP header values are literal; `${VAR}` expansion is `skutter`'s | Proposed |
| [0277](0277-skutter-conversation-store.md) | `skutter`'s conversation store: a directory per conversation, a file per session, a journal | Proposed |
| [0278](0278-host-namespaces-removed-binding-sets.md) | Host script namespaces are removed; binding sets are the embedder's script surface | Proposed |

## Archive

ADR-0001 … ADR-0249, the log before the 0.8 cleanup, live unchanged in
[`archive/`](archive/). [`archive/MAPPING.md`](archive/MAPPING.md) maps each
one to its title, current status (current / superseded / removed / changed /
inconsistent) and the topic ADR that replaces it.
