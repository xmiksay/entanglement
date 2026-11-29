# Migration notes — 0.7 → 0.8: engine and coding protocols split (#939)

> Part of the [0.7 → 0.8 migration notes](../0.7-to-0.8.md) of the [embedding guide](../../../embedding.md).

## Engine and coding protocols split (#939)

`InMsg`/`OutEvent` carry only the engine protocol. The frames core never
read — it only carried them past its supervisor for `skutter` to answer —
are `skutter`'s own coding extension now (`skutter::protocol`, see
[heads §6](../../../architecture/heads/stdio-and-serve.md#skutters-coding-protocol-extension-939)).

- **Removed from `entanglement_core`:** `InMsg::McpList`, `InMsg::McpAdd`,
  `InMsg::McpRemove`, `InMsg::McpAuth`, `InMsg::ReplayFrom`;
  `OutEvent::McpList`, `OutEvent::McpChanged`, `OutEvent::McpAuthChanged`,
  `OutEvent::History`; the DTOs `McpServerSpec`, `McpServerStatus`,
  `McpAction`, `McpAuthAction`, `McpAuthStatus`; the emitters
  `Holly::emit_history`, `emit_mcp_list`, `emit_mcp_changed`,
  `emit_mcp_change_failed`, `emit_mcp_auth_changed`; the `WirePolicy::allow`
  kinds `mcp_add`, `mcp_remove`, `mcp_auth` (now `ConfigError::NotWireAdmittable`).
- **Removed from `entanglement_runtime`:** `mcp::mcp_list` (the roster
  snapshot is `skutter`'s) and `From<McpServerSpec> for mcp::McpServerConfig`.
- **Changed:** `entanglement_core::RETIRED_IN_MSG_KINDS` gains `mcp_list`,
  `mcp_add`, `mcp_remove`, `mcp_auth`, `replay_from`, and
  `RETIRED_OUT_EVENT_KINDS` gains `mcp_list`, `mcp_changed`,
  `mcp_auth_changed`, `history`, so a 0.7 log still loads — a 0.7 tap
  persisted every `History` reply, which now reads back as a retired record.
- **Wire clients of `skutter pipe`/`serve`:** the frames keep their JSON
  shape and `kind` tags, `mcp_list` and `replay_from` stay wire-allowed, and
  `mcp_add`/`mcp_remove`/`mcp_auth` stay refused. Two things differ: a reply
  rides its own stream, so it has no fixed order against engine events — a
  client dedupes a `history` snapshot against live events by `seq`, as it
  already had to, since the log trails the live stream; and a `history`
  reply is no longer written to the session log.
- **An embedder** never answered these (site and nexial use none of them):
  one that wants a history query or live MCP management defines its own
  frames in its own head, next to `Holly::send`/`subscribe`, as `skutter`
  does.
