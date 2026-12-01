# 0250. Crate layering and the library boundary
- Status: Proposed
- Date: 2026-12-01

## Context

Up to 0.7 `entanglement-runtime` was both the embeddable library and the
coding CLI. It held the host tools, the TUI, the stdio and WebSocket heads,
the layered config, the on-disk session store and the file-based agent and
skill discovery, and `cli`/`tui` Cargo features tried to carve a lean build
out of it. The embedders (site, nexial) used only the engine, the executor
and a few seams, but they paid for the rest, and the lean feature sets were
shapes nobody ran. The 0.8 cleanup (#914) wants a light core that is easy to
embed, with the coding agent as a separate consumer that proves the API.

## Decision

1. **Four crates, one direction: `provider (leaf) ← core ← runtime ←
   skutter`.** No crate depends on one to its right.
2. **`entanglement-provider` is the leaf.** It has no `entanglement-*`
   dependency and owns the LLM ABI (the `Llm` trait and its DTOs), every LLM
   client, the per-endpoint resilience, the YAML catalog and the MCP client
   mechanism ([ADR-0255](0255-provider-layer-owns-llm-communication.md)).
3. **`entanglement-core` is the actor engine**: `Holly`, the protocol, the
   turn loop, `Context`, `EngineConfig`. It advertises tool *schemas* only;
   the `Tool` trait and the registry are runtime vocabulary. It pulls no
   UI or web-server crate.
4. **`entanglement-runtime` is the embeddable library**: `Engine::builder`,
   the `Tool` trait and `ToolRegistry`, the executor and its permission
   dispatch, sub-agents, the native `rhai` tool and the persistence tap over
   a `RecordSink`. It ships **no host tool and no filesystem-root logic**
   (#968), reads no config or env file and resolves no user directory
   (#967), stores no session log, loads no agent or skill file, runs no aux
   model and keeps no global MCP roster (#932). It has no binary (#931).
   Where the library needs something only a coding agent knows, it asks the
   registered tool through a defaulted `Tool` method or an embedder seam
   (resolver, sink, token store, scope); no host tool name appears in
   `entanglement-runtime/src` (#968, #933).
5. **Features match embedder use** (#942): `default = ["provider"]` (the
   throttle relay) and `--no-default-features`. Both MCP transports and
   `rhai` are in every build (#933, #942).
6. **`skutter` is the coding CLI** (`publish = false`): every head, the host
   tools, the config and state files, the session store, definition
   discovery, hooks and aux models. It uses only the runtime's public API
   and is the only crate allowed `clap`/`axum`/`ratatui`/`crossterm`.

The boundary is held by gates, not convention: `make tree` (core pulls no
UI/web crate), `make check-lean` (both runtime feature sets stay
CLI/TUI/web-free) and `make userid` (see
[ADR-0265](0265-embedding-api-and-multi-user.md)).

## Consequences

- An embedder depends on `entanglement-runtime` and gets the engine without
  a CLI, a TUI, a config loader or a filesystem policy it did not ask for.
- `skutter` compiling and passing its tests is the proof that the public
  API is enough to build a full coding agent. A feature `skutter` needs that
  the API cannot carry becomes a library seam, decided per case.
- Every item that moved is a breaking change for embedders, recorded in
  `docs/embedding/migrations/0.7-to-0.8.md` and its sub-pages.
- The library grows a few defaulted `Tool` methods instead of name lists:
  `advertised`, `permission_arg`, `permission_scope`, `call_grading`,
  `escape_target`, `join_workdir`, `script_binding`, `script_unbounded`.

## Alternatives considered

- **Keep the runtime as the head crate behind `cli`/`tui` features** (the
  0.7 shape). Rejected: the lean feature sets drifted, and every coding
  concern leaked into the library's types.
- **More crates** (a separate tools crate, a separate heads crate). Rejected:
  more seams with no embedder asking for them.
- **The `Tool` trait in core.** Rejected: core would gain execution
  vocabulary it never runs; tool execution is a protocol round-trip
  ([ADR-0252](0252-deterministic-turn-loop.md)).

## Archived ADRs covered

This topic ADR takes over these archived ADRs' subject; each one's
status (current, superseded, removed or changed by a cleanup PR) is in
[`archive/MAPPING.md`](archive/MAPPING.md). Read them for history, not
for current behaviour.

- [ADR-0001](archive/0001-actor-model-abi.md) — Actor model is the integration ABI
- [ADR-0006](archive/0006-core-dependency-hygiene-gate.md) — Layering: core / provider / runtime, and the core hygiene gate
- [ADR-0010](archive/0010-single-head-crate-and-bash-opt-in.md) — `entanglement-runtime`: the head crate — tools, execution, permissions, sessions
- [ADR-0025](archive/0025-runtime-cargo-feature-gates.md) — `entanglement-runtime` cargo feature gates (`cli`/`tui`) for lean library embedding
- [ADR-0053](archive/0053-invert-core-provider-seam.md) — Invert the core↔provider seam: provider owns the LLM ABI as a leaf crate
- [ADR-0059](archive/0059-tool-trait-and-registry-live-in-the-runtime.md) — `Tool` trait + `ToolRegistry` live in the runtime, not core
- [ADR-0062](archive/0062-collapse-llmsession-placeholder-newtype.md) — Collapse the `LlmSession` placeholder newtype
- [ADR-0135](archive/0135-deferred-build-speed-trims-tokio-rhai-syntect.md) — Deferred build-speed trims: per-crate tokio features, optional `rhai`, trimmed `syntect`
- [ADR-0180](archive/0180-build-speed-trims-round-2.md) — Build-speed trims round 2: dependency cuts and integration-test consolidation
