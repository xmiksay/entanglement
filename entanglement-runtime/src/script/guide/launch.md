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

A call inside a running script that needs approval **parks** the script on
a card naming the call (`<tool> (script)`): nothing of that call has
happened yet, the script waits, and its wall clock **stops** while the card
waits. Approved, the script continues with the call's result; rejected, the
call is `Err` with code `rejected`. An approval covers a repeat of the exact
same call in the same run; any other target asks again, and a mode change
mid-run forgets the run's approvals.

In an **unattended** session (nobody watching to answer a card) a call that
needs approval is not carded the first time: it fails at once with code
`denied` and a message saying to call it again. A repeat of that same call
in the same turn — a retry in the script, or the script run again — parks
a card that waits at most the session's question timeout; no answer by then
is `denied` too.
