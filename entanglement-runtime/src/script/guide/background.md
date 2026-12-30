## Background runs and `poll`

`background: true` returns an `x-` handle immediately instead of the result;
join with `poll`, which, once the script finishes, carries its final
`=> value` (or error) line. A background script gets a longer budget
(`timeout` default 120 s, max 600 s). `poll` with `kill: true` stops it at
once, its in-flight call included — except a file write the host tracks,
which finishes on its own (check the file before redoing it). Calls grade exactly as in a blocking run
— an `ask`-graded call still parks for approval mid-run. Use `background`
for long multi-step scripts; prefer the default blocking form for anything
that fits the 30 s cap — it returns the result in one round-trip.
