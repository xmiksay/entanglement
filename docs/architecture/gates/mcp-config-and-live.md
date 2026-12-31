# Gates & host tools §10 — MCP client: config, live management & lazy connect

> Part of the [gates & host tools module](../gates-and-host-tools.md) of the [architecture overview](../../architecture.md).

- **Config:** the `mcp:` section of the layered user config (§ADR-0047/#172), a map
  of server name → `McpServerConfig`. A block is one transport XOR the other —
  `{command, args, env}` (stdio) **or** `{url, headers, oauth}` (HTTP; `oauth` is
  the ADR-0153 block in [MCP client](mcp.md)), plus a shared
  `disabled` (the one opt-out) and `description` (shown by `list_mcp`; the
  retired three-state `state:` is an unknown field, a parse error, #920,
  [ADR-0226](../../adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md)) — resolved by
  `McpServerConfig::transport()`, which rejects both-set or
  neither-set. `deny_unknown_fields`-validated by the same loader as
  `permissions`/`hooks`. Empty ⇒ no servers (the norm). `skutter inspect config`
  lists the configured servers and their resolved transport. An optional
  `capabilities: {tool: read|write|call}` map (raw tool name, #426,
  [ADR-0117](../../adr/archive/0117-mcp-tool-capability-fan-out.md)) hand-annotates a
  server's tools: it sets each tool's `Capability` (`Read`/`Write`/`Exec`;
  an unannotated tool is the fail-safe `Write`, [MCP client](mcp.md)), and
  the **`config.yml` `permissions:` ceiling's own capability-key expansion**
  still folds it in (`mcp::capability_index` → an `McpCapabilityIndex` keyed
  by capability name, resolved from config alone, consumed by
  `agents::expand_capabilities` so a bare `read: allow` in the ceiling
  reaches a hinted MCP tool).
- **Wiring:** an embedder attaches servers only through an `McpScopes`
  handed to `Engine::builder(..).mcp_scopes(..)` (#941, [MCP
  client](mcp.md)). `skutter` builds one scope over the `mcp:` map for every
  session (`skutter::mcp::LocalMcp`), resolving each server's header
  `${VAR}`s from its env as it builds the scope — the configured set keeps
  the `${VAR}` form, which a live add/remove persists (#1124,
  `skutter::mcp::env_headers`); **nothing connects at startup**
  ([ADR-0226](../../adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md),
  retiring [ADR-0169](../../adr/archive/0169-startup-mcp-connect-is-concurrent-and-fast-fail.md)'s
  concurrent startup connect). The first `mcp_tools` read or `mcp(...)` call
  on a server connects it for its scope (per-`(scope key, server)` guard,
  60 s timeout); a failure is a tool error, never a startup failure. Both
  the stdio and the HTTP path are in every library build (#942), with no
  CLI/TUI/web-server dependency.

### Live add/remove/list — [ADR-0097](../../adr/archive/0097-live-mcp-server-management.md) (#375)

MCP tools never enter the shared `ToolRegistry`: a session's scope overlays
them onto each call's snapshot, so a server added or removed live reaches the
next call with no engine restart and nothing to re-register.

- **`CodingMsg::McpList { correlation_id }` / `McpAdd { name, config }` /
  `McpRemove { name }`** are frames of `skutter`'s coding protocol extension
  (#939, [heads §6](../heads/stdio-and-serve.md#skutters-coding-protocol-extension-939)),
  not the engine's: core never sees them. Only the read-only `McpList` is
  wire-allowed; `McpAdd`/`McpRemove` are **trusted-only** (#472,
  [ADR-0124](../../adr/archive/0124-wire-refused-mcp-mutation-and-stdio-key-scrub.md),
  reversing #375's wire tier — an unapproved `McpAdd` spawns an arbitrary
  local subprocess, and ADR-0047's "enabling is consent" covers the trusted
  config file, not an unauthenticated wire frame): `pipe`/`serve` drop them,
  the TUI `/mcp` command sends them on the in-process `CodingBus`.
  `McpAdd`'s `config` is the `skutter::protocol::McpServerSpec` DTO, converted
  into the runtime's `McpServerConfig` with `From`. Answered by
  `CodingEvent::McpList { correlation_id, servers: Vec<McpServerStatus> }` /
  `McpChanged { name, action: McpAction, error? }` — no `seq`, point-in-time.
- **`skutter::mcp::spawn_mcp_responder`** subscribes to the `CodingBus` and
  answers these three (and `McpAuth`), like
  `skutter::history::spawn_history_responder` answers `ReplayFrom`: the
  head, not core, owns its scope's config set, so it is the sole answerer.
  The library carries none of this (#932).
- **What is configured** is `skutter::mcp::LocalMcp`'s `ServerConfigs`
  (every *configured* server, including a `disabled` one — the full set a
  persist write must round-trip), which its scope resolver reads at each
  session's first round or read (and once per refresh mark); after a successful add or remove `skutter` calls
  `SessionPolicies::refresh_all()` — which only marks every session stale —
  so running sessions see the change on their next round or call (#1045). `mcp_add` refuses a `disabled` server and a name that clashes with a
  configured one (`mcp::names_clash`), then evicts that server
  (`McpScopes::evict_server`) and connects it in a candidate scope
  (`McpScopes::connect`) — only a successful connect records it, so a failed
  add records nothing (a failed re-add leaves that one server unconnected);
  re-adding a name upserts. `mcp_remove` drops the entry and **retires**
  the server (`McpScopes::retire_server`) before refreshing the snapshots:
  a call still holding a pre-removal snapshot is refused (`was removed`)
  instead of reconnecting it and leaving its stdio child cached, a connect
  already under way cannot cache, and only a re-add's explicit
  `McpScopes::connect` lifts it (a failed re-add leaves it retired);
  dropping the last `Arc` of a client is what kills its
  subprocess/closes its HTTP session (`StdioClient`'s `kill_on_drop`) — there
  is no separate teardown call. `/mcp connect|disconnect` evict only the
  server they authorize; the scope's other servers (and a stdio server's
  state) stay connected, and the next call reconnects the evicted one. The `McpList` snapshot
  (`McpScopes::scope_rows`) lists every usable server, connected or not,
  with its OAuth posture (unknown fields from old logs are ignored on
  deserialize).
- **Persistence is the head's** (#966): `mcp_add`/`mcp_remove` change only
  the in-memory `ServerConfigs`. `skutter` writes it back to `config.yml`
  from a subscriber (`state::spawn_mcp_config_writer`) when a successful
  `CodingEvent::McpChanged` changed the set — `state::save_mcp`, a **surgical
  `serde_yaml::Value` edit** of just the top-level `mcp` key (not the typed
  `Config`, which would drop unknown keys under `deny_unknown_fields`),
  locked (§ADR-0084) and atomic. A lagged subscriber re-checks the set but
  never rewrites an unchanged one (the round-trip drops comments). A write
  failure follows the success as an `McpChanged` error naming the server:
  the live change stands, for this process only. Unlike the
  managed sibling files (grants/agent-models/agent-generation/the provider-key
  env file), MCP servers stay part of the primary hand-edited `config.yml` —
  the surgical edit exists precisely to avoid disturbing whatever else
  (`permissions`, `hooks`, …) a user set alongside `mcp:`. Does not preserve
  comments (no layer in this config loader does).
- A refused or failed live add/remove is an `McpChanged` carrying `error`
  (engine-global, no session to attach it to), also `tracing::warn!`-logged.
- **Out of scope here:** reconnect-on-external-config-edit (a file watcher) is
  a separate, unscheduled follow-up. The TUI `/mcp` surface landed next —
  §"TUI `/mcp` command" below.

### Registered = available — [ADR-0226](../../adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md)

A session's scope is the only source of its MCP servers — the provider
catalog carries none (#915), and `skutter`'s scope is the user's `mcp:` map.
Every server in it is available, minus those with **`disabled: true`** — the
single explicit opt-out, never listed or connected, so to the model a
disabled server is no server at all. There is no per-session enablement, no
`mcp_enable` tool, no per-session toggle, no ancestry fold: every call to an
available server's tools is graded by the session's mode (default `prompt`,
so the user audits it). A retired `state:` key is an unknown-field parse
error (#920).

**`list_mcp`** (`discover::mcp_lists`) never connects: one row per server
(`McpScopes::rows` — name, description, transport, connected, tools, OAuth
posture) with state `connected` / `available` / `auth required` (an OAuth
server with no stored credential, with the `/mcp connect <name>` hint), and
the tool names of a connected server. An unconnected server lists no tools:
`mcp_tools` is how the model learns them.

**`mcp_tools(name)`** is a read of one server's catalog — every tool with its
JSON schema and a `call as: mcp {"server": …, "tool": …, "args": <minimal
example>}` line — the MCP counterpart of `load_skill`. MCP has no offline
catalog, so the first read of a server connects it for its scope; every
listed tool is marked in the session's `DeliveredSchemas`. Both tools are
`Capability::Control`: reading a catalog grants nothing.

### Dispatch-time lazy connect — [ADR-0201](../../adr/archive/0201-unregistered-mcp-tool-dispatch-resolves-truthfully.md), amended by [ADR-0226](../../adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md) and #941

The first `mcp(...)` on a server — the normal case, since nothing connects at
startup — resolves through the session's scope (`dispatch/resolve.rs`):
`McpScopes::overlay_registry_for_call` connects the server the
`mcp__<server>__*` name belongs to (by its longest sanitized prefix) and
hands back the call's snapshot with the scope's tools in place, then the
**same dispatch continues** — grading, escape-root, approval all still run
unchanged, since a connect restores registration only, never permission.

- A server that connected without the named tool answers "has no tool named
  … — `mcp_tools` lists its tools"; a name no usable server of the scope owns
  (unknown, `disabled`, clashed out) answers "no MCP server named …"; a
  connect failure is a distinguishable tool error ("MCP server `<name>`
  connect failed: <cause>") — never the Levenshtein-hinted unknown-tool
  message. There is no failure cooldown: a later call simply tries again,
  bounded by the 60 s connect timeout and serialized per server by the
  connect guard (#556).
- **A script's call waits no longer than its budget.** On the `Via::Script`
  path an `mcp__*` call's resolution — its lazy connect included — is cut at
  the remaining-budget-less-grace clock its nested calls run under
  (`Via::budget`), with an `Err` naming the server ("mcp server
  `<server>` was still connecting when the script's time budget ran out —
  a later call connects it again"). A script's `mcp::<server>::<tool>`
  namespaces are generated from the servers connected at launch (the launch
  connects those the script names, [script surface](script-surface.md)), so
  this only bites a server evicted mid-script; a connect never caches partial
  state — tools are cached only after the handshake and `tools/list` both
  succeed, and never after an eviction that began first.

### TUI `/mcp` command — [ADR-0100](../../adr/archive/0100-tui-mcp-command.md) (#373)

`Command::Mcp` (`tui/commands.rs`) joins `all_commands()`; its subcommand
parsing (`McpCommand::List`/`Add`/`Remove`, `parse_mcp_args`) and the async
`send_mcp`/`send_mcp_list` dispatch helpers live in a new sibling
`tui/mcp_command.rs` — `commands.rs` and `event_loop.rs` were already past the
400-line cap, mirroring how `CommandPalette` was split out of `commands.rs`
(§ADR-0095). `/mcp list` (or a bare `/mcp`, or picking `/mcp` from the command
palette, which carries no trailing text) sends `CodingMsg::McpList` with a fresh
correlation id recorded on `tui::mcp_panel::McpPanel`; the matching
`CodingEvent::McpList` opens a read-only popup (`modals::draw_mcp_panel`, `Esc`
closes) listing every usable server's name, transport, state
(`connected`, `available`, or `auth required (/mcp connect <name>)`), and
namespaced tools — a stray reply for a different correlation id (e.g. another
head sharing the engine) is ignored, never opening the panel with the wrong
snapshot. `/mcp add <name> -- <command> [args...]` (stdio) / `/mcp add <name>
--url <url> [--header KEY:VALUE]...` (streamable HTTP) and `/mcp remove
<name>` send `CodingMsg::McpAdd`/`McpRemove` directly; the confirming
`CodingEvent::McpChanged` (or a parse error, caught before anything is
sent) renders as a transcript status line via `App::handle_mcp_changed`/
`record_mcp_error`, mirroring `/key`'s save notice. The panel has no enable key
any more ([ADR-0226](../../adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md)); `/mcp connect` (OAuth) stays. The frames are
`skutter`'s coding extension (#939), sent on the in-process `CodingBus`.

[holly]: ../../../entanglement-core/src/holly.rs
[profile]: ../../../entanglement-core/src/protocol/permission.rs
[perm]: ../../../entanglement-core/src/protocol/permission.rs

---

Previous: [§10 — MCP client: transports, OAuth, scopes & proxy](mcp.md)
