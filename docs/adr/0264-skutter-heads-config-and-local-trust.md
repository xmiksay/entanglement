# 0264. `skutter`'s heads, layered config and local trust
- Status: Proposed
- Date: 2026-12-01

## Context

`skutter` proves the core by being a usable coding agent that competes with
opencode and Claude Code (#914). It needs a one-shot CLI, a stdio pipe for
programmatic use, a terminal UI and a local WebSocket server for a browser
front end, plus user configuration, API-key management and small auxiliary
model calls (titles, narration). Until 0.8 the heads lived in the runtime
behind features, and the library read `config.yml`, env vars and managed
state files itself.

## Decision

1. **Every head is a thin adapter in `skutter`** over `send`/`subscribe`:
   `run` (text or NDJSON events), `pipe` (`InMsg` + `skutter` frames in,
   `OutEvent` + replies out, NDJSON), `tui` (ratatui + crossterm) and
   `serve` (a local-only WebSocket protocol interface). A head adds no engine
   variant ([ADR-0251](0251-session-multiplexed-wire-protocol.md)).
2. **The TUI is an event-buffered renderer** with a leader key and
   which-key, inline approval cards with an attention panel, a markdown and
   syntax-highlighting pipeline, `$EDITOR` compose and markdown export,
   `@file` mentions and `!bash` passthrough, two-stage Ctrl+C, a stop
   cascade-vs-detach confirm, and themes and keybindings as named slots with
   validated action maps.
3. **Local trust.** The repository is trusted; configuration precedence is
   system < user < repo; inspection over enforcement (`skutter inspect`
   re-runs discovery with no engine and shows the winning layer). `serve`
   binds locally, and approval ownership is per connection.
4. **Configuration is `skutter`'s** (#967). The layered `config.yml`, the
   managed pin files (advisory-locked, live-reloaded), the one writer for
   the managed key `.env` (`config set-key`, TUI) and the env-var index all
   live in `skutter`; it hands the library plain values. An unknown or
   retired key is a parse error, with no migration shim (#920).
5. **No silent echo.** With no provider configured, every head but the TUI
   prints a hint and exits 2, and the TUI opens a first-run dialog; the echo
   stub is opt-in only.
6. **Aux models are per purpose and `skutter`'s** (#932): session titles and
   the narrator, each resolvable to its own model; a title call is deferred
   when the primary model's concurrency is contended.

## Consequences

- The library carries no CLI, TUI or web-server dependency in any feature
  set; the heads evolve without touching it.
- `skutter` is the reference for building a head on the public API.
- The env-var surface is `skutter`'s alone; the library reads none of it.

## Alternatives considered

- **Heads in the runtime behind `cli`/`tui` features** (0.7). Rejected:
  feature sets drifted, and the lean library was never what anyone ran.
- **Library-side config loading.** Moved to `skutter` (#967): embedders
  configure in code.
- **A remote, authenticated `serve`.** Out of scope: a multi-user server is
  an embedder's product ([ADR-0265](0265-embedding-api-and-multi-user.md)).

## Archived ADRs covered

This topic ADR takes over these archived ADRs' subject; each one's
status (current, superseded, removed or changed by a cleanup PR) is in
[`archive/MAPPING.md`](archive/MAPPING.md). Read them for history, not
for current behaviour.

- [ADR-0005](archive/0005-ndjson-stdio-head.md) — NDJSON stdio head (`run` + `pipe`)
- [ADR-0011](archive/0011-tui-head-ratatui-crossterm.md) — TUI head: ratatui + crossterm in `entanglement-runtime`
- [ADR-0012](archive/0012-tui-event-buffering-rendering.md) — TUI event-buffering & rendering model
- [ADR-0013](archive/0013-keybinding-leader-which-key.md) — Keybinding scheme: leader key + which-key
- [ADR-0014](archive/0014-tool-approval-inline-modal.md) — Tool approval UX: inline card vs modal
- [ADR-0015](archive/0015-rich-text-pipeline-syntect.md) — Rich-text pipeline: pulldown-cmark → ratatui Text, syntect for code blocks
- [ADR-0029](archive/0029-external-editor-and-markdown-export.md) — External `$EDITOR` compose + Markdown transcript export
- [ADR-0030](archive/0030-tui-file-mentions-and-bash-passthrough.md) — TUI `@file` mention completion + `!bash` passthrough
- [ADR-0047](archive/0047-local-trust-boundary.md) — Local trust boundary — the repository is trusted; config precedence system < user < repo; inspection over enforcement
- [ADR-0048](archive/0048-serve-head-local-trust-model.md) — `serve` head — a local-only WebSocket protocol interface (Vue SPA primary, non-exclusive; browser surface out of scope)
- [ADR-0073](archive/0073-managed-env-file-writer-and-key-surfaces.md) — One shared writer for the managed env file, with a CLI and TUI surface
- [ADR-0084](archive/0084-runtime-live-reload-and-managed-file-locking.md) — Runtime-side live reload (inotify) and advisory locking for managed files
- [ADR-0087](archive/0087-two-stage-ctrl-c.md) — Two-stage Ctrl+C: clear inputs first, then quit
- [ADR-0095](archive/0095-tui-set-show-generation-persist-on-confirmation.md) — TUI `/set`/`/show` for generation parameters + persist-on-confirmation
- [ADR-0136](archive/0136-tui-attention-panel-signpost-and-jump.md) — TUI attention panel: a signpost + jump, not a second approval keymap
- [ADR-0154](archive/0154-per-purpose-auxiliary-models.md) — Per-purpose auxiliary models for side transformations
- [ADR-0158](archive/0158-defer-session-title-aux-call-under-contended-primary-concurrency.md) — Defer the session-title aux call when the primary model's concurrency cap is contended
- [ADR-0172](archive/0172-tui-stop-cascade-vs-detach-confirm-modal.md) — TUI stop cascade-vs-detach confirm modal
- [ADR-0183](archive/0183-narrate-purpose-and-per-user-aux-pins.md) — A `narrate` aux purpose; per-user aux pins stay embedder-side
- [ADR-0219](archive/0219-tui-themes-and-keybindings.md) — TUI themes and keybindings are named slots and validated action maps
- [ADR-0222](archive/0222-no-silent-echo-first-run-onboarding-and-init.md) — No silent echo: first-run onboarding and `/init`
