## Output and limits

The last expression's value is returned (as JSON), or the error. Nothing
else: `print`/`println` output is not part of the result — return what you
want to see (an object `#{…}` for several values).

A run is bounded by:

- an **instruction budget** and a **memory limit** (by default 10 million
  instructions and 64 MiB; the host may set others) — hitting either ends
  the script;
- a **wall clock**: `timeout` (default 5 s, max 30 s; background 120 s /
  600 s). Time parked on an approval card does not count. A nested call is
  cut shortly before the budget runs out — the cut is an `Err` with code
  `timeout` whose outcome is unknown — except a call the host marks as never
  cut (a write, a command bounded by its own timeout);
- the **source**: at most 256 KiB, nested at most 128 levels — each open
  bracket, and each operator chained in one expression (`a + b + …`,
  `x.f().g()…`), is a level: split a long chain into `let` steps.

A script cut off by a hibernate or restart is not run again on resume: its
result is an error saying so — check what it already did before re-running
it.
