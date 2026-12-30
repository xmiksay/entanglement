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
and [ADR-0269](0269-rune-script-engine.md) §12 (how a script's `http`
`GET` is graded) (#1048, epic #1018).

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

1. **Read-graded launch.** When a rule of the session's mode denies the
   `write` or the `exec` class (`research`, `plan`) — a class rule, not the
   mode's `default` — the launch
   is graded on `Read` alone and runs Ask per command, never force-allowed:
   a `script.trusted` path is not trusted and an approved card's `run_all`
   is ignored (its reason says so). A running script whose session switches
   into such a mode loses its Run all / trusted posture for the rest of the
   run. A `script` tuning rule is judged on that read grade, so
   `research: prompt: [script]` takes effect. Each nested call is graded by the mode,
   so a write is a catchable `Err(denied)`; only what the mode grades `Ask`
   parks a card, anywhere in the run, with the script's clock paused. A
   `Deny` stays a `Deny`. The check reads the mode only — no second resolver
   call — so an agent's `disallowed_tools: [write]` or a `write` ceiling deny
   still refuses a launch in a mode that lets scripts write (`build`,
   `auto`), whose behaviour is unchanged.
2. **Only the model escalates.** Unattended, a call's first `Ask` refusal
   says that repeating it asks the user. A run remembers the calls it was
   refused: the script retrying one is refused again and never parks. The
   model's repeat in the same turn — the direct call (matched on the graded
   name, so a script's `read_raw` and a direct `read` are one call), or a
   relaunched script (a new run) making the same call — parks a card
   bounded by `question_timeout`; no answer is a refusal, and a script
   continues with that `Err`. A script-only tool (`http`) has no direct
   repeat; its refusal names only the relaunch.
3. **A script `GET` is a fetch.** A script's `http` `GET`/`HEAD` is graded
   with the direct `web_fetch` tool's capabilities (`exec`,
   `http_tool::FETCH_CAPABILITIES`) instead of as a read; other methods
   stay `write`. Whatever a mode does to `web_fetch` it does to a script's
   `GET`, so `research`/`plan` ask for it: a read-graded script there is no
   no-card network egress.

## Consequences

- Investigation can use scripts in `research`/`plan` with no card for the
  launch. What a script can change there is what the mode's rules let each
  call do, and nothing more is promised: a write tool is denied, but an
  exec the mode's own allow list admits runs — `research`'s curated
  `bash(sed*)`/`bash(find*)` (and `process::Command`, graded as `bash`)
  reach `sed -i` and `find -delete` (#1081).
- A script `GET` asks in `research`/`plan` (it was allowed as a read); in
  the built-in `build` (class `exec` allow) and `auto` (`default: allow`)
  it is allowed as before. A mode, ceiling or agent rule on the `exec`
  class now covers it and a `read` allow no longer does; an embedder's
  read-only test run refuses it.
- The refusals a turn records are the session's, not a run's: one run's
  refusal lets a concurrent run (a background script) making the same
  call escalate. Accepted — the model launched both.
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
