# 0278. Host script namespaces are removed; binding sets are the embedder's script surface
- Status: Proposed
- Date: 2026-12-31

Amends [ADR-0256](0256-one-advertised-tool-surface.md) §3 and
Consequences (a deep tool reached through "host namespaces"; the #934 guard's
"six host namespaces"), [ADR-0260](0260-native-sandboxed-rhai-scripting.md)
§4 (embedder host namespaces `<ns>::<fn>(#{…})` in the library's surface),
[ADR-0265](0265-embedding-api-and-multi-user.md) §1 (host namespaces in the
builder's setter list) and [ADR-0272](0272-embedder-script-bindings.md)
(Context and §7: the host namespace as a second embedder path and a path
claimant); changes archived
[ADR-0249](archive/0249-in-process-mcp-servers-and-per-session-skills.md)
(#1132, epic #1018).

## Context

ADR-0249 gave an embedder host script namespaces: `<ns>::<fn>(#{…})` over
one registered envelope tool, a per-session `HostFnResolver` listing the
callable names, each call graded as the tool's `call_grading` target.
ADR-0272 then added binding sets: typed Rust functions per module path,
a model-readable signature listing, graded under their own path, selected
per session by the `SessionPolicy`. Two embedder paths into a script did
the same job. Host namespaces were the weaker one (one untyped map
argument, a name-only listing, a grading name that is not the path the
script calls), and every script path rule, conflict check and guide section
had to handle both.

## Decision

1. **Host script namespaces are removed**, with no shim:
   `HostNamespace`, `HostFn`, `HostFnResolver`, the `host_namespace`
   setters on both builders, the spec line and the guide section. An
   embedder's own script functions are binding sets (ADR-0272).
2. **What a script calls is graded under the path it calls.** A binding is
   graded and carded under its path (`kb::page_read (script)`); a rule or
   grant names the path. Only a model's direct call to an envelope tool is
   still graded as its `call_grading` target.
3. **ADR-0249's other parts stay:** per-call grading of a registered tool
   (`Tool::call_grading`) and per-session skills. A tool's own script
   functions (`ScriptBinding`, `ScriptArg`, `ScriptCommand`) move from
   `host_ns` to `tool_binding`, unchanged.

## Consequences

- One embedder path into a script; the path-claim check (ADR-0272 §7) is
  between tool bindings and binding sets only.
- The #934 guard reaches its 300 deep tools through six binding sets.
- Breaking for an embedder with a host namespace: one binding set per
  namespace, positional typed arguments, rules renamed to the path (0.8 →
  0.9 migration notes, [host namespaces → binding
  sets](../embedding/migrations/0.8-to-0.9/host-namespaces.md)).
- A function only some sessions may call goes in its own set; the
  selection is per session, a set's functions are fixed.

## Alternatives considered

- **Keep host namespaces beside binding sets.** Two paths with two grading
  names for the same job, and every path check stays doubled.
- **Re-implement host namespaces as a generated binding set.** A shim that
  keeps the untyped `#{…}` call and the name-only listing alive for no
  embedder that cannot write the set directly.
