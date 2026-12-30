## Launch grading and approvals

Launching a script is permission-checked like any other tool call, on its
`path` (an inline script only by a plain `script` rule):

- **denied** — it fails with an error you can read; nothing runs;
- **allowed** — it runs, and each call inside it is checked as if you made
  it directly;
- **ask** — the user sees the source once and runs it whole, has each call
  asked as it comes, or rejects it;
- a script in a folder the user trusts (the host's trusted script folders)
  runs **without asking**, every call in it allowed except what the user's
  rules explicitly deny. Writing or editing a `.rn` file inside a trusted
  folder always asks the user first.

In a read-only mode (one that denies writes, such as `research` or `plan`)
you can still launch scripts, inline or by `path`: the launch is checked as
a read, and every call inside is checked exactly as if you made it, by that
mode's rules — a write tool fails with code `denied` (catch it like any
error), a command the mode allows runs as it would directly, and a trusted
folder or "run all" allows nothing extra there (switching into such a mode
mid-run drops "run all" too). A script launched there stays read-only for
its whole run: if the session then moves to a mode that lets you write
(`build`, say, once a plan is approved), its writes and commands fail with
`denied` — launch it again to act with the new mode's authority.

A call inside a running script that needs approval **parks** the script on
a card naming the call (`<tool> (script)`): nothing of that call has
happened yet, the script waits, and its wall clock **stops** while the card
waits. Approved, the script continues with the call's result; rejected, the
call is `Err` with code `rejected`. An approval covers a repeat of the exact
same call in the same run; any other target asks again, and a mode change
mid-run forgets the run's approvals.

In an **unattended** session (nobody watching to answer a card) a call that
needs approval is not carded the first time: it fails at once with code
`denied` and a message saying that repeating it in this turn will ask the
user. Only **you** repeat: retrying the exact same call inside the same
script run fails the same way and asks nobody. Repeating that call yourself in the
same turn — calling the tool directly, or launching the script again —
parks a card that waits at most the session's question timeout; no answer
by then is `denied` too, and the script continues with that `Err`. In a
later turn the call starts over as a first refusal. A call you cannot make
directly (`http`) is repeated only by launching the script again. A call the mode denies outright
never asks, however often it is repeated.
