# 0262. MCP only through session scopes and the `mcp` envelope
- Status: Proposed — Amended by ADR-0270, ADR-0276
- Date: 2026-12-01

## Context

MCP servers bring tools by the dozen. Advertising their schemas bloats the
context and busts the cache whenever a server connects. Before 0.8 MCP had
several attach routes — a global roster, provider-bundled servers with a
three-state enablement model, live add/remove in the library, startup
connect — and the library read and wrote the MCP config and token files
itself. A multi-user embedder needs each user's servers and credentials kept
apart.

## Decision

1. **The client mechanism is the provider's.** The streamable-HTTP transport
   (sharing the LLM endpoint pool) and the OAuth stack live in
   `entanglement-provider`; tokens come only through a `TokenStore` seam.
   Both stdio and HTTP transports are in every build (#942).
2. **Servers attach only through a session's scope** (#941). An embedder
   hands the engine `McpScopes`, and a scope plus a server's transport
   config is the only way a server becomes reachable. There is no global
   roster and no public client. Per-user isolation is a per-session scope.
3. **Called only through the envelope.** The model calls
   `mcp(server, tool, args)` — core unwraps it to `mcp__<server>__<tool>`
   for dispatch and display — or a script calls `mcp::<server>::<tool>`.
   Schemas are never advertised; `list_mcp` lists servers and `mcp_tools`
   reads one server's catalog, connecting lazily.
4. **Registered = available.** A configured server is available unless it
   says `disabled: true`; it connects lazily on first use. A configured but
   unregistered tool resolves to an attributed decline. Config hints may
   grade an MCP tool as read/write/call.
5. **Trust.** MCP mutation is trusted-only; stdio servers do not inherit the
   provider keys; `${VAR}` header expansion is a documented, consented leak
   surface.
6. **`skutter`'s scope** is the user `mcp:` map. Its live add/remove, the
   OAuth flows, the token file and the last-seen state are `skutter`'s
   (#932, #966), and its MCP admin frames are its own protocol extension
   ([ADR-0251](0251-session-multiplexed-wire-protocol.md)).
7. **Removed:** provider-bundled MCP servers (#915).

## Consequences

- MCP adds zero bytes to the advertised surface; the model discovers a
  server's tools on demand ([ADR-0256](0256-one-advertised-tool-surface.md)).
- One attach route means one place to audit which server a session can
  reach and with whose credentials.
- An embedder that wants live server management builds it on scopes, as
  `skutter` does.

## Alternatives considered

- **Advertise MCP schemas.** Rejected: unbounded context growth and cache
  busting on connect.
- **A global roster plus per-user scopes** (pre-#941). Rejected: two attach
  routes and an unclear precedence between them.
- **Provider-bundled servers.** Removed (#915): an embedder's own scope
  expresses the same thing without a second enablement model.

## Archived ADRs covered

This topic ADR takes over these archived ADRs' subject; each one's
status (current, superseded, removed or changed by a cleanup PR) is in
[`archive/MAPPING.md`](archive/MAPPING.md). Read them for history, not
for current behaviour.

- [ADR-0067](archive/0067-mcp-client-as-runtime-tool-provider.md) — MCP client is a runtime-side tool provider
- [ADR-0080](archive/0080-mcp-streamable-http-transport.md) — MCP streamable-HTTP transport with per-server headers/auth
- [ADR-0097](archive/0097-live-mcp-server-management.md) — Live MCP server management: wire ops, engine-global routing, config persistence
- [ADR-0100](archive/0100-tui-mcp-command.md) — TUI `/mcp` command — list, add, remove
- [ADR-0117](archive/0117-mcp-tool-capability-fan-out.md) — Config-side capability hints fan MCP tools into `read`/`write`/`call`
- [ADR-0124](archive/0124-wire-refused-mcp-mutation-and-stdio-key-scrub.md) — MCP mutation is trusted-only, the wire gate fails closed, and stdio servers lose the provider keys
- [ADR-0128](archive/0128-mcp-http-var-header-expansion-leak-surface.md) — MCP HTTP `${VAR}` header expansion is a documented, consented leak surface
- [ADR-0152](archive/0152-provider-bundled-mcp-servers-three-state-enablement.md) — Provider-bundled MCP servers and the three-state enablement model
- [ADR-0153](archive/0153-mcp-server-oauth.md) — MCP server OAuth, and moving the MCP client mechanism into the provider crate
- [ADR-0157](archive/0157-mcp-http-transport-shares-the-endpoint-pool.md) — The MCP HTTP transport shares the LLM endpoint pool
- [ADR-0169](archive/0169-startup-mcp-connect-is-concurrent-and-fast-fail.md) — Startup MCP connect is concurrent, and the startup handshake fails fast
- [ADR-0182](archive/0182-mcp-oauth-device-code-flow-and-closed-refresh-race.md) — MCP OAuth: device-code flow, and closing the cross-process refresh race
- [ADR-0187](archive/0187-mcp-oauth-web-redirect-flow-for-embedders.md) — MCP OAuth web-redirect flow for embedders
- [ADR-0188](archive/0188-session-keyed-per-user-mcp-scopes.md) — Session-keyed per-user MCP scopes
- [ADR-0201](archive/0201-unregistered-mcp-tool-dispatch-resolves-truthfully.md) — Unregistered-but-configured MCP tools resolve truthfully: enable or attributed decline
