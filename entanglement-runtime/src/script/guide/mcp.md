## `mcp::<server>::<tool>`

Every MCP tool the session can see is callable as
`mcp::<server>::<tool>(#{arg: value}).await` (`#{}` with no arguments),
graded as the `mcp__<server>__<tool>` tool it is; it resolves to the text
result — `json::from_string` it if it is JSON. Names are mapped to
identifiers: other characters become `_`, a name starting with a digit gets
a `t_` prefix (`2fa` → `t_2fa`), a keyword a `_` suffix (`match` →
`match_`) — `mcp_tools` shows each tool's script name.

A server's functions exist only once it is connected: a script's launch
connects the servers its text (and each library it calls) names, and
`mcp_tools {"name": "<server>"}` connects one too. A server the launch
could not connect has no module — the script's error says so and names the
`mcp_tools` call that connects it (or says why it cannot).

```rune
// search, then read the best hit — one tool call, not two rounds
let hits = json::from_string(mcp::docs::search(#{query: "retry policy"}).await?)?;
let page = mcp::docs::read(#{id: hits[0].id}).await?;
page
```
