## Host namespaces

This host registers namespaces of functions that take one arguments object:
`<namespace>::<fn>(#{arg: value, …}).await`. Each call is dispatched to the
tool behind the namespace and graded as the function it targets; which
functions exist depends on the session. Names map to identifiers as for
`mcp::` (`-` and other characters become `_`).
