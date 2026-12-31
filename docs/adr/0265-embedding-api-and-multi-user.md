# 0265. One engine builder; multi-user is an embedder API
- Status: Proposed — Amended by ADR-0278
- Date: 2026-12-01

## Context

Embedders (site, nexial) assembled the engine from several free functions —
spawn the core, spawn the executor with a policy, spawn the persistence
subscriber — and had to keep their defaults consistent by hand. Both serve
many users from one process, which drove per-user seams into the runtime
(`UserId`, per-user budgets, a design for an authenticated multi-user wire
head) that no in-tree head used. The epic wants a light core that is easy
to embed (#914).

## Decision

1. **`Engine::builder(llm, tools, resolver, sink)` is the one
   constructor** (#935). It composes the core engine, the tool executor and
   the persistence tap with defaults that agree with each other; setters
   cover the rest (agents and skills, resolvers for system prompt, model,
   generation, aux models and workdir, mode table, grant store, MCP scopes,
   attendance, wire policy, unknown-session policy, host namespaces, the
   `http` gate, trusted script folders, limits such as `max_turns` and
   `idle_ttl`).
2. **Every embedder decision is a seam with an in-memory default:**
   `PermissionResolver`, `GrantStore`, `RecordSink`, MCP `TokenStore` and
   `McpScopes`, the `http_auth` secret lookup. The library holds no file,
   env var or user directory of its own
   ([ADR-0250](0250-crate-layering-and-the-library-boundary.md)).
3. **Multi-user is an embedder API.** Identity is session-scoped: the
   embedder maps users to sessions (tenant-prefixed ids that children and
   successors keep) and keys its per-user seams by session — resolvers,
   MCP scopes, token stores, aux pins. `UserId` never appears in
   `entanglement-runtime` or `skutter` (`make userid`), and no in-tree head
   is multi-user.
4. **The provider enforces what the API enforces.** Limits are per endpoint
   and key, not per user ([ADR-0255](0255-provider-layer-owns-llm-communication.md));
   a per-user quota is the embedder's.
5. **Cargo features match embedder use** (#942): the default build and
   `--no-default-features` are the two supported shapes, both gated by
   `make check-lean`.
6. **Breaking changes are documented, not shimmed.** Every removed or
   changed public item of 0.8 is listed in
   `docs/embedding/migrations/0.7-to-0.8.md`.

## Consequences

- An embedder writes one builder chain and gets a consistent engine; adding
  a setter never breaks an existing chain.
- The library stays single-tenant in its types; multi-tenancy is a mapping
  the embedder owns, which site and nexial already do.
- Adoption by site and nexial on the cleaned core is the verification this
  ADR waits for before it becomes `Accepted`.

## Alternatives considered

- **Keep the separate spawn functions.** Rejected (#935): defaults drifted
  between them, and every embedder repeated the same wiring.
- **`UserId` in the runtime.** Rejected (ADR-0181): it spread user identity
  through types that only need a session.
- **An authenticated multi-user wire head in-tree.** Dropped: each embedder
  already has its own authentication and transport.

## Archived ADRs covered

This topic ADR takes over these archived ADRs' subject; each one's
status (current, superseded, removed or changed by a cleanup PR) is in
[`archive/MAPPING.md`](archive/MAPPING.md). Read them for history, not
for current behaviour.

- [ADR-0147](archive/0147-multi-user-mode-embedder-api.md) — Multi-user mode: session-scoped identity + embedder-API per-user seams
- [ADR-0174](archive/0174-authenticated-multi-user-wire-head.md) — Authenticated multi-user wire head — design (not yet built)
- [ADR-0181](archive/0181-userid-leaves-the-runtime-crate.md) — `UserId` leaves the runtime crate — multi-user seams are embedder-side and session-keyed
- [ADR-0184](archive/0184-provider-hosted-multi-user-seams.md) — Provider-hosted multi-user seams: per-user token store + relocated provider context
