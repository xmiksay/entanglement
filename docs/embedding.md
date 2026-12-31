# Embedding `entanglement` — a multi-tenant guide

How to build a **custom head** on top of the engine: one process serving many
users, each isolated, without forking anything. This is the path
the `entanglement-runtime` library exists for — the `skutter` CLI is one such
head (#931). Its one feature, `provider` (default), adds only the
throttle relay; with or without it
([ADR-0025](adr/archive/0025-runtime-cargo-feature-gates.md), changed by #942) the
library gives you the tool-execution loop, permission dispatch, sub-agent
spawn, both MCP transports and the persistence machinery with zero
CLI/TUI/web-server weight. Everything below is exercised by compiling, runnable examples — the
multi-tenant policy seam in
[`entanglement-runtime/examples/embedded.rs`](../entanglement-runtime/examples/embedded.rs)
(`cargo run -p entanglement-runtime --example embedded --no-default-features`),
the dynamic-resolver and hibernate/resume lifecycle seams in
[`entanglement-runtime/examples/embedded_lifecycle.rs`](../entanglement-runtime/examples/embedded_lifecycle.rs)
(`cargo run -p entanglement-runtime --example embedded_lifecycle
--no-default-features`), and attaching an MCP server through a scope in
[`entanglement-runtime/examples/mcp_scopes.rs`](../entanglement-runtime/examples/mcp_scopes.rs)
(`cargo run -p entanglement-runtime --example mcp_scopes`, see
[§6](embedding/approvals-mcp-multi-user.md)) — none need a provider key, running
against the built-in `EchoLlm`. `make lint`/`make check-lean` run `clippy
--all-targets` over all of them in both feature sets on every change, so the
snippets quoted here can't silently drift from the real API.

**The reference wiring for a multi-tenant, DB-backed head** is
[`entanglement-runtime/examples/multi_tenant_db/`](../entanglement-runtime/examples/multi_tenant_db/main.rs)
(`cargo run -p entanglement-runtime --example multi_tenant_db`, #1031): every
storage seam over in-memory stand-ins for the database — a per-tenant
`PermissionResolver` with its own deny reason, a `GrantStore` keeping
`Session` grants in memory per session and `Always` grants as rows keyed by
`{tenant}:{user}`, a `RecordSink` storing each row beside its root, a
`SessionLoader` behind `UnknownSession::Resume` that maps any id (a
sub-agent's too) to the root holding its `SessionStarted` row — plus the
head's `relay`, which refuses any frame naming a session its caller does not
own — another tenant's, or a colleague's in the same tenant (the owning user
from `Holly::session_info`, or an evicted id's start row) — before
`send_from_wire` (the `wire_policy` admits `hibernate_session`),
sub-agent profiles with `finished_subagents(Hibernate)`, a `SessionPolicy`
resolver giving each user their HTTP MCP scope (refusing a tenant value with
`${`, #1124) and each tenant its binding sets and script libraries, a logout
that revokes (the user's sessions refreshed, their MCP connections evicted), a `kb::`
binding set reaching tenant rows, `live_catalog` + `provider_usable` with
keys from the DB, `await_live`, the `Engine::flush` barrier, and a shutdown
that hibernates every tree over the privileged handle before
`persistence_drain`. It runs offline (a scripted model, no key, no network)
and `make test` runs it
(`entanglement-runtime/tests/it/multi_tenant_example.rs`); every step
asserts the effect it shows, so the test fails when one is missing.

Until this guide, the only wiring reference was `skutter`'s `main.rs`/`run.rs` — written
for a single-user CLI. Every head starts the same way: `Engine::builder(llm, tools, resolver,
sink)…build()` (#935) spawns the engine, the tool executor and the
persistence tap with defaults that agree with each other
([§4](embedding/tool-execution.md#building-the-engine--enginebuilder)).
Multi-tenancy is not a separate mode the engine knows
about; it falls out of five ordinary decisions an embedder makes about its own
process, covered in order below. Part of #307/#315.

This module is split into the pages below, one per seam; each stays under the 400-line doc cap (`make doc-cap`). Every section heading the single-file version had is kept here, pointing at where that section now lives.

| page | covers |
| --- | --- |
| [tenants-and-heads](embedding/tenants-and-heads.md) | §1–§2 — Many tenants & a custom head |
| [persistence](embedding/persistence.md) | §3 — Custom persistence |
| [barriers](embedding/barriers.md) | §3a — Live and flush barriers: await a session's start, its records in the sink, the shutdown drain |
| [tool-execution](embedding/tool-execution.md) | §4 — Custom tool execution / policy |
| [script-bindings](embedding/script-bindings.md) | §4a — Script bindings & libraries: the embedder's typed script functions |
| [script-check](embedding/script-check.md) | §4b — Script check & test run: diagnostics on save, a run's outcome and prints |
| [provider-catalog](embedding/provider-catalog.md) | §4c — Provider catalog from data, swapped live; per-endpoint limiter status |
| [approvals-mcp-multi-user](embedding/approvals-mcp-multi-user.md) | §5–§7 — Approvals across restart, MCP & multi-user |
| [migrations](embedding/migrations.md) | Migration notes (0.6 → 0.7: start with agents, modes & permissions; 0.7 → 0.8: [0.7-to-0.8](embedding/migrations/0.7-to-0.8.md); 0.8 → 0.9: [0.8-to-0.9](embedding/migrations/0.8-to-0.9.md)) |
| [tls-and-pinning](embedding/tls-and-pinning.md) | TLS & dependency pinning |

## 1. One engine, many tenants

Now in [§1–§2 — Many tenants & a custom head](embedding/tenants-and-heads.md#1-one-engine-many-tenants).

## 2. A custom head over the ABI: the trust split

Now in [§1–§2 — Many tenants & a custom head](embedding/tenants-and-heads.md#2-a-custom-head-over-the-abi-the-trust-split).

## 3. Custom persistence: tap → sink → lazy `resume`

Now in [§3 — Custom persistence](embedding/persistence.md#3-custom-persistence-tap--sink--lazy-resume).

## 4. Custom tool execution / policy

Now in [§4 — Custom tool execution / policy](embedding/tool-execution.md#4-custom-tool-execution--policy).

### Building the engine — `Engine::builder`

Now in [§4 — Custom tool execution / policy](embedding/tool-execution.md#building-the-engine--enginebuilder).

### The policy seams

Now in [§4 — Custom tool execution / policy](embedding/tool-execution.md#the-policy-seams).

## 5. Approval-across-restart semantics

Now in [§5–§7 — Approvals across restart, MCP & multi-user](embedding/approvals-mcp-multi-user.md#5-approval-across-restart-semantics).

## 6. Attaching MCP servers programmatically

Now in [§5–§7 — Approvals across restart, MCP & multi-user](embedding/approvals-mcp-multi-user.md#6-attaching-mcp-servers-programmatically).

## 7. Multi-user: per-user providers, permissions, tokens

Now in [§5–§7 — Approvals across restart, MCP & multi-user](embedding/approvals-mcp-multi-user.md#7-multi-user-per-user-providers-permissions-tokens).

## Migrating to one advertised surface (ADR-0226, #818)

Now in [Migration notes](embedding/migrations/one-surface-and-rhai.md#migrating-to-one-advertised-surface-adr-0226-818).

## Migrating to one binding path (ADR-0227, #819)

Now in [Migration notes](embedding/migrations/one-surface-and-rhai.md#migrating-to-one-binding-path-adr-0227-819).

## Migrating to `rhai(path)` and skill tools' removal (ADR-0228, #820)

Now in [Migration notes](embedding/migrations/one-surface-and-rhai.md#migrating-to-rhaipath-and-skill-tools-removal-adr-0228-820).

## Migrating to every skill model-visible (ADR-0229, #845)

Now in [Migration notes](embedding/migrations/one-surface-and-rhai.md#migrating-to-every-skill-model-visible-adr-0229-845).

## Structured card reason and honest scopes (ADR-0230, #836/#846)

Now in [Migration notes](embedding/migrations/one-surface-and-rhai.md#structured-card-reason-and-honest-scopes-adr-0230-836846).

## Live-only nested-call events (ADR-0233, #821)

Now in [Migration notes](embedding/migrations/cards-and-sessions.md#live-only-nested-call-events-adr-0233-821).

## TLS and the rustls crypto provider

Now in [TLS & dependency pinning](embedding/tls-and-pinning.md#tls-and-the-rustls-crypto-provider).

## Pinning a dependency

Now in [TLS & dependency pinning](embedding/tls-and-pinning.md#pinning-a-dependency).
