## `script` or `path`, and `args`

Pass exactly one of `script` (inline source) or `path` (a `.rn` file —
project-relative or absolute). With `path` the runtime reads and runs the
file; you never need to read it first. A skill's own `.rn` files run the
same way: `load_skill` lists them with absolute paths.

`args` (an object) is available in the script as `args`, for both kinds —
`#{}` when you pass none. Each run gets its own copy; read `args.days` or
`args["days"]`, and pass values into your own functions explicitly:

```json
{"path": "scripts/report.rn", "args": {"days": 7}}
```

```rune
// scripts/report.rn
fn since(days) { `--since=${days}.days` }
since(args.days)
```
