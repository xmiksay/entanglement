# 0271. Named script libraries replace the `skill::` namespace
- Status: Proposed
- Date: 2026-12-30

Amends [ADR-0269](0269-rune-script-engine.md) (a skill's `lib.rn` compiled
in as `skill::<skill>`), [ADR-0261](0261-skills-agents-and-prompts-are-data.md)
§4 (`load_skill` lists a skill's library signatures, called as
`skill::<skill>::<fn>`) and [ADR-0270](0270-session-policy-snapshot.md)
(`SessionPolicy::script_libraries` carried, not read) (#1020, epic #1018).

## Context

Script library code could only ship inside a skill (`SkillMeta::with_lib`,
a `lib.rn` beside `SKILL.md`), under `skill::<skill>::<fn>`. A multi-tenant
embedder needs helper libraries that are not skills, supplied as data (no
files), different per tenant and swappable while sessions run — composing
its own bindings (`kb::page_read`) into higher-level calls without every
tenant paying a compile of the same source. Tying code to skills also made
a skill two things: a description the model reads and a module it calls.

## Decision

1. **A library is data with a name.** `script_library::ScriptLibrary {
   name, source, description }` — Rune source text, no Rune type in the
   API. Its `pub fn`s are called under its name, `<library>::<fn>(…)`, so
   two libraries' same-named functions never meet. A source is fn-only
   (the `lib.rn` rule); a library calls its own functions bare or
   `self::f()`, another library by its name.
2. **Where libraries come from.** The engine's prelude, a live
   `ScriptLibraries` handle on both builders (`script_libraries(..)`), plus
   the session's `SessionPolicy::script_libraries` — resolved and refreshed
   with the snapshot, forward only; a session library replaces the
   prelude's of the same name. A launch and `list_skills` read them live.
3. **Names are checked where they enter.** A name is a lowercase
   identifier, no Rune keyword, no built-in module (`http`, `mcp`, `json`,
   `fs`, `process`, `host`, `skill`, …) or lowercase prelude name:
   `ScriptLibraries::new`/`replace` return `Err`; a policy answer's bad name
   is dropped and logged at resolution, and so is a name the answer
   repeats (its first entry stays). A name a run's tool binding or host
   namespace owns is left out of that run (and its listing); a name the
   script itself defines at its root (`fn deploy`, `use mcp::kb`) is left
   out of that run — the script's own item wins. A left-out warning is
   logged once per name and reason, not per launch.
4. **Reached by path, failure is local.** A run compiles in only the
   libraries reached by a *path use* of their name (`<name>::…`,
   `use <name>`, read off Rune's lexer — no local, field, string, comment
   or `mcp::<name>::` segment), in the script or a reached library; each
   `mod` imports only the libraries its source calls by path. The script
   is parsed alone first, so its own syntax error is never blamed on a
   library. A refused source, or one that does not compile in a run (an
   error pointing into its spliced `mod`), drops only that library —
   logged with its name — and the run compiles again; a script that calls
   it gets the error with a note why it was left out.
5. **Checks are cached by source hash.** Per executor, bounded (LRU, 256):
   tenants sharing a source check it once. The hash is taken once, when a
   `ScriptLibrary` is built, never per launch or listing. Rune links no units, so the
   compile itself happens per run, against that run's context, for the
   libraries the script's text reaches.
6. **Grading is unchanged.** A library function is script code: only the
   bindings it calls reach the dispatch seam and are graded; the call into
   the library is not a tool call.
7. **Skills are descriptions only.** `SkillMeta::lib`/`with_lib` and the
   `skill::` namespace are removed, with no alias (`skill` is a reserved
   name, and its missing item gets a hint). `load_skill` lists no
   functions; `list_skills` lists the libraries with their signatures. The
   `script` spec names only the `<library>::<fn>` shape, so it stays
   identical for every session (the prompt cache). `skutter` supplies each
   skill's `lib.rn` as the library named after the skill (lowercased,
   identifier-mapped), re-derived on a definitions reload; two skills
   mapping to one name both lose it, warned (its registry keeps no layer
   to decide by).

## Consequences

- An embedder composes its bindings in Rune per tenant without files, and a
  library change reaches a session at its next launch after a refresh.
- A script calling `skill::s::f()` must call `s::f()`.
- A library's compile errors surface per run, not at load: the cache only
  proves the source is well-formed fn-only Rune.
- The library list is part of the policy fingerprint (name, source,
  description).

## Alternatives considered

- **Compile each library to its own Rune unit and call it through native
  wrapper functions** — would cache real units, but Rune has no unit
  linking: calls would cross VMs (variadic native shims, values and errors
  rendered against the wrong sources), for a compile cost the per-run
  splice already bounds to the libraries a script reaches.
- **Keep `skill::` as an alias** — two names for one function, and a skill
  would stay both a description and a module; refused for a clean 0.9.
- **Libraries in the `script` spec** — per-session text in the advertised
  surface breaks the prompt cache (ADR-0256); discovery lists them instead.
