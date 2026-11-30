# Migration notes — 0.7 → 0.8: a mode carries no sandbox posture (#978)

> Part of the [0.7 → 0.8 migration notes](../0.7-to-0.8.md) of the [embedding guide](../../../embedding.md).

## A mode carries no sandbox posture (#978)

`Mode::sandbox` and `Mode::sandbox_network` were dead configuration. No
built-in mode YAML set `sandbox:`, a `config.yml` `modes:` tuning could not
set it, and the library never acted on either field; only `skutter` read
them, so they were always `None`/`false`. Process confinement is a host-tool
concern, and the library ships no host tool (#968).

- **Removed fields:** `entanglement_runtime::mode::Mode::{sandbox,
  sandbox_network}`. A `Mode { .. }` literal drops both lines: nexial's
  `sandbox: None, sandbox_network: false` (`src/ai/engine/modes.rs`), site's
  `sandbox: None` (`src/ai/engine/profiles.rs`, on 0.6). An embedder that
  wants per-mode confinement keeps that posture in its own tool. The 0.7
  `Mode::sandbox_policy()` (moved to `host::sandbox::mode_policy` by #930)
  has no 0.8 replacement either.
- **Removed (`skutter`, `publish = false`):** `host::sandbox::{SandboxResolver,
  ModeSandboxResolver, SandboxConfig, mode_policy}`,
  `SandboxPolicy::{most_confined, resolve_profile_override}` and
  `BashTool::with_sandbox_resolver`. `bash` runs under one `SandboxPolicy`
  from `ENTANGLEMENT_SANDBOX`/`ENTANGLEMENT_SANDBOX_NETWORK`, set with
  `BashTool::with_sandbox`.
- **Changed behaviour (`skutter`):** `inspect modes` drops its `SANDBOX`
  column and the detail view's `sandbox:` line. Sandboxing behaves as before:
  no mode ever set a posture, so the env was already the only input.
- **ADR:** ADR-0207 §6 ("sandbox is a mode fact") is changed by #978; the
  bubblewrap mechanism of ADR-0104 is unchanged.
