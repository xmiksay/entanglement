## Calls: `.await`, `Ok` and `Err`

Every function the host binds is **async** — call it with `.await` — and
resolves to `Ok(value)` or `Err(e)`: handle it with `?` (a top-level `?` on
an `Err` ends the script with that error) or `match`. There is no
try/catch. `e.code` is one of `denied`, `rejected` (a human said no),
`invalid` (bad arguments), `timeout` (cut at the script's budget — whether
it took effect is unknown), `tool_error`, `too_large` (arguments over 64 MiB
of text, or too many un-awaited calls holding big arguments — await calls as
you make them); `e.message` (or `${e}`) says why. Running out of
instructions, memory or time ends the script — no `match` catches that.

Each call passes the same checks as the equivalent direct tool call (the
session's permission mode, the approval rules, argument validation, and any
check the host adds); a refusal is an `Err`. Calls run one at a time.
A value passed to a bound function is **moved** into the call: use the
same variable again afterwards and that call fails (`the value holds a
value that cannot be inspected`) — pass `x.clone()` to keep `x`.

The point of a script is to do several calls in **one** round: pass one
call's result straight into the next instead of returning it to yourself.
A nested `script`, the `mcp` envelope and the session tools (`agent`,
`agent_send`, `poll`, `ask_user`, `propose_plan`, `request_mode`,
`update_tasks`, `list_*`, `load_skill`, `mcp_tools`) cannot be called from a
script.

A pure function's error is a plain value too: the format modules return
`Err(message)` on bad input.

```rune
match json::from_string("{\"n\": 1}") {
    Ok(v) => v.n + 1,
    Err(e) => `bad input: ${e}`,
}
```
