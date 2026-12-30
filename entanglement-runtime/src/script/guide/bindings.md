## Host bindings at module paths

This host binds typed functions at module paths: `<module>::<fn>(arg, …).await`,
positional arguments. The `script` tool spec lists every one the host's
tools bind, with its signature; `list_skills` lists the session's binding
sets with their signatures, docs and examples. Each argument is checked
against its declared type before the call leaves the script (a mismatch is
an `invalid` `Err`). Each call is graded like a tool call of that name —
except a **pure** function, which runs inside the script and never asks.
