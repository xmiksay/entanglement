# 0272. Embedder script bindings: typed Rust functions graded at the seam
- Status: Proposed — Amended by ADR-0278
- Date: 2026-12-30

Amends [ADR-0269](0269-rune-script-engine.md) (only registered tools bind
into a script, at their `ScriptBinding` paths; no Rune type in the public
API), [ADR-0270](0270-session-policy-snapshot.md)
(`SessionPolicy::skill_sets` carried, not read) and
[ADR-0271](0271-named-script-libraries.md) (a library composes tool
bindings and host namespaces) (#1021, epic #1018).

## Context

A multi-tenant embedder (a knowledge-base site, an infra console) wants its
own functions in scripts — `kb::page_read(path)` against its DB pool, per
tenant — with explicit, typed hints the model can read. The two existing
ways fit badly: a `Tool` with `script_bindings()` is a static,
`&'static`-typed declaration on a globally registered tool (callable by name
by every session, typed only `Str/Int/Bool/StrList/Map`), and a host
namespace (ADR-0249) is one untyped `#{…}` envelope per tool with a
name-only listing. Exposing native `rune::Module`s was the 0.9 plan until
review: raw modules are hard for the model to discover and would tie
entanglement's semver to Rune's.

## Decision

1. **A binding is data plus a Rust closure.** `binding_set::BindingSet {
   name, description, functions }` — `name` is the module path the
   embedder declares (`kb`, `kb::admin`; lowercase identifiers, root no
   built-in module) — and `BindingFn` (name, typed positional parameters,
   return type, doc, examples, capabilities, optional scope parameter,
   `pure` flag) with an async handler `Fn(BindingCall) ->
   Future<Result<serde_json::Value, BindingError>>` that may capture any
   embedder state. Types are language-neutral: `string int float bool list
   map json` (+ `null` as a return). At most five parameters (Rune's native
   arity); optional ones go in a trailing `map`. `BindingSets::new`
   validates everything up front (`Err` on a bad or duplicate name, an
   unknown scope parameter, a non-`read/write/exec` capability set, a set
   path at or under another set's function). No Rune type, and `rune` is
   not re-exported — a test scans the crate's unrestricted `pub` items.
2. **Graded at the same seam as a direct call.** For each script run the
   session's non-pure bindings are laid over that run's registry snapshot
   as tools named by their path (`kb::page_read`), like the executor's own
   `load_skill` overlay: a call is graded under the path and the declared
   capabilities (mode rules, `PermissionResolver`, grants, `Always`),
   validated against the schema its typed parameters make, parked on a card,
   reported as a `NestedCall`, clamped to the run's budget. They are in no
   shared registry, so neither a model call nor another session reaches
   them — so every grade reads the call's own snapshot: the dispatch hands
   every resolver the call's capabilities and that registry
   (`ResolveCtx::capabilities`/`tools`), and `ModeResolver` and the agent
   narrowing read a tool's capabilities, scope argument and workdir there,
   not in the shared registry. The handler gets the calling session
   (`BindingCall::session`, whose prefix is the tenant, and — for a
   background run — the successor it followed after a compaction) and the
   nested call's id.
3. **Pure helpers are not tool calls.** A `pure` binding runs its handler in
   the script itself: listed like the others, never graded, never parked,
   no `NestedCall`. Declaring I/O pure is the embedder's error to avoid. Its
   `BindingCall::session` is read at call time, following a background
   run's compaction exactly as the next graded call would. A mode rule or
   agent `disallowed_tools` key naming a pure binding never applies; the
   launch logs it once (#843's rule: never a silent no-op).
4. **Errors are values with codes.** A wrong argument type is an `invalid`
   `Err` before anything leaves the script; a handler's `BindingError` keeps
   its code (`invalid`, `denied`, `tool_error`); a value of another type
   than declared is a `tool_error`; a refusal at the seam is the seam's own
   code (`denied`, `rejected`, `invalid`, `timeout`). Run limits and `Stop`
   stay uncatchable.
5. **Selection is the policy snapshot's.** The engine holds the sets
   (`binding_sets(BindingSets)` on both builders) and a default selection
   (`with_defaults`, else all); `SessionPolicy::binding_sets:
   Option<Vec<String>>` — renamed from the unread `skill_sets` — picks a
   session's own (`None`: the defaults; an unknown name is skipped,
   logged). It is in the fingerprint — hashed as the sorted set it
   selects — and re-read with the snapshot, from the next launch.
6. **Listed, not advertised.** `list_skills` lists the session's sets —
   each function's signature (`kb::page_read(path: string).await -> map`),
   doc, parameter notes and examples — beside the script libraries. The
   `script` spec names only the `<module>::<fn>` shape, so it stays one
   for every session (the prompt cache). `BindingSet::describe()` /
   `BindingSets::describe()` give the same as serializable data and
   `BindingFnDoc::signature()` renders the line, for a generated guide
   skill (#1022).
7. **Paths and roots.** A path that clashes with one a tool's
   `ScriptBinding` or a host namespace function claims — equal, or one a
   module prefix of the other — is skipped for the run (logged once), so a
   clash never fails every launch; a graded binding a registered tool's
   name already takes is skipped, never replacing it. `list_skills` lists
   what a launch binds. Every set's root is a taken library name, in
   every session alike, so `kb::` never means a library in one session and
   a binding in another. A library composes bindings like any script.

## Consequences

- An embedder adds a graded, tenant-aware function with one builder call
  and one closure; the model reads typed signatures from `list_skills`.
- A Rune upgrade cannot break an embedder's bindings.
- A permission rule names a binding by its path (`kb::page_edit`,
  `kb::page_edit(private/*)` with a scope parameter); a card's tool is the
  path.
- `SessionPolicy::skill_sets` is gone; nothing read it.

## Alternatives considered

- **Native `rune::Module` registration** — no typed hints, Rune in the
  public API (the original #1021 text; refused).
- **A `skill::<set>::<fn>` namespace** — ties functions to skills again,
  which ADR-0271 undid; the embedder names the module instead.
- **Extend `Tool::script_bindings`** — `&'static` declarations on a global
  tool: no per-session selection, and every session could call the tool by
  name outside a script.
- **Bindings in the `script` spec** — per-session text in the advertised
  surface breaks the prompt cache (ADR-0256); discovery lists them.
