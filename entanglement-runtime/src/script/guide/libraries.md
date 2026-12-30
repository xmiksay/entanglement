## Script libraries

A **script library** is named Rune code the session gets: its `pub fn`s are
called under the library's name, `<library>::<fn>(...)` (`.await` an
`async fn`), so two libraries' same-named functions never meet. `list_skills`
lists the session's libraries with each function's signature and the `///`
doc comment written above it.

A library holds only `fn` items — no `use`, `const`, nested `mod` or macro
call. Only its `pub fn`s are callable from a script; a private `fn` is a
helper it calls bare (or as `self::f()`). A library can call every binding,
namespace and other library above; only those calls are graded, never the
library function itself. A library that does not compile is left out of a
run alone — a script calling it gets the compile error; a script that
defines an item of the library's name at its root shadows the library.

```rune
// library `text`
/// The number of words in `s`.
pub fn words(s) {
    s.split(" ").filter(|w| w != "").count()
}
```

```rune
text::words("chain calls in one round")
```
