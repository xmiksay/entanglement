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
   (`is_error`) before any check — never a park, never a card — and
   `Engine::build` leaves the spec off its default surface. A custom
   surface leaves it off itself.
2. **It stays non-maskable.** A rule or overlay entry naming `request_mode`
   is still refused or warned, never honored
   ([ADR-0232](archive/0232-spawning-is-graded-bookkeeping-control-tools-non-maskable.md));
   the knob is the embedder's control, not a permission grade.
3. **`widens` grades against the engine's `mode_ladder`.**
   `Engine::build` forwards `EngineConfig::mode_ladder` to the executor
   (`ToolExecutorBuilder::mode_ladder`); an empty ladder means the built-in
   one. `auto` is still never a target and still refuses every request.
4. **The schema follows the ladder.** The advertised `mode` enum lists the
   ladder past its narrowest, minus `auto`; on the built-in ladder the spec
   is byte-identical to before.

## Consequences

- An embedder drops `request_mode` with one call, and a stray call costs a
  tool error, not a stuck card.
- An engine with a custom ladder gets requests on that ladder; one whose
  ladder reorders the built-in modes changes what widens.
- A bare `ToolExecutor` with a custom ladder must set `mode_ladder` on the
  executor too; nothing ties it to `EngineConfig` there.

## Alternatives considered

- **Make `request_mode` maskable** (grade it, let a deny rule drop it).
  Rejected: ADR-0232 keeps bookkeeping tools non-maskable so a rule naming
  one is never a silent no-op, and a mode grade still could not take the
  spec off the surface.
- **Keep the built-in ladder for widening.** Rejected: the ladder is already
  the engine's one notion of "wider" (the spawn clamp reads it); two
  orderings disagree for any custom table.
