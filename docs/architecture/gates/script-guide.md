# Gates & host tools §8 — The scripting guide skill (#1022)

> Part of the [gates & host tools module](../gates-and-host-tools.md) of the [architecture overview](../../architecture.md).

The advertised `script` spec carries the signature list of everything a
run binds ([script surface](script-surface.md)); the long-form prose and
worked examples behind it are a **skill** the runtime ships as data:
`entanglement_runtime::script::guide_skill(&ScriptGuide) -> SkillMeta`
(name `script` = `script::GUIDE_SKILL`, no directory, no library). The
runtime registers no skill itself — an embedder inserts it into its
`SkillRegistry` (or serves it per session from a `skill_resolver` /
`session_policy`), and a same-named skill in a higher layer or another
registry overrides it. With `script(false)` (#1029) an embedder registers
no guide; `skutter` always serves `script`. The advertised `script` spec
ends with one fixed pointer, true whether or not a host registers the
guide: "If list_skills lists a `script` skill, load it for worked examples
and detail."

## What it covers — only what the host binds

`ScriptGuide` names the capability sections that apply; the library binds
no file or process function of its own (#933), so no configuration names a
host tool (`fs`, `host::`, `bash`):

| setter | section | default |
| --- | --- | --- |
| — | language basics (`#` intro), calls (`.await`, `Ok`/`Err`, `e.code`, unreachable tools), `script` vs `path` + `args`, launch grading and mid-script approval parks (the clock stops), built-in modules and their deviations from `rune-modules`, background runs + `poll`, output and limits | always |
| `http(bool)` | the `http` module, its grading, credentials, deviations | off |
| `process(bool)` | `process::Command` over the host's command tool, deviations | off |
| `mcp(bool)` | `mcp::<server>::<tool>`, name mapping, lazy connect | on |
| `host_namespaces(bool)` | `<ns>::<fn>(#{…})` host namespaces | off |
| `tool_bindings(bool)` / `binding_sets(Vec<BindingSetDoc>)` | typed `<module>::<fn>(…)` bindings; each given set rendered in full (`BindingFnDoc::signature()`, doc, examples) | off |
| `libraries(bool)` | `<library>::<fn>` script libraries, `pub fn` only | on |
| `addendum(markdown)` | the embedder's own modules, verbatim | none |

`ScriptGuide::for_tools(&ToolRegistry)` reads `process` (a tool declaring
a `script_command`), `tool_bindings` (any `script_bindings`) and `http`
(the `http` tool registered — the executor registers it itself from an
`http_gate`, so a head that wires one sets `http(true)`).

**Section order is stable**: intro, calls, input, launch, built-in modules,
then `http`, `process`, `mcp`, host namespaces, host bindings, script
libraries — then **the embedder addendum** — then background runs and
output/limits. An addendum brings its own `##` headings.

The section texts are markdown under `entanglement-runtime/src/script/guide/`
(`include_str!`). Every ```` ```rune ```` example of the full guide (every
section on, a sample binding set) runs in `script::guide::tests` through
the production compile and VM against stub tools; a `// library `<name>``
block is checked as a library and compiled into the others.

## `skutter`'s built-in

`skutter::skills::script_guide()` is the built-in `script` skill (layer
`built-in`, overridable by a user or project `script` skill): the guide
with `http`, `process` and `tool_bindings` on — exactly what startup
registers (`engine_setup::default_tools` pins it against
`ScriptGuide::for_tools(startup_registry())`) — plus
`skills/script_addendum.md`: the `fs::read_to_string` (root only, no
escape-root card) / `fs::write` / `host::*` (`_with` options variants,
`host::bash` takes no options, `host::bash_in`) / `process` (one `bash`
call, untailed streams) facts, a skill's `lib.rn` (`pub fn` only) and
always-asking skill-file writes. Its examples run against the real host
tools in `skutter/tests/script/skill_doc.rs`.

## The skill tools' descriptions

`list_skills` and `load_skill` advertise neutral defaults — no language
name, no library file, no `read` tool. An embedder overrides either,
engine-wide (every session's surface stays identical, the advertised-surface
pins hold): `list_skills_description(text)` / `load_skill_description(text)`
on `EngineBuilder` and `ToolExecutorBuilder`, next to `skill_resolver`. The
`list_skills` override and the served `load_skill` ride the executor's
route specs (`ToolExecutorBuilder::route_specs()`, which a custom surface
passes as `build_surface`'s `agent_specs`) and win the surface's dedup; the
`load_skill` text reaches only the one the executor serves (with a resolver
or session policy) — a registered `LoadSkillTool` takes
`with_description(text)`, and `Engine::build` warns when the builder text
would reach none. `Engine::build` also warns when `script` is off and a
registered `LoadSkillTool` is left at `script(true)` — its refs header
would still point a `.rn` ref at `script` (#1029); it reads the tool's flag
(a hidden `Tool::points_at_script`), never its description. The TUI tool
index (`discover::index_rows`) takes the route specs too, so it shows the
overridden texts. `skutter` registers its `LoadSkillTool` with its own
description: open a ref with `read`, run a `.rn` one with `script`.
