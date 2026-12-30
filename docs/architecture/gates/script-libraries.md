# Gates & host tools §8 — Script libraries

> Part of the [gates & host tools module](../gates-and-host-tools.md) of the [architecture overview](../../architecture.md).

Named Rune code a `script` run calls as `<library>::<fn>` (`script_library`,
#1020, [ADR-0271](../../adr/0271-named-script-libraries.md)). The rest of
the script surface: [§8 — Script surface](script-surface.md).

### What a library is, and where it comes from

Named Rune source an embedder hands the engine as data (`ScriptLibrary::new(
name, source).with_description(..)` — no Rune type in the API; the source's
SHA-256 is taken once, at construction, as the check cache's key). A
library's `pub fn`s are called under its name,
`pages::page_length("/x").await`, so two libraries' same-named functions
never meet. A session's libraries are the engine's **prelude**
(`ScriptLibraries`, a live handle on both builders — a `replace` is seen by
the next launch) plus its policy snapshot's `script_libraries`
([session policy](session-policy.md)); a session library replaces the
prelude's of the same name.

### Names

A name is a lowercase identifier, no Rune keyword and no built-in module
(`std json toml time rand base64 yaml http process mcp skill script fs host
args` and Rune's lowercase prelude names) — refused when the prelude is
built (`ScriptLibraries::new`/`replace` return `Err`, so does a name given
twice) and dropped, logged, when a policy answer carries one (a name it
repeats keeps its first entry, the repeat is dropped and logged). A name a
run's tool binding or host namespace owns, or any embedder binding set's
root ([script bindings](script-bindings.md)), is left out of that run and
its listing. These "left out" warnings — and a skipped tool binding's — are
logged once per name and reason (`log_once`, bounded), not on every launch
and `list_skills`.

### The source and its check

A source is **fn-only**: any other item (`use`, `const`, `mod`, `struct`,
`impl`, a macro call, a top-level statement) refuses the whole library;
only a `pub fn` is callable and listed, an `async fn` with `.await`. The
check is cached per executor by that hash (bounded, LRU, 256 entries), so
tenants sharing a source check it once and a refused one is logged once;
the check also records which names the source uses as a path root.

### A run: reached, spliced, compiled

Rune links no units, so a library is compiled with each run that reaches
it. A library is **reached** by a *path use* of its name — `<name>::…` at
a path start (or after `crate::`), or `use <name>` — in the script or in a
reached library, read off Rune's lexer (`script::paths`): a local, a field,
a string, a comment or a deeper segment (`mcp::kb::…`) of that name never
reaches library `kb`. Each reached library is appended after the script as
`mod <library> { use crate::<other>; … }`, importing only the libraries its
source calls by path — so a library defining `pub fn search()` beside a
`search` library never clashes.

The script is **parsed alone first**: its own syntax error is reported
against it, never blamed on a library spliced after it. A library whose
name the script itself defines at its root (`fn deploy`, `mod deploy`,
`use mcp::kb`) is left out — the script's own item wins the name; when the
run then fails, the error notes why the library was left out. An error
pointing into a library drops that library alone (logged once per name and
reason) and the run compiles again, so a library naming something this run
lacks fails only the scripts that call it, whose error notes why. A
library calls its own functions bare or as `self::f()`.

### Grading, listing, skills

Only the bindings a library function makes reach the seam — the call into
the library is never graded. `list_skills` lists the libraries after the
skills, each public signature with its doc comment; the `script` spec only
names the `<library>::<fn>` shape, identical for every session. Skills are
descriptions only: `skutter` supplies each skill's `lib.rn` as the library
named after the skill (`git-tools` → `git_tools`), re-derived on reload;
two skills mapping to one name (`Git-Tools`, `git-tools`) both lose it,
with a warning — the registry keeps no layer to decide by (a leftover 0.8
`lib.rhai` fails discovery). The 0.8 `skill::<skill>::<fn>` namespace is
gone, no alias: a missing item rooted at `skill::` gets a hint naming
`<library>::<fn>` (an MCP server named `skill`, `mcp::skill::…`, does
not).

---

Previous: [§8 — Script surface](script-surface.md) · Next: [§8 — Script `http` module & credentials](script-http.md)
