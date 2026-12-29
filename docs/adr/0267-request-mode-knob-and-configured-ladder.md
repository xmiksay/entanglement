# 0267. `request_mode` is an embedder knob and widens along the configured ladder
- Status: Proposed
- Date: 2026-12-29

Amends [ADR-0257](0257-permission-modes-and-one-precedence.md) (decision 6:
`request_mode` among the never-graded, non-maskable bookkeeping tools; and
decision 1: an embedder may define more modes).

## Context

`dispatch` intercepts `request_mode` before the resolver, the mode rules and
the agent narrowing, so a deny rule or `disallowed_tools` entry naming it has
no effect, and its spec rides the runtime-owned surface unconditionally. An
embedder whose users never see an approval card (or that changes modes only
on its own terms) could drop it only by replacing the whole surface with a
custom `tool_spec_resolver` — and a call still parked a card. Its widening
check also read the hard-coded built-in ladder, so an engine with its own
`mode_ladder` refused widenings on its ladder and offered built-in targets in
the schema (#999).

## Decision

1. **An executor knob turns `request_mode` off.**
   `ToolExecutorBuilder::request_mode(bool)` and its `EngineBuilder`
   forward, default on. Off, the executor answers a call with a tool error
   (`is_error`) before any check — never a park, never a card.
2. **It stays non-maskable.** A rule or overlay entry naming `request_mode`
   is still refused or warned, never honored
   ([ADR-0232](archive/0232-spawning-is-graded-bookkeeping-control-tools-non-maskable.md));
   the knob is the embedder's control, not a permission grade.
3. **`widens` grades against the engine's `mode_ladder`.**
   `Engine::build` forwards `EngineConfig::mode_ladder` to the executor
   (`ToolExecutorBuilder::mode_ladder`). A pair widens when `to` sits wider
   than `from` on that ladder and neither is `auto`; a mode listed twice
   ranks by its first position, as core ranks it, so no pair is ever
   same-mode. The `auto` exclusion matches only the literal mode name
   `auto`, so a custom ladder's allow-all mode under another name is offered
   as a target — embedders name it `auto` or keep it off the ladder. An
   executor whose ladder was never set uses the built-in one; an explicitly
   empty ladder compares nothing — core's own reading of an empty `mode_ladder` — so
   nothing widens (fail closed). `auto` still refuses every request.
4. **The schema follows the ladder.** One formatter renders the spec from
   the ladder's widening pairs: the description lists them, the `mode` enum
   lists every mode a request could widen into. On the built-in ladder the
   spec is byte-identical to before.
5. **Nothing to widen into means not served.** A ladder with no widening
   pair (`["build", "auto"]`, one mode, empty) has no spec, and the executor
   treats it exactly as off. Served and advertised are one value:
   `ToolExecutorBuilder::request_mode_spec()` (and `EngineBuilder`'s, which
   `Engine::build` itself uses) returns `Option<ServedRequestMode>` — the
   spec plus its targets, typed — `None` when off or nothing widens.
6. **The surface takes that value.** `SurfaceSources::request_mode`,
   `build_surface`, `runtime_owned_specs` and the `/tools` index
   (`index_rows`) take the served `Option<ServedRequestMode>`, so a custom
   `tool_spec_resolver` that calls `build_surface` advertises the enum the
   executor grades. `None` leaves the tool off, along with a registered
   tool of its name.
7. **No prompt text points at an unserved tool.** The `propose_plan`
   description keeps its "request it with request_mode" clause only while
   the served value offers `plan` as a target (its typed targets, never
   read back out of the schema; so not on `[plan, build,
   auto]`), and unserved `Engine::build` swaps the default `modes_preamble` for one
   that names only `/mode` (an embedder's own preamble is left as given).
   Served, both texts are byte-identical to before, so the default prompt
   cache is unaffected.

## Consequences

- An embedder drops `request_mode` with one call, and a stray call costs a
  tool error, not a stuck card.
- An engine with a custom ladder gets requests on that ladder; one whose
  ladder reorders the built-in modes changes what widens; one with an empty
  ladder gets no `request_mode` at all.
- A bare `ToolExecutor` with a custom ladder must set `mode_ladder` on the
  executor too, and pass `request_mode_spec()` to its `SurfaceSources`;
  nothing ties them to `EngineConfig` there.
- `SurfaceSources` gains a `request_mode` field, and `build_surface`,
  `runtime_owned_specs` and `index_rows` a trailing `request_mode` argument
  (0.7→0.8 migration note).

## Alternatives considered

- **Make `request_mode` maskable** (grade it, let a deny rule drop it).
  Rejected: ADR-0232 keeps bookkeeping tools non-maskable so a rule naming
  one is never a silent no-op, and a mode grade still could not take the
  spec off the surface.
- **Keep the built-in ladder for widening.** Rejected: the ladder is already
  the engine's one notion of "wider" (the spawn clamp reads it); two
  orderings disagree for any custom table.
