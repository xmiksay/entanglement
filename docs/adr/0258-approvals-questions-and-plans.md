# 0258. Approval cards, questions and plans are protocol data
- Status: Proposed
- Date: 2026-12-01

## Context

A human sits in the loop in three ways: approving a parked tool call,
answering an `ask_user` question and reviewing a plan. Several heads can
watch one session (the TUI, a reconnecting `serve` client, an embedder's
browser), so every head must agree on which cards and questions are open,
why a card parked and when it ended — without parsing text. Before 0.8,
questions could also be retracted or replaced over the wire, a decision
could answer a card of another kind, and unattended timeouts collapsed cards
the user was still looking at.

## Decision

1. **A card is structured.** `ToolRequest` carries a `reason` (why it
   parked, including a resolver's ask reason), the `scopes` an approval
   honors and a `detached` flag for background work. Heads never parse card
   text.
2. **A card's end is wire-visible.** Whatever removes a card from the
   pending set — a decision from any head, a timeout, an unwind, a
   superseding re-offer — emits `ApprovalResolved` on its home session,
   after its `ToolRequest`. A decision answers only its own kind of park; a
   decision for no card gets an `Error`.
3. **Open work is listable.** `ListPending`, `ListQuestions` and
   `ListOperations` are correlation-id queries on the wire
   ([ADR-0251](0251-session-multiplexed-wire-protocol.md)); `ListPending` is
   answered behind `Approve`/`Reject` on the same loop.
4. **`ask_user`** asks a multi-question envelope with free text and
   multi-select; answers are drafts until an explicit submit; a question
   ends on its `ToolOutput`. Retract/replace are removed from the wire
   (#922).
5. **Attendance is a fact about the session.** A watched session (the TUI,
   a `serve` owner) or a child of one never collapses an `Ask`, and its cards
   and questions never time out. An unattended session follows its mode's
   `question_timeout`/`on_timeout`. On `serve`, approval ownership is
   per connection, first writer wins.
6. **Plans and tasks stay library routes** (#932 decision D).
   `propose_plan` (only in `plan` mode) is file-backed with a staleness
   guard and a blocking review loop; approving it switches the session's
   mode in place to the approver's choice. `update_tasks` keeps a plain
   markdown task snapshot. Both are reported as `PlanChanged`/`Plan` and
   `TaskList` events.

## Consequences

- Any number of heads can join, list, answer and drop cards consistently;
  `skutter serve` reconnect-and-wake is built on this.
- An attended user is never overruled by a clock.
- nexial's `question_timeout = 0` attendance note is adoption work (#914).

## Alternatives considered

- **Card text as the contract.** Rejected: every head re-parses prose.
- **Retract/replace questions from the wire.** Removed (#922): no head used
  them, and they raced answers.
- **Listing as `Holly` methods.** Rejected on #937
  ([ADR-0251](0251-session-multiplexed-wire-protocol.md)).
- **Plans as a separate agent or a skutter-only route.** Rejected: plan
  acceptance is a mode switch, which the library owns.

## Archived ADRs covered

This topic ADR takes over these archived ADRs' subject; each one's
status (current, superseded, removed or changed by a cleanup PR) is in
[`archive/MAPPING.md`](archive/MAPPING.md). Read them for history, not
for current behaviour.

- [ADR-0004](archive/0004-structured-plan-and-task-events.md) — Structured Plan & TaskList events (profiles + events, both)
- [ADR-0027](archive/0027-ask-user-interactive-prompt.md) — `ask_user` tool — model-driven user decision prompt
- [ADR-0039](archive/0039-markdown-task-list.md) — Markdown task list (structured `Vec<TaskItem>` → plain snapshot)
- [ADR-0041](archive/0041-update-plan-ownership-default-closed.md) — update_plan ownership — default-closed plan authority
- [ADR-0042](archive/0042-plan-acceptance-via-propose-plan-approval-roundtrip.md) — Plan acceptance via the propose_plan approval round-trip
- [ADR-0049](archive/0049-plan-task-tools-as-runtime-state-tools.md) — `update_plan`/`update_tasks` as runtime state tools
- [ADR-0107](archive/0107-ws-per-connection-approval-ownership.md) — WS per-connection approval ownership — session-scoped, first-writer-wins
- [ADR-0127](archive/0127-ask-user-v2-multi-question-envelope.md) — `ask_user` v2 — multi-question envelope, always-on free text, multi-select
- [ADR-0143](archive/0143-ask-user-draft-until-submit.md) — `ask_user` answers are drafts until an explicit Submit
- [ADR-0145](archive/0145-one-plan-tool-file-backed-plans-and-blocking-review-loop.md) — One plan tool: file-backed plans, a staleness guard, and a blocking review loop
- [ADR-0146](archive/0146-ask-user-list-retract-replace.md) — `ask_user` gains list/retract/replace of open questions
- [ADR-0173](archive/0173-watcher-driven-plan-file-changed-notice.md) — Watcher-driven plan-file-changed notice
- [ADR-0217](archive/0217-list-pending-query-for-parked-approvals.md) — `ListPending`: a correlation-id query for parked approvals
- [ADR-0230](archive/0230-structured-card-reason-and-honest-scopes-on-tool-request.md) — `ToolRequest` carries a structured card `reason` and the `scopes` an approval honors
- [ADR-0237](archive/0237-detached-flag-on-tool-request.md) — `ToolRequest` marks a card parked by detached work
- [ADR-0240](archive/0240-approval-resolved-event.md) — `ApprovalResolved` tells every head a card is gone
- [ADR-0245](archive/0245-a-decision-only-answers-its-own-kind-of-card.md) — A decision only answers its own kind of card
- [ADR-0247](archive/0247-attended-sessions-wait-for-their-approver.md) — Attended sessions wait for their approver
