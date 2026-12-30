# `script` guide

The `script` tool's spec carries the signature list of everything a run can
call; this guide is the detail behind it, with worked examples.

Scripts are Rune (https://rune-rs.github.io): Rust-like syntax (`fn`, `let`,
`if`/`match`, `for`/`while`/`loop`, closures `|x| x + 1`, template strings
`` `x=${x}` ``, objects `#{a: 1}`, vectors `[1, 2]`, `Ok`/`Err`,
`Some`/`None`) but dynamically typed. A script is **one file**: no `mod`
files, no `use` of crates, no `eval`. Its top-level statements run top to
bottom and the value of its last expression is the result — a script needs
no `main`. The functions it defines (`fn`) are hoisted, so call them from
anywhere; a function body does not see the script's top-level variables
(`args` included) — pass values in.

```rune
fn double(x) { x * 2 }
let total = 0;
for n in [1, 2, 3] {
    total += double(n);
}
`total=${total}`
```
