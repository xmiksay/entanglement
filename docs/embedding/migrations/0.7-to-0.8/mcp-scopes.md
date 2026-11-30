# Migration notes — 0.7 → 0.8: MCP only via scopes (#941)

> Part of the [0.7 → 0.8 migration notes](../0.7-to-0.8.md) of the [embedding guide](../../../embedding.md).

## MCP only via scopes + transport (#941)

An embedder attaches MCP servers one way: an `mcp::McpScopes` over its
`McpScopeResolver`, handed to `ToolExecutor::builder(..).mcp_scopes(..)`.
Each session resolves to an `McpScope { key, servers, token_store }`; a
server's `McpServerConfig` (`command` XOR `url`) picks its transport. The
process-global roster, the hand-registered client route and the last-seen
tool cache are gone. The `mcp(server, tool, args)` envelope and
`list_mcp`/`mcp_tools` are unchanged. See
[embedding §6](../../approvals-mcp-multi-user.md#6-attaching-mcp-servers)
and [gates §10](../../../architecture/gates/mcp.md).

- **Removed items** (all in `entanglement_runtime::mcp`):
  - the global roster `AvailableMcp` (`from_config`, `with_token_store`,
    `with_tool_cache`, `insert_user`, `remove`, `clashing_name`,
    `clash_warnings`, `needs_auth`, `tier_of`, `server_for_tool`, …),
    `McpTier`, `LazyConnectOutcome`, `ensure_connected`,
    `try_lazy_connect`, `resolve_unregistered`, `disabled_decline`,
    `missing_tool_decline`, `unknown_server_decline`, `server_name_of`, and
    the `available` module;
  - the connected set `ActiveServers`, `ActiveServer`, `install_server`,
    `drop_server` and the `active` module;
  - `roster` (`ServerRow` now comes from `McpScopes::rows`/`scope_rows`, its
    `target` field removed), `connect_client`, `record_last_seen`;
  - the last-seen cache `McpToolCache` and `InMemoryMcpToolCache`;
  - the public clients and proxy: `HttpClient` (the `McpHttpClient`
    re-export), `McpClient`, `McpToolDef`, `StdioClient`, `McpTool`, and the
    `client`, `stdio` and `tool` modules — all crate-private now;
  - `entanglement_core::parse_tool_def`. Core's remaining MCP mechanism
    re-exports (`McpHttpClient`, `McpToolDef`, `list_tools_paginated`,
    `server_request_reply`, `is_response`, `jsonrpc_payload`) are
    `#[doc(hidden)]` runtime plumbing — not a supported attach route: a
    client built from them never reaches a session;
  - `DiscoverySurface::mcp_avail`, `DiscoverySurface::mcp_active` and
    `DiscoverySurface::http` (an `McpScopes` carries its own endpoint pool);
  - the example `mcp_http.rs` (now `mcp_scopes.rs`).
- **New:** `McpScopes::connect(&scope, server)` (connect one server now,
  returning its tool names), `McpScopes::evict_server(key, server)` (drop
  one server's connection, the scope's others kept),
  `McpScopes::scope_rows(&scope)` (rows without a session),
  `mcp::clash_warnings(&servers)`, `mcp::usable_server_names(&servers)` and
  `mcp::names_clash(a, b)` — what a head that manages servers live needs.
- **Changed:**
  - `McpScopes::rows(session)` returns `Vec<ServerRow>` — empty for a
    session the resolver leaves out — instead of `Option`; `ServerRow.tools`
    is `Vec<ServerTool>` (`name` + the tool's own `description`).
  - A session the resolver leaves out, and every session of an executor
    with no `mcp_scopes`, sees **no** MCP server (it used to fall back to
    the global roster).
  - A `disabled` server is no server at all to the model: a call to it
    answers "no MCP server named …" (was "disabled by configuration").
  - A failed connect answers "MCP server `<name>` connect failed: …" and
    starts no cooldown — the next call simply tries again.
  - `list_mcp` lists tool names for a connected server only (no last-seen
    list), and a script's `mcp::<server>::<tool>` namespaces cover the
    servers connected at its launch. The launch connects (within half the
    run's budget) the servers the script — and the `lib.rhai` of each skill
    it calls — names, so a skill library wrapping an MCP tool keeps working;
    a server it could not connect makes the script's error name
    `mcp_tools {"name": "<server>"}`. A script's MCP resolution is cut at
    its budget like any nested call; the detached, shared script connect
    (#831) is gone.
  - An `mcp__*` tool's capabilities reach a `PermissionResolver` in
    `ResolveCtx::capabilities`, since a scope's tools are not in the
    shared registry the resolver reads.
- **Replacing the global roster** (single-user): one scope for every
  session over your config map — and for live add/remove, change what the
  resolver returns and call `evict_server(key, server)` (or
  `evict_scope(key)` for a wholesale change):

  ```rust
  let configs = Arc::new(Mutex::new(user_config.mcp.clone()));
  let resolver: McpScopeResolver = {
      let (configs, tokens) = (configs.clone(), tokens.clone());
      Arc::new(move |_| Some(McpScope {
          key: "local".into(),
          servers: configs.lock().unwrap().clone(),
          token_store: Some(tokens.clone()),
      }))
  };
  let scopes = McpScopes::new(resolver, http.clone(), catalog.key_envs());
  executor_builder = executor_builder.mcp_scopes(scopes.clone());
  ```

- **Replacing a hand-built `HttpClient` + `McpTool`** (per tenant): put the
  tenant's server in its scope — per-tenant `headers` on the
  `McpServerConfig`, or an `oauth:` block plus a `user_scoped` credential
  slice — and let the scope connect it. A registry you rebuilt or mutated
  per user is no longer needed: `evict_scope(user)` after the user's server
  rows change.
- **`skutter`:** one scope over the `mcp:` map (`skutter::mcp::LocalMcp`);
  `/mcp add` connects the server before recording it, `/mcp remove` and
  `/mcp connect|disconnect` drop that server's connection only. The managed
  `mcp-tools.yml` is no longer written or read (`ENTANGLEMENT_STATE_DIR` now
  relocates six files); an old one is inert — delete it. `inspect mcp`
  lists no last-seen tools, and a server a name clash knocks out only in its
  warning line.
