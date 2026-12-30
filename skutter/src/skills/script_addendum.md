## This host: `fs`, `host::` and `process`

`skutter`'s file and shell tools are bound at module paths. Each call goes
through **the same path as the equivalent tool call** — the session's
permission mode, the config ceiling, grants, the escape-root check for a
path outside the project, argument validation, the recorded file change —
and resolves to that tool's text output (`_json` variants to a structured
value). Every one is async: `.await` it.

Rune has no overloading or optional arguments, so a tool's optional inputs
ride a trailing options object on a `<fn>_with` variant:
`host::grep_with(pattern, #{path: "src", case_insensitive: true})`.

- `fs::read_to_string(path)` — the exact file content (as `rune-modules`'
  `fs`): use it before `json::from_string`/`yaml::from_string`. Graded as
  `read`. **Project root only**: a path outside it is an `Err` with no
  approval card (containment) — use `host::read` there, which asks.
- `fs::write(path, contents)` — replace the whole file. Never cut by the
  script's budget.
- `host::read(path)`, `host::read_with(path, #{offset, limit})` —
  `"{lineno}: {line}"` text, **not** parseable as JSON/YAML; a path outside
  the project root asks first.
- `host::glob(pattern)`, `host::glob_with(pattern, #{path, exclude})` —
  newline-joined paths.
- `host::grep(pattern)`, `host::grep_with(pattern, #{path, exclude, case_insensitive})`
  — newline-joined matching lines.
- `host::glob_json(pattern)` / `host::glob_json_with(…)` — the same walk as
  `glob`, structured: `#{files: […], notices: […]}` (path strings +
  diagnostics). Prefer it whenever the script consumes the result.
- `host::grep_json(pattern)` / `host::grep_json_with(…)` — the same scan as
  `grep`, structured: `#{matches: […], notices: […]}`, each match
  `#{path, lineno, line}`.
- `host::edit(path, old, new)`, `host::edit_with(path, old, new, #{replaceAll: true})`
  — never cut by the script's budget.
- `host::bash(command)` — `sh -c`, bounded by the script's remaining budget.
  It takes **no options** (there is no `host::bash_with`: a script cannot
  start a background job); its one option, the working directory, is
  positional: `host::bash_in(command, workdir)`. Never splice free text from
  `args` into a command line unvalidated — a quote in the value breaks out
  and runs as shell; use `process::Command`, which quotes each argument.
- `process::Command` runs as one `bash` call on the shell-quoted command
  line, graded exactly like it (a `bash(rm *)` rule matches `rm` from a
  script too). `stdout` and `stderr` are the command's whole streams apart
  (byte-capped) — not `bash`'s tailed display text with its exit banner, and
  never split back out of it; `status.success()` is false when the command
  was killed at its timeout.

A working directory (`host::bash_in`, `current_dir`) is what a
workdir-scoped permission rule (`tool{pattern}`) matches, and feeds the
escape-root check. Deviations from `rune-modules`: `fs` has only
`read_to_string` and `write` (no directory or metadata functions — use the
`host::` tools); `process` as listed above.

### Skills' scripts and libraries

`load_skill` prints a skill's `skill_dir` and lists its files, so its
scripts run as `{"path": "<skill_dir>/check.rn"}`. A skill that ships a
`lib.rn` next to its `SKILL.md` supplies the script library named after the
skill — lowercased, other characters as `_` (`git-tools` →
`git_tools::changed(rev)`). Only its **`pub fn`**s are callable; a plain
`fn` is a private helper. Writing or editing a skill's `SKILL.md` or
`lib.rn` always asks the user first.

```rune
// keep the test files: `host::glob_json(...).files` is a vector of paths
let out = [];
for f in host::glob_json("*.rs").await?.files {
    if f.contains("test") {
        out.push(f);
    }
}
out
```

```rune
// find the files, then edit each — one round
for f in host::glob_json("*.rs").await?.files {
    // `f` is used twice: the first call gets a clone
    if fs::read_to_string(f.clone()).await?.contains("old_name(") {
        host::edit_with(f, "old_name(", "new_name(", #{replaceAll: true}).await?;
    }
}
"renamed"
```

```rune
// argv-style: each argument stays one word
let c = process::Command::new("ls");
c.args(["-1", "."]);
let out = c.output().await?;
out.stdout.split("\n").filter(|l| l.ends_with(".rs")).collect::<Vec>()
```
