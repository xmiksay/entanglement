## Built-in modules

No IO, no permission check: Rune's std, `json`, `toml`, `yaml`, `time`,
`rand`, `base64`.

- `json::from_string(text)` / `json::to_string(value)`, also `from_bytes` /
  `to_bytes`; `toml::…` the same four; `yaml::from_string` /
  `yaml::to_string`. Each returns a `Result` whose `Err` is a message, so
  `from_string` doubles as a validator. JSON/YAML `null` becomes `()`.
- `time::sleep(time::Duration::from_millis(200)).await` (a sleep spends the
  script's wall clock), `time::Instant::now()`, `time::Duration`.
- `rand::int()?`, `rand::int_range(lo, hi)?` (`hi` exclusive), `rand::WyRand::new()`.
- `base64::encode(bytes)`, `base64::decode(text)`.

These follow `rune-modules`, with these deviations:

- `json` and `toml` are the runtime's own, not `rune-modules`': every
  function returns `Err(message)` instead of raising, and `to_string` /
  `to_bytes` refuse a value that contains itself or nests deeper than 128
  levels.
- `yaml` has no `rune-modules` counterpart: only `from_string` and
  `to_string`, through JSON's data model (a non-string key or a tag is an
  `Err`).
- `print`/`println`/`dbg` exist but print nowhere: there is no stdio.
- `rune-modules`' IO modules (`fs`, `process`, `http`, `signal`) are not
  installed as such. What exists of them is bound by the host, each call
  checked like a tool call — the sections below list what this host binds.

```rune
let doc = toml::from_string("[pkg]\nname = \"demo\"\n")?;
let pick = rand::int_range(1, 7)?;
#{name: doc.pkg.name, dice_ok: pick >= 1 && pick < 7, b64: base64::encode(b"hi")}
```
