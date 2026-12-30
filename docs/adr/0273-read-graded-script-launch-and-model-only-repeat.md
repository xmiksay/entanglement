# 0273. Read-graded script launches in read-only modes; only the model's repeat escalates
- Status: Proposed
- Date: 2026-12-30

Amends [ADR-0257](0257-permission-modes-and-one-precedence.md) (the
unattended repeat escalation of archived
[ADR-0207](archive/0207-permission-modes-replace-agent-borne-authority.md) §11
and [ADR-0247](archive/0247-attended-sessions-wait-for-their-approver.md))
and [ADR-0260](0260-native-sandboxed-rhai-scripting.md) (the launch grading
of archived
[ADR-0228](archive/0228-rhai-path-and-args-skill-tools-frontmatter-removed.md))
(#1048, epic #1018).

## Context

A `script` carries `Read`+`Write`+`Exec`, so the class `write` deny of the
built-in `research` and `plan` modes refused every launch — even a script
that only reads, which is exactly what investigation wants. Yet a launch's
capabilities were never what kept a script contained: every nested call is
graded by the same rules as a direct call. The launch grade only decides
whether the run is *force-allowed* (a trusted folder, **Run all**).

The unattended repeat rule (ADR-0247) counted any repeat in the turn: a
script that retried a refused call inside the same run parked the card,
though no model decided to insist. And the first refusal said only "call it
again", not that doing so asks a person.

## Decision

1. **Read-graded launch.** When the session's mode's own rules deny the
   `write` or the `exec` class for `script` (`research`, `plan`), the launch
   is graded on `Read` alone and runs Ask per command, never force-allowed:
   a `script.trusted` path is not trusted and an approved card's `run_all`
   is ignored (its reason says so). Each nested call is graded by the mode,
   so a write is a catchable `Err(denied)`; only what the mode grades `Ask`
   parks a card, anywhere in the run, with the script's clock paused. A
   `Deny` stays a `Deny`. The check reads the mode only — no second resolver
   call — so an agent's `disallowed_tools: [write]` or a `write` ceiling deny
   still refuses a launch in a mode that lets scripts write (`build`,
   `auto`), whose behaviour is unchanged.
2. **Only the model escalates.** Unattended, a call's first `Ask` refusal
   says that repeating it asks the user. A run remembers the calls it was
   refused: the script retrying one is refused again and never parks. The
   model's repeat — the direct call, or a relaunched script (a new run)
   making the same call — parks a card bounded by `question_timeout`; no
   answer is a refusal, and a script continues with that `Err`.

## Consequences

- Read-only investigation can use scripts in `research`/`plan` with no card
  for the launch; read-only is guaranteed by per-call grading, not by where
  the script came from.
- A script loop retrying a refused call cannot page a person; escalation is
  a deliberate act of the model.
- The modes preamble's `research`, `plan` and `auto` lines change (a cached
  prompt prefix).
- A head still shows **Run all** on a read-graded launch card (the card
  kind is unchanged); only the reason text says it is not honored —
  a structured card fact is #1080.

## Alternatives considered

- **Grade the full launch, retry read-only on a `Deny`.** Generic (an
  agent's or the ceiling's write deny would read-grade too) but asks the
  resolver twice per denied launch — `skutter`'s `pre_tool_use` hook would
  run twice for every `research` launch.
- **A `scripts: read_only` mode flag.** A new config knob for what the
  mode's rules already say.
- **Keep counting script retries.** A run could escalate without the model
  ever deciding to insist.
