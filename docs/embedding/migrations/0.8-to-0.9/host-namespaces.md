# Migration notes — 0.8 → 0.9: host namespaces → binding sets (#1132)

> Part of the [0.8 → 0.9 migration notes](../0.8-to-0.9.md) of the [embedding guide](../../../embedding.md).

## Host script namespaces are removed (#1132)

ADR-0249's host script namespaces are gone, with no shim
([ADR-0278](../../../adr/0278-host-namespaces-removed-binding-sets.md)): embedder binding
sets ([script bindings](../../script-bindings.md),
[ADR-0272](../../../adr/0272-embedder-script-bindings.md)) replace them —
typed parameters, a model-readable listing, a per-session selection by the
session policy. ADR-0249's other parts stay: per-call grading of a
registered tool (`Tool::call_grading`) and per-session skills
(`SessionSkills`, `SkillMeta::new`).

| 0.8 | 0.9 |
| --- | --- |
| `host_ns::{HostNamespace, HostFn, HostFnResolver}` | removed — declare a `binding_set::BindingSet` |
| `ToolExecutorBuilder::host_namespace(ns)` / `EngineBuilder::host_namespace(ns)` | removed — `binding_sets(BindingSets)` on either builder |
| the per-session `HostFnResolver` (`None` hides the namespace) | `SessionPolicy::binding_sets` names the session's sets (`None`: the defaults, `BindingSets::with_defaults`) |
| the script spec's `<host>::<fn>(#{…})` line | removed; the `script` spec's `<module>::<fn>(...)` line covers binding sets |
| `host_ns::{ScriptBinding, ScriptArg}` (a tool's own script bindings; 0.9-dev added `ScriptCommand`) | moved to `tool_binding::{ScriptBinding, ScriptArg, ScriptCommand}` |

Two 0.9-dev additions went with them and were never released:
`ScriptGuide::host_namespaces(bool)` and its `## Host namespaces` section
(#1022; `ScriptGuide::binding_sets(sets.describe())` renders the sets in
full) and the `"host_namespace"` kind in
`ToolExecutorBuilder::script_conflicts()` (#1029).

## Converting one namespace

0.8 — one envelope tool, a namespace over it, a resolver per session:

```rust,ignore
let ns = HostNamespace {
    name: "kb".into(),
    tool: "invoke".into(),                       // a registered tool
    resolver: Arc::new(|session| Some(vec![
        HostFn { name: "page_read".into(), description: "Read one page.".into() },
        HostFn { name: "page_edit".into(), description: "Edit one page.".into() },
    ])),
};
builder.host_namespace(ns);
// script (Rhai): kb::page_read(#{path: "/a"})  →  invoke {"tool": "page_read", "args": {"path": "/a"}}
// graded as whatever `invoke`'s `call_grading` names (`page_read`)
```

0.9 — one binding set; each function is its own typed handler:

```rust,ignore
let hub = hub.clone();
let kb = BindingSet::new("kb", "Knowledge-base pages")
    .function(
        BindingFn::new("page_read", {
            let hub = hub.clone();
            move |call: BindingCall| {
                let hub = hub.clone();
                async move { Ok(hub.call("page_read", Value::Object(call.args.clone())).await?) }
            }
        })
        .param("path", BindingType::String, "the page path")
        .capabilities(&[Capability::Read])
        .doc("Read one page."),
    )
    .function(
        BindingFn::new("page_edit", move |call: BindingCall| {
            let hub = hub.clone();
            async move { Ok(hub.call("page_edit", Value::Object(call.args.clone())).await?) }
        })
        .param("path", BindingType::String, "the page path")
        .param("markdown", BindingType::String, "the new body")
        .scope_param("path")
        .doc("Edit one page."),
    );
builder.binding_sets(BindingSets::new(vec![kb])?);
// script: kb::page_read("/a").await
```

What changes for the rest of the wiring:

- **Names** must be lowercase identifiers: `BindingSets::new` refuses
  `page-edit`, which a `HostFn` name used to reach as `page_edit` (0.8
  mapped it with `rhai_ident`). Name the function `page_edit` and let the handler
  call the backend's `page-edit`.
- **Calls** take positional typed arguments (`kb::page_read("/a")`), not
  one `#{…}` map; put optional parameters in a trailing `map` parameter.
- **Grading**: a binding is graded under its path and declared
  capabilities (default `write`, fail closed) — mode rules and resolvers
  name `kb::page_read`, a card's tool is `kb::page_read (script)`, a
  `scope_param` keys `kb::page_edit(private/*)` rules and grants. A rule
  that named the `call_grading` target (`page_read`) names the path now.
- **Per session**: replace the `HostFnResolver` with the session policy's
  `binding_sets` selection; the set's functions are fixed, the selection
  per session is not. A function only some sessions may call goes in its
  own set.
- **The envelope tool** can stay registered for direct model calls — its
  `call_grading` still grades each call as its target (ADR-0249) — or be
  dropped when only scripts used it.
- **Pure helpers** (no I/O) become `.pure()` functions: never graded.
