## `process`

`process::Command` follows `rune-modules`' builder, backed by one of this
host's tools: `let c = process::Command::new(program);` then `c.arg(a)`,
`c.args([..])`, `c.current_dir(dir)`, then `c.output().await` (or
`c.spawn()?.wait_with_output().await`) → `Ok(Output)` with `.status`,
`.stdout` and `.stderr`; `c.status().await` (or `c.spawn()?.wait().await`)
→ `Ok(ExitStatus)` alone. An `ExitStatus` has `.code()` (an `Option`) and
`.success()`. The command runs **once**, as one call of that tool on the
shell-quoted command line — each argument stays one word, a quote in it is
data — and is graded exactly like that call. A non-zero exit is still `Ok`.

Deviations from `rune-modules`' `process`: nothing runs until
`output`/`status`/`wait*` is awaited (`spawn` only snapshots the command);
`stdout`/`stderr` are strings; stdio piping and `kill` do not exist;
`c.output()`/`c.status()` (directly on the command) and `current_dir` are
added — and it is what a working-directory-scoped
permission rule matches.

```rune
let c = process::Command::new("git");
c.args(["log", "--oneline", "-5"]);
let out = c.output().await?;
if out.status.success() {
    out.stdout
} else {
    `git failed (${out.status.code().unwrap_or(-1)}): ${out.stderr}`
}
```
