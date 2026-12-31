# 0276. MCP header values are literal; `${VAR}` expansion is `skutter`'s
- Status: Proposed
- Date: 2026-12-31

Amends [ADR-0262](0262-mcp-through-session-scopes.md) §5 (trust) and
changes archived [ADR-0080](archive/0080-mcp-streamable-http-transport.md)
and [ADR-0128](archive/0128-mcp-http-var-header-expansion-leak-surface.md)
(#1124, epic #1018).

## Context

The provider's MCP HTTP transport expanded every `${VAR}` in every header
value from the process environment. ADR-0128 accepted that as a consented
leak: the config file is the user's, so naming a secret there is consent.

Since #941 the config is no longer the only source. An embedder fills a
session's `McpScope` from its own data, and a multi-tenant embedder fills
it from tenant data: a stored bearer token per tenant or user. A tenant
whose token is `${ANTHROPIC_API_KEY}` made the engine send that server
secret to the tenant's own URL. The consent argument does not hold across a
trust boundary, and the library cannot tell which values a trusted party
wrote.

## Decision

1. **The library never expands a header value.** `McpServerConfig.headers`
   and `Transport::Http.headers` go on the wire exactly as given. No
   library crate reads the process env for an MCP header.
2. **Expansion is a head's choice, made where it knows the source.**
   `skutter` resolves `${VAR}` in its `mcp:` servers' header values from
   its env when it builds its one scope. Every such server was configured
   by the local user: the user or project `config.yml` layer (the project
   layer is trusted, ADR-0047) or a TUI `/mcp add`. The MCP admin frames
   are refused on the `pipe`/`serve` wire, so no remote client adds a
   server. The configured set keeps the `${VAR}` form, so a live add/remove
   never writes a resolved secret back to `config.yml`. An unset variable
   still expands to an empty string with a warning.
3. **An embedder resolves its own secrets** before it builds the scope,
   from whatever store it trusts.

## Consequences

- A tenant-supplied value is harmless as a string: it reaches only the
  tenant's own server, unchanged. The #1031 example no longer refuses `${`.
- Breaking for an embedder that relied on the expansion (0.8 → 0.9
  migration notes). There is no opt-in flag to forget to turn off.
- `skutter` users see no change.
- A project-layer `mcp:` header can still name a user env var, unlike
  `http_auth` (user layer only, ADR-0227): follow-up #1127.

## Alternatives considered

- **An `expand_env: bool` or a typed `Literal | FromEnv(var)` header value
  in the library config.** Keeps an env-reading path in the library that an
  embedder must remember to leave off; rejected for the plain rule "the
  library sends what it is given".
- **Refusing `${` in values.** Breaks legitimate literal values and still
  leaves the expansion in place for anything that slips past a filter.
- **An embedder-supplied lookup, as `http_auth` has (#976).** More surface
  than the problem needs: an embedder that builds the value in code can
  resolve it there.
