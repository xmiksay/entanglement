# Migration notes — 0.7 → 0.8: per-variant wire policy (#937)

> Part of the [0.7 → 0.8 migration notes](../0.7-to-0.8.md) of the [embedding guide](../../../embedding.md).

## Per-variant wire policy (#937)

`Holly::send_from_wire` now admits what `EngineConfig::wire_policy` admits.
The default is the old allowlist (`InMsg::wire_allowed`), so nothing changes
for a head that keeps it. A head that authenticates and gates a trusted-only
frame itself admits that one variant by its `kind` tag — nexial checks
which mode the user may switch to and then relays `set_mode`, which 0.7
always refused with `WireError::Privileged`. See
[protocol §2](../../../architecture/protocol/sessions.md).

```rust
let cfg = EngineConfig {
    wire_policy: WirePolicy::default().allow("set_mode")?,
    ..EngineConfig::default()
};
```

- **New:** `entanglement_core::WirePolicy` (`Default`, `allow(kind) ->
  Result<Self, ConfigError>`, `admits(&InMsg)`); the field
  `EngineConfig::wire_policy`; `ConfigError::NotWireAdmittable(String)` for
  a kind that is unknown, already admitted by default, or `resume` (internal,
  never on a wire).
- **Changed:** `send_from_wire` consults the policy instead of
  `InMsg::wire_allowed` directly; `wire_allowed` stays as the default
  table. An `EngineConfig { .. }` literal that spells out every field adds
  `wire_policy: WirePolicy::default()`; one ending in
  `..EngineConfig::default()` needs nothing. A `match` over `ConfigError`
  gains the `NotWireAdmittable` arm.
- **Unchanged:** `ListSessions`, `ListQuestions`, `ListOperations`,
  `ListPending` and `McpList` stay wire frames (`McpList` as a `skutter`
  frame since #939, [protocol split](protocol-split.md)). #937 first proposed turning
  them into `Holly` methods; that part was dropped, so the `skutter serve`
  reconnect/wake path (ADR-0247), nexial's listing and the
  `ListPending`-after-`Approve` ordering stay as in 0.7.
