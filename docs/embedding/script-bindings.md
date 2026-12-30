# §4a — Script bindings & libraries

> Part of the [embedding guide](../embedding.md).

A `script` run reaches nothing outside the sandbox on its own. Your
functions reach it in two layers:

- **Bindings** (#1021, [ADR-0272](../adr/0272-embedder-script-bindings.md))
  — the base set of global functions, typed Rust closures:
  `kb::page_read(path).await`. Only bindings touch the outside world, and
  each call is graded like a tool call.
- **Libraries** (#1020, [ADR-0271](../adr/0271-named-script-libraries.md))
  — Rune source composing bindings: `pages::title(path).await`. A library
  call is script code; only the bindings it calls are graded.

What the engine does with them:
[script bindings](../architecture/gates/script-bindings.md),
[script libraries](../architecture/gates/script-libraries.md).

## Declaring a binding set

```rust,ignore
use entanglement_runtime::binding_set::{
    BindingCall, BindingError, BindingFn, BindingSet, BindingSets, BindingType,
};
use entanglement_runtime::capability::Capability;

let pool = db_pool.clone();
let kb = BindingSet::new("kb", "Knowledge-base pages")
    .function(
        BindingFn::new("page_read", move |call: BindingCall| {
            let pool = pool.clone();                  // your state, captured
            async move {
                let tenant = call.tenant().ok_or_else(|| BindingError::denied("no tenant"))?;
                let path = call.arg("path").and_then(|v| v.as_str()).unwrap_or_default();
                let page = pool.read_page(tenant, path).await?;   // anyhow → tool_error
                Ok(serde_json::json!({ "markdown": page.markdown, "tags": page.tags }))
            }
        })
        .param("path", BindingType::String, "the page path, `/`-separated")
        .returns(BindingType::Map)
        .capabilities(&[Capability::Read])
        .scope_param("path")                          // rules: kb::page_read(private/*)
        .doc("Read one page: its markdown and tags.")
        .example(r#"let page = kb::page_read("/docs/setup").await?;"#),
    )
    .function(
        BindingFn::new("slug", |call: BindingCall| async move {
            let title = call.arg("title").and_then(|v| v.as_str()).unwrap_or_default();
            Ok(title.to_lowercase().replace(' ', "-").into())
        })
        .param("title", BindingType::String, "")
        .returns(BindingType::String)
        .pure(),       // no I/O: never graded (so no capabilities/scope_param)
    );

let engine = Engine::builder(llm, tools, resolver, sink)
    .binding_sets(BindingSets::new(vec![kb, admin])?.with_defaults(&["kb"])?)
    .build()?;
```

- **Script off**: with `.script(false)` (#1029) a builder that also sets
  `binding_sets` fails to build (`ConfigError::Conflicting`) — bindings
  have no caller without the `script` tool.
- **Types** are `string int float bool list map json` (`null` as a return
  only). A script passing another type gets `Err(e)` with `e.code ==
  "invalid"` before your handler runs; `call.args` holds each argument by
  name, already of its type (an `int` for a `float` becomes one, and so
  does an integer your handler returns for a `float`). A wrong argument
  *count* is different: it is a Rune arity error that ends the run, not a
  catchable `invalid`. At most five parameters — put optional ones in a
  trailing `map`.
- **Errors**: return `BindingError::invalid/denied/failed(msg)`; the script
  sees that code (`failed` is `tool_error`). An `anyhow::Error` converts to
  `failed` with its context chain. A value of another type than `returns`
  declares is a `tool_error` too.
- **Grading**: a non-pure binding is graded under its path (`kb::page_read`)
  and its capabilities (default `write`, fail closed) — your
  `PermissionResolver` and mode rules see `tool == "kb::page_read"`; a rule
  `deny: [kb::page_edit]` refuses it (`Err(denied)`), `prompt:
  [kb::page_edit]` parks a card whose tool is `kb::page_edit (script)`. The handler's
  `call.session` is the calling session; `call.tenant()` its `{tenant}:`
  prefix (`SessionId::tenant`). `call.request_id` is
  `<script call id>:script:<path>` — not unique per call: it names the
  script call and the binding, the same for every call of that binding in
  one run. The dispatch hands your resolver the run's registry snapshot in
  `ResolveCtx::tools` and the binding's capabilities in
  `ResolveCtx::capabilities` — the binding is in no shared registry. A
  `pure` binding runs in the script — never graded or parked, so a rule
  naming it is logged once and ignored; declare only I/O-free helpers pure.
- **The launch is graded first**: a binding runs only inside a `script`
  run, and the `script` launch grades as `read` + `write` + `exec` — except
  in a mode whose own rules deny the `write` or `exec` class (the built-in
  `research` and `plan`), where it is read-graded: graded as `read`, run
  Ask per command, never force-allowed, and read-confined for the run (after
  a switch to a mode that does not read-grade, only a `Read` binding runs)
  ([ADR-0273](../adr/0273-read-graded-script-launch-and-model-only-repeat.md)).
  There a `Read` binding runs and a `Write` one is a catchable
  `Err(denied)`. An agent with `disallowed_tools: [write]` (or `exec`)
  still refuses every launch in a mode that lets scripts write (`build`,
  `auto`) — whatever the bindings declare.
- **Cancellation**: a `Stop` drops a foreground run's future, and with it
  your handler's future mid-`.await` — write handlers cancel-safe (no
  half-applied write that only a later line would complete).
- **Names**: the set name is the module path (`kb`, `kb::admin`) — lowercase
  identifiers, not a built-in module (`http`, `mcp`, `json`, `fs`, `host`,
  `process`, …). `BindingSets::new` returns `Err` for anything a script
  could not call. Every set's root becomes a name no script library may take.
  A binding clashing with a tool's `ScriptBinding` or a host namespace
  function (same path or a module prefix), or a graded one named like a
  registered tool, is skipped per run with a one-time warning.

## Per-session selection

The engine's sets are fixed; which ones a session gets is the policy
snapshot's ([§4 session policy](tool-execution.md#session-policy)):

```rust,ignore
.session_policy(Arc::new(move |ctx: &PolicyContext| SessionPolicy {
    binding_sets: tenants.is_admin(&ctx.session)
        .then(|| vec!["kb".into(), "admin".into()]),        // None: the defaults
    script_libraries: tenants.libraries(&ctx.session),
    ..SessionPolicy::default()
}))
```

A `refresh` of the session reaches its next script launch; the selection is
part of the `PolicyChanged` fingerprint.

## What the model sees

`list_skills` lists the session's binding sets with each signature, doc,
parameter notes and examples, then its libraries:

```text
Script bindings (call <module>::<fn>(...).await from a script run; ...):
  kb — Knowledge-base pages
    kb::page_read(path: string).await -> map
        Read one page: its markdown and tags.
        path: the page path, `/`-separated
        e.g. let page = kb::page_read("/docs/setup").await?;
    kb::slug(title: string).await -> string (pure)
```

The `script` tool spec itself never changes per session (prompt cache).
The long-form scripting guide is a skill the runtime ships as data — serve
it, with your sets rendered in full and your own addendum:

```rust,ignore
use entanglement_runtime::script::ScriptGuide;
let guide = ScriptGuide::for_tools(&tools.read().unwrap())
    .http(true) // when you wire an `http_gate`
    .binding_sets(sets.describe())
    .addendum("## Our modules\n\n…")
    .skill(); // `script::guide_skill(&guide)`: a `SkillMeta` named `script`
registry.insert(guide); // or serve it per session from your skill resolver
```

Register it only while `script` is on; a same-named skill of yours
overrides it. What it covers and in which order:
[the scripting guide skill](../architecture/gates/script-guide.md). For
other text of your own, `BindingSets::describe()` (serializable
`BindingSetDoc`s) and `BindingFnDoc::signature()` give the same data.

## Libraries on top

```rust,ignore
let prelude = ScriptLibraries::new(vec![ScriptLibrary::new(
    "pages",
    "pub async fn title(path) { kb::page_read(path).await?.markdown.split('\\n').next() }",
)])?;
Engine::builder(..).binding_sets(sets).script_libraries(prelude)
```

A library is source text (no Rune type); per-session libraries come from
`SessionPolicy::script_libraries` — see
[script libraries](../architecture/gates/script-libraries.md).
