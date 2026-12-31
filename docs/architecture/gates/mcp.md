# Gates & host tools §10 — MCP client: transports, OAuth, scopes & proxy

> Part of the [gates & host tools module](../gates-and-host-tools.md) of the [architecture overview](../../architecture.md).

## 10. MCP client — external tool servers — [ADR-0067](../../adr/archive/0067-mcp-client-as-runtime-tool-provider.md) (#198)

Attach any external [MCP](https://modelcontextprotocol.io) tool server as a
**runtime-side tool provider**, with **no core change**. Since the `Tool` trait +
`ToolRegistry` live in the runtime (§ADR-0059), an external tool is the same shape
as a host tool: a `dyn Tool` with a name, description, and `inputSchema`. The one
attach route is a session's **MCP scope** (`mcp::McpScopes`, below, #941): the
client (`entanglement-runtime::mcp`) connects a scope's server on first use,
discovers its tools, and overlays them onto that session's dispatch snapshot —
so they ride the `ToolExec`/`ToolResult` round-trip (execution) unchanged,
graded by the same permission modes as `read`/`bash`. Their schemas are **never advertised**
([ADR-0226](../../adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md)): the model lists servers with `list_mcp`, reads one server's catalog with
`mcp_tools`, and calls through the `mcp(server, tool, args)` envelope.

- **Transport (`mcp::client::McpClient`, crate-private since #941):** an enum
  over two concrete transports, chosen per server by the `command` XOR `url`
  config (`McpServerConfig::transport`, §ADR-0080/#312). `McpTool`
  holds an `Arc<McpClient>` and only calls `list_tools`/`call_tool`, so it adapts
  whichever backs a server. Both share the handshake (`initialize` +
  `notifications/initialized`) then `tools/list` (discovery) / `tools/call`
  (execution) and the JSON-RPC result/error split (`client::jsonrpc_payload`).
  Discovery is **paginated** (#727, `list_tools_paginated`): `nextCursor` is
  followed until absent/empty, capped at 100 pages so a server whose cursor
  loops fails the connect with a clear error instead of hanging it. A
  **server-initiated request** is answered rather than dropped
  (`server_request_reply`): `ping` gets the spec's empty result, anything else
  `-32601`; and a message carrying a `method` is never taken for a response,
  since each side numbers its ids independently and a server `ping` may reuse
  an id the client has in flight. No client-side keepalive ping is sent.
  stdio keeps a flat **60 s** per-request timeout so a hung subprocess can't
  park a turn; HTTP's per-request bound is now the shared endpoint pool's own
  ([config & live](mcp-config-and-live.md), [ADR-0157](../../adr/archive/0157-mcp-http-transport-shares-the-endpoint-pool.md)).
  - **stdio (`mcp::stdio::StdioClient`, #198):** one JSON-RPC 2.0 session over the
    spawned subprocess's stdio, newline-delimited frames. A background reader task
    demultiplexes responses to callers by JSON-RPC `id`; notifications are dropped,
    a server request (`ping`) is answered on stdin from its own task (so a full
    stdin pipe can never stall the stdout drain), and on EOF the reader **drains all pending requests with an error** so a crashed
    server can't hang a caller. The subprocess is held for the client's lifetime
    (`kill_on_drop`); keeping the registered tools alive keeps the server alive.
    The child env is the inherited environment **minus the provider API-key
    vars** (`catalog.key_envs()`, the same #164 scrub `bash` applies —
    #472, [ADR-0124](../../adr/archive/0124-wire-refused-mcp-mutation-and-stdio-key-scrub.md));
    an explicit per-server `env:` entry naming a key still wins, since writing
    it into the server's own config block is deliberate consent.
    Tokio process + `serde_json` only.
  - **streamable HTTP (`McpHttpClient`, #312, in every build since #942):**
    a remote server over `POST <url>` — the streamable-HTTP transport.
    Each request is a discrete `POST` with `Accept: application/json,
    text/event-stream`; the server answers with a lone JSON body **or** an SSE
    stream (drained until the event whose JSON-RPC `id` matches; a `ping`
    request met on that stream is answered with its own `POST` that
    deliberately bypasses the endpoint pool — the drain still holds the
    endpoint's concurrency permit, so a pooled reply could deadlock under a cap
    of 1 — best-effort, 10 s bound, failures only logged). Static per-server
    `headers` (e.g. `Authorization: Bearer …`) authenticate every request,
    each value sent **verbatim** — the library never expands a `${VAR}`
    from the process env (#1124,
    [ADR-0276](../../adr/0276-mcp-header-values-are-literal.md)), so an
    embedder's tenant-built value cannot pull a server secret onto the wire.
    `skutter` resolves `${VAR}` in its own `mcp:` servers' header values
    (user and project `config.yml` layers, a TUI `/mcp add`) from its env
    when it builds the scope, so a token stays out of the config file;
    naming a provider secret there sends its live value to the configured
    server — the user's consent, since the config file is trusted and
    enabling a server is consent
    ([ADR-0047](../../adr/archive/0047-local-trust-boundary.md)), same as the stdio
    transport's `env:` block. Header and `env:` *values* are
    `secrecy::SecretString`s (`McpServerConfig`, `Transport`, skutter's
    `McpServerSpec`, #997): `Debug` prints only their names, they are exposed
    only when the request headers are built (each marked sensitive) or the
    child env is set, and `serialize_with = "secret::serialize_exposed"`
    persists them (`config.yml` on a live `/mcp add`) in the unchanged shape. An `Mcp-Session-Id`
    handed back on `initialize` is echoed on every later request
    (and the negotiated `MCP-Protocol-Version`). Since
    [ADR-0153](../../adr/archive/0153-mcp-server-oauth.md) the transport itself lives in
    **`entanglement-provider::mcp`** (as `McpHttpClient`) and is reached through
    core's re-export — mechanism in the leaf
    crate, policy (config, registry, permissions, the `TokenStore` seam — in
    memory by default; `skutter`'s `mcp-tokens.yml`, #966 — the browser
    launch) in the runtime. The runtime therefore names no `reqwest` of its own;
    `reqwest` rides in via core→provider exactly as ADR-0025's lean gate
    already sanctions, so the HTTP path costs no feature gate (the old
    `mcp-http` feature is gone, #942). The runtime no longer re-exports it as
    `mcp::HttpClient` (#941): an embedder hands a scope the server's config,
    never a client it built. Every request rides the **shared per-endpoint pool** (✅ #559,
    [ADR-0157](../../adr/archive/0157-mcp-http-transport-shares-the-endpoint-pool.md)) —
    `connect`/`connect_authenticated` take the caller's `entanglement_provider::
    HttpClient` (re-exported from core alongside `McpHttpClient` so the
    `--no-default-features` build still names no direct provider dependency), and
    every `POST` goes through `HttpClient::execute_with_retry` exactly like the
    LLM wire clients — the same connection pool, rate limiter (at the
    client's default limits) and 429/`Retry-After` handling, keyed by the
    server's own URL so it gets its own limiter.
  - **OAuth (✅ [ADR-0153](../../adr/archive/0153-mcp-server-oauth.md)):** a server entry may
    carry an optional `oauth:` block. Present — *even empty* — it switches that
    server from static-header auth to a browser-obtained bearer token, since most
    remote MCP servers are OAuth-protected and issue no pre-registered
    `client_id`. Endpoints come from **RFC 9728** protected-resource metadata (off
    the `401` `WWW-Authenticate: resource_metadata` pointer, else the well-known
    path) chained into **RFC 8414** authorization-server metadata; a client is
    minted on the fly by **RFC 7591** dynamic client registration as a *public*
    client (`token_endpoint_auth_method: none`), so a URL alone suffices. **PKCE
    S256** is mandatory and the only method offered. Every field in the block is an
    override; setting `authorization_url` + `token_url` skips discovery entirely.
    The redirect is caught by a one-request loopback listener hand-rolled on
    `tokio::net` (RFC 8252, bound to `127.0.0.1`, mismatched `state` refused
    outright — never `axum`, which must not reach the leaf crate). Credentials
    reach the transport only through the scope's `token_store`
    (`McpScope::token_store`; `mcp::InMemoryTokenStore` keeps them in memory,
    #966). `skutter`
    keeps them in the managed `mcp-tokens.yml` (`state::McpTokenStore`;
    `0600`, atomic + `fd-lock`ed like the
    sibling managed files in the managed-state dir, `ENTANGLEMENT_STATE_DIR`) **together
    with the resolved endpoints and client id**, so a later (lazy) connect skips
    discovery/registration entirely — those run only during an explicit
    `/mcp connect`. Tokens refresh on expiry and once more on a `401`; every
    `Debug` impl in the provider's `oauth` module redacts secrets. A server
    or endpoint URL shows only by origin (`scheme://host[:port]`) through the
    one redactor `entanglement_provider::secret::redact_url` (#1004) in: every
    OAuth error naming an issuer or endpoint; the `Debug` of `OauthConfig`,
    `StoredAuth`, `Endpoints`, `PendingWebAuthorization`, the runtime's
    `McpServerConfig` and skutter's `McpServerSpec`/`/mcp add`; and
    `skutter inspect config`'s MCP server lines. reqwest's own error text
    carries the full URL, so the OAuth requests and the MCP HTTP transport
    (its requests, the retry ladder's log, body/SSE read errors and `ping`
    replies) drop it (`without_url`) and name the server instead. A password
    with an unescaped `/`, `\`, `?` or `#` ends the authority early, so an `@`
    past the authority that does not directly follow a `/` or `\`, or that
    follows a `?` or `#` anywhere before it (`https://admin:pw/x@host`,
    `https://u:pw#/@host`, but also `?user=a@b`), makes the shown URL fall
    back to `<unparseable url>`; `https://host/@owner/mcp` still shows
    `https://host`.
    Discovery is unaffected: it builds on the host `url::Url` parses, the
    one the transport reaches anyway, and its fetch errors name the
    well-known candidate (`<origin>/.well-known/<suffix>`, the path-aware
    form marked `[/…]`), never the MCP path. A server URL's userinfo
    credentials are never sent to OAuth discovery (reqwest would send them as
    `Basic` auth to every well-known URL), so a host whose `.well-known` paths
    need that URL Basic auth fails discovery. A pre-issued
    `oauth.client_secret` is a `secrecy::SecretString` end to end (`OauthConfig`, `ClientRegistration`,
    `StoredAuth`, `PendingWebAuthorization`, #996), and so are the
    `TokenSet` access/refresh tokens and what `AccessTokenSource` returns
    (#997): exposed only for HTTP client authentication, the bearer header
    and by the one `serialize_with` (`entanglement_provider::secret`, re-exported
    as `entanglement_core::secret`) that persists them (`config.yml` on a live
    `/mcp add`, the token store, the web flow's pending entry) — the on-disk
    shape is unchanged. Driven by the trusted-only, **wire-refused**
    `CodingMsg::McpAuth { name, action: Connect|Check|Disconnect }` →
    `CodingEvent::McpAuthChanged` (`skutter`'s coding protocol, #939; a forged connect would open a browser and mint a
    durable credential; even `Check` mutates state by refreshing), answered by the
    same `skutter::mcp::spawn_mcp_responder` that answers `McpList` (the flows are
    `skutter::mcp::oauth_ops`, #932) — each op detached, since
    a connect parks up to five minutes on the browser. Startup **never** opens a
    browser: an unauthenticated OAuth server is skipped non-fatally and reported as
    `needs auth` in `/mcp list`. TUI: `/mcp connect|check|disconnect <name>` plus
    `c`/`t` on the panel's highlighted row; the authorize URL is always rendered as
    transcript content (never a toast) so a headless/SSH session can copy it when
    the browser launch fails. `/mcp disconnect` attempts RFC 7009 revocation when
    advertised, then deletes locally regardless. `/mcp connect` only ever works
    for a server whose deployment actually exposes RFC 9728/8414 discovery — a
    server that issues static bearer tokens has no such endpoints, so the flow
    can never complete no matter what the `oauth:` block contains; `connect`'s
    error says so and points at static `headers:` + the managed `.env` instead
    (#561). **Device-code flow (✅ [ADR-0182](../../adr/archive/0182-mcp-oauth-device-code-flow-and-closed-refresh-race.md),
    #631):** `/mcp connect <name> --device-code` runs RFC 8628 instead — no
    browser, no loopback listener. `DeviceFlow` shares discovery/DCR with the
    browser flow (registration now declares an explicit `grant_types`, e.g.
    `["urn:ietf:params:oauth:grant-type:device_code", "refresh_token"]`, with no
    `redirect_uri`) and polls the token endpoint
    (`grant_type=urn:ietf:params:oauth:grant-type:device_code`) honoring
    `authorization_pending`/`slow_down` until the user finishes elsewhere —
    `McpAuthChanged`'s interim event carries a `user_code` alongside
    `authorize_url` (the plain `verification_uri`) for every head to render. The
    **cross-process refresh race** ADR-0153 accepted for v1 is closed the same
    ADR: `TokenStore::with_exclusive` lets `skutter`'s `McpTokenStore` hold its file lock for
    the whole load→refresh→save section instead of just the write, so two
    `skutter` instances can no longer both redeem the same rotating refresh
    token — a losing racer picks up the winner's already-refreshed token instead
    of failing. **Web-redirect flow (✅ [ADR-0187](../../adr/archive/0187-mcp-oauth-web-redirect-flow-for-embedders.md),
    #684):** a server-side web embedder can't use either in-tree flow — the
    loopback listener is CLI-shaped and device-code trades UX for it — so
    `provider::oauth::web::WebFlow` prepares the same authorization-code +
    PKCE request against the *embedder's own* HTTPS callback URI: `begin`
    shares discovery/DCR/PKCE with the browser flow (via the extracted
    `flow::prepare` helper; the DCR `client_name` is caller-supplied so the
    consent screen names the embedder's product) but binds nothing and never
    blocks; the returned `PendingWebAuthorization` is **serde-serializable**
    plain data (a multi-replica embedder round-trips it through its shared
    store between the two callback requests — it briefly holds the PKCE
    verifier and any `client_secret`, accepted because `StoredAuth` persists
    strictly more; `Debug` still redacts both), and `complete(code, state)`
    verifies `state` before any network I/O, then exchanges and returns the
    `StoredAuth` the embedder saves into its per-user `UserTokenStore`
    (ADR-0184). The runtime/TUI never drive it; core deliberately does not
    re-export it (embedder-facing, like `user_store`).
- **Scopes — the one attach route (✅ [ADR-0188](../../adr/archive/0188-session-keyed-per-user-mcp-scopes.md),
  #684, #941):** `mcp::McpScopes` gives every session its MCP server *set* and
  credentials with no user identity in the runtime (ADR-0181): an
  embedder-supplied `McpScopeResolver` maps a `SessionId` to an
  `McpScope { key, servers, token_store }` — the key an opaque string derived
  from its own user identity, the servers the config `mcp:` shape (capability
  hints and `oauth:` blocks included), the store typically
  `user_scoped(store, user)`. A single-user head answers every session with
  the same scope (`skutter::mcp::LocalMcp`); a multi-user one answers per
  user; a session the resolver leaves out (`None`, or no `McpScopes` wired at
  all) sees **no** MCP server. Under an executor the scope is read from the
  session's policy snapshot — the resolver asked once at its start, or a
  `session_policy`'s `mcp` field — until a refresh marks it stale
  ([session policy](session-policy.md), #1045). There is no process-global roster, no
  hand-registered `McpTool`, no public client to build (#941). A session's
  `mcp__*` namespace is entirely scope-owned — `list_mcp`/`mcp_tools` resolve
  through the scope (`McpScopes::rows`, `overlay_registry_for_call`,
  [ADR-0226](../../adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md))
  and any other `mcp__*` entry is stripped from every dispatch snapshot
  (`overlay_registry_for_call`, applied in the executor's detached task before
  `dispatch`; a script binding resolves through the same call, its wait
  bounded by the script's budget) — which is what keeps same-named servers
  (user A's `kb`, user B's `kb`) unambiguous behind unchanged
  `mcp__<server>__<tool>` names. Connections are lazy, cached per
  `(scope key, server)` with the #556 double-checked guard, and live for the
  process lifetime; eviction is the embedder's explicit `evict_scope` (logout,
  a changed server set or credential) or `evict_server(key, server)` (one
  server's change) — an eviction bumps the scope's (or the server's)
  generation, so a connect begun before it never caches after it.
  `prewarm(&session)` between `Spawn` and the first prompt connects the
  scope's servers so `list_mcp` already shows their tools (optional —
  `mcp_tools` and dispatch connect lazily anyway); `connect(&scope, server)`
  connects one server now and returns its tool names (a head's live add or
  re-authorization); `scope_rows(&scope)` lists a scope without a session
  (a head's own `/mcp` panel; each `ServerRow` carries a connected server's
  tools as `ServerTool { name, description }`); `clash_warnings(&servers)`
  names the servers a tool-name clash knocks out (below) and
  `usable_server_names(&servers)` the ones a scope keeps. A `disabled` server is never listed or
  connected — to the model it is no server at all. An `oauth:` server with no
  stored credential in the scope's slice fails as a clean auth-required
  *tool error* before any connect — the embedder's cue to run its OAuth flow;
  any other connect failure is a `MCP server `<name>` connect failed: …` tool
  error and a later call simply tries again.
- **Proxy (`mcp::tool::McpTool`, crate-private):** adapts one remote tool. `schema()` returns the
  server's `inputSchema` verbatim; `run()` JSON-decodes the model's input to the
  `arguments` object, checks it against the schema's top-level `required` array
  before ever contacting the server — a missing field bails with `` tool `name`
  requires parameter `field` `` instead of a cryptic server-side JSON-RPC error
  (#594) — then calls `tools/call` and maps the result (`mcp::result`, #727):
  text blocks fold into a text part (32 KiB-capped like every host tool), a
  `resource`'s text renders under a `[resource <uri> (<mime>)]` header and a
  `resource_link` as a `[resource link: name <uri> (mime) — description]`
  line; `structuredContent` is rendered as JSON only when no text block
  carried the answer.
  **Binary is never inlined**: `image`, `audio` and a `resource` `blob` all
  become `[binary omitted: <mime>, <size>, uri=<uri>]` (uri only when the
  block has one; size computed from the base64 length without decoding,
  `size unknown` for malformed base64) —
  never an image `ContentPart`. WHY: binary through MCP bloats the context,
  and a part the provider rejects is replayed on every later request (and on
  resume), poisoning the session; an agent that needs the bytes fetches them
  through a script's `http` module or `web_fetch` instead. `isError: true` sets
  `ToolRun::is_error`, so the call
  reaches `OutEvent::ToolOutput`/hooks with the structured `is_error` flag
  ([ADR-0176](../../adr/archive/0176-structured-tool-result-is-error-and-duration-fields.md));
  the `MCP tool reported an error:` text prefix stays, since no provider wire
  carries `is_error` to the model.
  Registered (dispatch) name **`mcp__<server>__<tool>`** — never advertised
  ([ADR-0226](../../adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md)) —
  with every character outside `[A-Za-z0-9_-]` mapped to `_` by the one
  shared rule (`mcp_tool_name`) that both core's `mcp` unwrap and the
  runtime's registration use, so `my.docs` registers as `mcp__my_docs__…`.
  A tool's owning server is resolved by the longest matching sanitized
  `mcp__<server>__` prefix (`mcp::tool::owning_server`), never a split on
  `__`; mode rules and the `/mcp` panel's `d` deny build their
  `mcp__<server>__*` pattern from the same spelling. Two server names that
  sanitize identically (`my.docs` / `my_docs`) or whose prefixes nest (`a` /
  `a__b`) would make tool names and such patterns ambiguous (`mcp::names_clash`),
  so a scope keeps only the first non-disabled one by name and skips the
  later (`mcp::clash_warnings` names it; `skutter` shows that as a startup
  config warning and refuses a clashing live `/mcp add` with an `McpChanged`
  carrying `error`).
  Governed by the same session permission mode as any host tool — there is
  no more agent tool mask to opt an MCP tool into or out of
  ([ADR-0207](../../adr/archive/0207-permission-modes-replace-agent-borne-authority.md)
  retired the `tools:`/`disallowed_tools:` wildcard pattern this row used to
  describe, ADR-0148 with it); a mode rule names one MCP tool exactly
  (`mcp__<server>__<tool>`, optionally scoped) or uses the `*` wildcard —
  mode and ceiling rules have no server-wide `mcp__<server>__*` glob — but
  there is nothing to *admit* separately
  from grading it — every registered tool is reachable by name, mode-graded
  the same as everything else. An MCP tool's capability comes from its
  server's `capabilities:` hint (`read`/`write`/`call` →
  `Read`/`Write`/`Exec`, [config & live](mcp-config-and-live.md)); an
  unannotated tool is `Write` — a deliberate fail-safe, since an external
  server is opaque. A scope's tools live only in the call's overlaid
  registry, never in the shared one, so the dispatch hands every call's
  capabilities and that registry to the resolver itself
  (`ResolveCtx::capabilities`/`tools`, #941, ADR-0272): a `read` class allow reaches a `read`-annotated MCP tool and a mode
  class-denying `write` (`research`) refuses an unannotated one.

---

Previous: [§9 — Lifecycle hooks & pluggable policy seams](hooks-and-seams.md) · Next: [§10 — MCP client: config, live management & lazy connect](mcp-config-and-live.md)
