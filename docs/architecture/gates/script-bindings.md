# Gates & host tools §8 — Embedder script bindings

> Part of the [gates & host tools module](../gates-and-host-tools.md) of the [architecture overview](../../architecture.md).

Typed Rust functions an embedder supplies as the base set of global script
functions — `kb::page_read(path).await` (`binding_set`, #1021,
[ADR-0272](../../adr/0272-embedder-script-bindings.md)). The rest of the
script surface: [§8 — Script surface](script-surface.md); code composed on
top of them: [§8 — Script libraries](script-libraries.md).

### What a binding is

A `BindingSet` is a module path the embedder declares (`kb`, `kb::admin` —
lowercase identifiers, the root no built-in module or reserved library
name) with a description and its `BindingFn`s. A `BindingFn` is data plus
one async closure:

| part | what | default |
| --- | --- | --- |
| name | a lowercase identifier; the path is `<set>::<name>` | — |
| `param(name, type, doc)` | the next positional parameter, at most five (`MAX_PARAMS`, Rune's native arity) — optional ones go in a trailing `map` | none |
| `returns(type)` | the return type; a value of another type is a `tool_error` | `json` |
| `doc`, `example` | the listing's text | empty |
| `capabilities(..)` | what the mode's class rules grade it as: `read`, `write`, `exec` | `write` (fail closed) |
| `scope_param(name)` | a `string` parameter a `<path>(pattern)` rule and an `Always` grant key on | none |
| `pure()` | run in the script, never graded | graded |
| handler | `Fn(BindingCall) -> Future<Result<serde_json::Value, BindingError>>`, may capture embedder state | — |

Types are language-neutral: `string int float bool list map json`, and
`null` as a return type only (`BindingType`). An `int` given for a `float`
is converted; nothing else is coerced. No Rune type is in the API and `rune`
is not re-exported: `tests/it/no_rune_api.rs` scans every unrestricted
`pub` item of the runtime for a Rune name.

`BindingSets::new(sets)` validates every set up front — a bad name or
signature, a set given twice, a set path that is another set's function
path (`kb` with `admin` beside `kb::admin`) is an `Err` — and puts every set
in the default selection; `with_defaults(&[..])` narrows it.
`binding_sets(..)` on `EngineBuilder` and `ToolExecutorBuilder` installs
them. The sets are fixed for the engine's lifetime; which of them a session
sees is the policy's.

### Selection, per session

`SessionPolicy::binding_sets: Option<Vec<String>>`
([session policy](session-policy.md)): `None` is the engine's default
selection, `Some(names)` exactly those (an unknown name is skipped, logged
once). A script launch reads it, so a refresh reaches the next launch,
never a running one; it is part of the fingerprint.

### A call

| step | graded binding | pure binding |
| --- | --- | --- |
| arguments | checked against the declared types in the script — a mismatch is `Err(invalid)` and nothing leaves the run | the same |
| where it runs | the launch lays a `BindingTool` named by the path over the run's registry snapshot (never the shared registry: no model call and no other session reaches it); the call goes over the bridge to the dispatch seam like any binding | the handler is awaited in the script |
| grading | under the path and the declared capabilities: mode rules, the `PermissionResolver` (every ancestor), grants, `Always`, the unattended collapse; the schema the typed parameters make is validated too | none — never parked, no `NestedCall` |
| reported | a live `NestedCall` with the path as its tool; a card's tool is the path | nothing |
| caller | `BindingCall::session` — the session the run grades as (its successor after a compaction); `tenant()` is its prefix up to the first `:` | the launch's session |
| budget | clamped to the run's remaining time, like any nested call | runs on the run's clock |

The handler's value comes back as a script value (`json` → Rune via serde);
a `BindingError` keeps its code (`invalid`, `denied`, `tool_error`) as the
script's `e.code`. A refusal at the seam has the seam's code (`denied`,
`rejected`, `invalid`, `timeout`). A run limit or `Stop` is no `Err`.

### Paths and collisions

A binding path a tool's own `ScriptBinding` already claims is skipped for
the run (logged once, the tool binding wins); a host namespace function on
a binding's path is skipped. A set's root may share a module with a tool
binding (`kb::fetch` from a tool beside `kb::page_read`). Every set's root
— in every session alike — is a taken script-library name, so `kb::` is
never a library in one session and a binding in another. A library calls a
binding like any script does; only the binding call is graded.

### Listing

`list_skills` lists the session's sets after its skills and before its
libraries: each set's description, each function's signature
(`kb::page_read(path: string).await -> map`, ` (pure)` when pure), its doc,
parameter notes and examples. The advertised `script` spec only names the
`<module>::<fn>(...).await` shape, so it is the same text in every session
(`tests/it/advertising_pin.rs`). `BindingSet::describe()` and
`BindingSets::describe()` give the same as serializable `BindingSetDoc`s;
`BindingFnDoc::signature()` renders the line — the input a generated guide
skill (#1022) needs.
