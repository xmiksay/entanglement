# Migration notes — 0.7 → 0.8: Cargo features match embedder use (#942)

> Part of the [0.7 → 0.8 migration notes](../0.7-to-0.8.md) of the [embedding guide](../../../embedding.md).

## Cargo features match embedder use (#942)

The streamable-HTTP MCP transport and its OAuth bearer are in every
`entanglement-runtime` build. The transport already lived in
`entanglement-provider`, which core links unconditionally, so the gate only
decided whether the runtime compiled its few HTTP-MCP lines in; it saved no
dependency. `entanglement-runtime` now has one feature, `provider`
(default), which adds the throttle relay. Exactly two sets are supported and
gated by `make check-lean` (dependency tree + `clippy --all-targets`):

| set | who builds it |
| --- | --- |
| default (`provider`) | `skutter`; site (`default-features = false, features = ["provider"]` is the same set) |
| `--no-default-features` | nexial |

- **Removed feature:** `mcp-http`. `default` is now `["provider"]`. A
  manifest that names it fails to resolve, so drop it from `features`:
  site's `features = ["mcp-http", "provider"]` becomes `features =
  ["provider"]` (or the default set), nexial's `features = ["mcp-http"]`
  becomes no `features` list.
- **Changed behaviour:** a `url:` server in a scope never fails to connect
  with "compiled without the `mcp-http` feature" any more; every build
  speaks HTTP.
- **Unchanged:** the MCP config shape, `McpScopes`, the `TokenStore` seam and
  every transport behaviour; `skutter`'s `config.yml` template no longer
  says the HTTP transport needs a build feature.
