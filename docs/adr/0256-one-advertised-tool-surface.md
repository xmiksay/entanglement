# 0256. One advertised tool surface; hundreds of tools behind skills
- Status: Proposed — Amended by ADR-0278
- Date: 2026-12-01

## Context

An agent that can reach hundreds of tools cannot send hundreds of schemas
with every request: the context fills, cost grows and the provider's cached
prefix breaks whenever the list changes. The log before 0.8 tried several
answers in turn — per-agent masks that changed the advertised list, an
`invoke` envelope, provider-native tool search with deferred loading, a
per-session tool overlay, advertising modes and knobs — and each one made
the request bytes depend on something that changed mid-session or differed
per wire. In 0.7 the fixed surface was also a hard-coded name list (KERNEL)
of host tools inside the library.

## Decision

1. **One surface, identical everywhere.** The advertised surface is every
   registered tool whose `Tool::advertised` returns `true` (default `false`)
   plus the executor's own routes: `poll`, `ask_user`, `update_tasks`,
   `propose_plan`, `request_mode`, `agent`, `agent_send`, `rhai`, the six
   discovery tools and the `mcp` envelope. There is no name list (#965); an
   embedder's tool joins by setting the flag. There is no advertising mode,
   per-wire encoding, deferral or knob.
2. **Snapshotted per session.** The surface is built (deduped, sorted by
   name) at a session's first resolution and returned byte-identical every
   later round. A tool registered or removed afterwards, or an MCP connect,
   never moves the cached prefix; a resume rebuilds the same bytes.
3. **Deep tools are reached, not advertised.** Discovery is six `Control`
   tools with no argument or one `name`: `list_agents`, `list_models`,
   `list_skills`, `load_skill`, `list_mcp`, `mcp_tools`. A turn reaches a
   deep tool through `list_skills` → `load_skill` → one `rhai` script that
   calls host namespaces, skill functions or `mcp::` tools
   ([ADR-0260](0260-native-sandboxed-rhai-scripting.md)); an MCP tool is
   called through the `mcp(server, tool, args)` envelope
   ([ADR-0262](0262-mcp-through-session-scopes.md)). Every such call is
   graded under the deep tool's own name.
4. **Permissions enforce at dispatch, never by hiding a tool.** A mode or an
   agent narrows what may run ([ADR-0257](0257-permission-modes-and-one-precedence.md)),
   not what is advertised. The discovery tools, `mcp` and the bookkeeping
   Control tools are non-maskable: a rule naming one warns and never
   matches.
5. **Removed:** the per-session tool overlay (`SetToolOverlay`, #923) and
   the old `tool_advertising:`/`discovery:` knobs (now a parse error, #920).

## Consequences

- A guard test (#934) registers 300 tools in six host namespaces behind six
  skills and asserts the first provider request is byte-identical to a
  registry with none, under a 16 KiB budget on the serialized schemas; the
  live variant reports the token count on z.ai and Anthropic.
- The prompt cache survives tool and MCP changes for the life of a session.
- A model must take one discovery step before using a deep tool; that is the
  cost of a flat context.

## Alternatives considered

- **Advertise everything registered.** Rejected: context bloat, and every
  registration busts the cache.
- **Provider-native tool search / `defer_loading`.** Rejected: it differs
  per wire and per provider and moves the cached prefix.
- **An `invoke` envelope or per-agent advertised masks.** Rejected: the
  surface varies per agent and per wire.
- **KERNEL as a library name list** (0.7). Replaced by the per-tool flag:
  the library names no host tool ([ADR-0250](0250-crate-layering-and-the-library-boundary.md)).

## Archived ADRs covered

This topic ADR takes over these archived ADRs' subject; each one's
status (current, superseded, removed or changed by a cleanup PR) is in
[`archive/MAPPING.md`](archive/MAPPING.md). Read them for history, not
for current behaviour.

- [ADR-0076](archive/0076-per-session-dynamic-tool-specs.md) — Per-session dynamic tool specs (`EngineConfig.tool_spec_resolver`)
- [ADR-0096](archive/0096-dynamic-toolregistry-sharedregistry.md) — Dynamic `ToolRegistry`: `SharedRegistry` replaces value-ownership in the executor
- [ADR-0149](archive/0149-per-session-tool-overlay.md) — Per-session tool overlay — live injection past the agent mask
- [ADR-0163](archive/0163-live-bash-enablement-is-a-tool-overlay-entry.md) — Live bash enablement is a tool-overlay entry, not its own message pair
- [ADR-0177](archive/0177-wire-allowed-deny-only-tool-overlay.md) — Wire-allowed deny-only tool overlay
- [ADR-0179](archive/0179-lazily-registered-built-ins-advertise-session-scoped.md) — Lazily-registered built-ins advertise session-scoped, like lazy MCP servers
- [ADR-0190](archive/0190-poll-is-always-on-non-maskable-internal-tool.md) — `poll` is an always-on, non-maskable internal tool
- [ADR-0192](archive/0192-universal-advertisement-enforcement-at-dispatch.md) — The advertised tool surface is universal and session-stable; masks enforce at dispatch
- [ADR-0193](archive/0193-two-tool-call-modes-and-lazy-tool-discovery.md) — Two tool-call modes (`native` / `invoke`) + lazy tool discovery
- [ADR-0196](archive/0196-tool-search-and-lazy-discovery-replace-the-invoke-envelope.md) — Tool search and lazy discovery replace the invoke envelope
- [ADR-0199](archive/0199-session-tool-listing-and-enablement-drive-advertisement.md) — Session tool listing and enablement drive advertisement
- [ADR-0202](archive/0202-prompt-cache-discipline-anchors-deferral-replay-compaction-date.md) — Prompt-cache discipline: last-turn anchors, session-long deferral, full thinking replay, cached-prefix compaction, session-pinned date
- [ADR-0204](archive/0204-invoke-fallback-for-client-side-discovery.md) — Client-side discovery: native-first with an `invoke` fallback, never a mutated tools array
- [ADR-0226](archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md) — One advertised surface: the `mcp` envelope, list-style discovery, and MCP "registered = available"
