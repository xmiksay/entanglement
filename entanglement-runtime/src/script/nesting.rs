//! A source's shape before Rune parses it (#1019): Rune's parser and
//! compiler recurse once per nesting level on the host's stack — per
//! bracket, and per operator of a chain (`1 + 1 + …`, `!!…x`, `a.b.c…`,
//! `a = b = …`) — so a few hundred levels overflow a 2 MiB thread and abort
//! the process; no `Result`, no limit catches that. Every source a run
//! compiles (an inline `script`, a script file, a script library) is
//! checked here first: at most [`MAX_SOURCE_BYTES`] long and at most
//! [`MAX_DEPTH`] deep.
//!
//! A lexical scan, cheap and conservative. The depth at a point is the
//! brackets open there plus, for the expression in each of them, the
//! operators it has chained so far: a `;` or `,` ends that count, a closed
//! bracket leaves only its parent's. Text in string, char and byte literals
//! and comments does not count; a template is a level, its `${…}` another.

/// The longest source a run compiles: an inline `script`, a script file or
/// a script library.
pub(crate) const MAX_SOURCE_BYTES: usize = 256 * 1024;

/// The deepest a source may nest: brackets plus chained operators. Rune
/// 0.14 overflows a 2 MiB stack (a debug build, the worst case) between
/// 400 and 600 levels.
pub(crate) const MAX_DEPTH: usize = 128;

/// The levels a run wraps a script library in: its one `mod <library> {
/// … }` (ADR-0271).
const LIBRARY_WRAP: usize = 1;

/// `Ok` when `source` is within both bounds; `Err` says which it is past.
pub(crate) fn check(source: &str) -> Result<(), String> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err(format!(
            "the source is {} bytes, over the {MAX_SOURCE_BYTES}-byte cap",
            source.len()
        ));
    }
    if depth(source) > MAX_DEPTH {
        return Err(too_deep());
    }
    Ok(())
}

/// [`check`]'s depth bound for a whole run's source — a script plus the
/// libraries it reached, each already checked — which may nest
/// [`LIBRARY_WRAP`] deeper.
pub(crate) fn check_run(source: &str) -> Result<(), String> {
    if depth(source) > MAX_DEPTH + LIBRARY_WRAP {
        return Err(too_deep());
    }
    Ok(())
}

fn too_deep() -> String {
    format!(
        "the source nests deeper than {MAX_DEPTH} levels (each open bracket, and each operator \
         chained in one expression, is a level) — split it into `let` steps"
    )
}

/// What is open at a point of the scan.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Bracket,
    /// Template text: only `${` opens, a backtick closes.
    Template,
}

struct Frame {
    kind: Kind,
    /// Operators chained in this frame's current expression — a closed
    /// `(…)`/`[…]` among them, as a call or an index chains too.
    ops: usize,
    /// A `{…}` just closed here: unless an operator follows, it ended a
    /// statement (`if a { … }` needs no `;`), and so does the chain.
    after_block: bool,
}

/// The words that chain like operators.
const OP_WORDS: &[&str] = &["return", "break", "yield", "await", "as", "is", "not"];

/// The keywords that lead an expression whose head is another expression
/// (`if if if … {} {} {}` recurses once per `if`): each starts an operand —
/// a new statement after a block — and chains a level.
const LEAD_WORDS: &[&str] = &["if", "while", "match", "in", "select"];

/// The scan's state: the open frames (the top level first, never popped)
/// and the level they add up to.
struct Scan {
    stack: Vec<Frame>,
    level: usize,
}

impl Scan {
    fn top(&mut self) -> &mut Frame {
        self.stack
            .last_mut()
            .expect("the top level is never popped")
    }

    fn push(&mut self, kind: Kind) {
        self.operand();
        self.stack.push(Frame {
            kind,
            ops: 0,
            after_block: false,
        });
        self.level += 1;
    }

    fn pop(&mut self, closer: u8) {
        if self.stack.len() == 1 {
            return; // unbalanced: Rune reports it
        }
        let frame = self.stack.pop().expect("more than the top level");
        self.level -= 1 + frame.ops;
        if closer == b'}' {
            self.top().after_block = true;
        } else {
            self.chain();
        }
    }

    /// One more operator in the innermost expression.
    fn chain(&mut self) {
        let top = self.top();
        top.after_block = false;
        top.ops += 1;
        self.level += 1;
    }

    /// The innermost expression ended.
    fn reset(&mut self) {
        let top = self.top();
        let ops = std::mem::take(&mut top.ops);
        top.after_block = false;
        self.level -= ops;
    }

    /// An operand begins: after a block, a new statement.
    fn operand(&mut self) {
        if self.top().after_block {
            self.reset();
        }
    }

    fn in_template(&self) -> bool {
        self.stack.last().is_some_and(|f| f.kind == Kind::Template)
    }
}

/// The deepest `source` reaches.
fn depth(source: &str) -> usize {
    let bytes = source.as_bytes();
    let mut scan = Scan {
        stack: vec![Frame {
            kind: Kind::Bracket,
            ops: 0,
            after_block: false,
        }],
        level: 0,
    };
    let mut deepest = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if scan.in_template() {
            match b {
                b'\\' => i += 1,
                b'`' => scan.pop(b),
                b'$' if bytes.get(i + 1) == Some(&b'{') => {
                    scan.push(Kind::Bracket);
                    i += 1;
                }
                _ => {}
            }
        } else {
            match b {
                b'/' if bytes.get(i + 1) == Some(&b'/') => i = find(bytes, i, b"\n"),
                b'/' if bytes.get(i + 1) == Some(&b'*') => i = find(bytes, i + 2, b"*/") + 1,
                b'"' => {
                    scan.operand();
                    i = skip_quoted(bytes, i, b'"');
                }
                b'\'' => {
                    scan.operand();
                    i = skip_char(source, i);
                }
                b'`' => scan.push(Kind::Template),
                b'(' | b'[' | b'{' => scan.push(Kind::Bracket),
                b')' | b']' | b'}' => scan.pop(b),
                b';' | b',' => scan.reset(),
                b'+' | b'-' | b'*' | b'/' | b'%' | b'!' | b'&' | b'|' | b'^' | b'<' | b'>'
                | b'=' | b'.' | b'?' => scan.chain(),
                b'0'..=b'9' => scan.operand(),
                b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                    let end = bytes[i..]
                        .iter()
                        .position(|c| !(c.is_ascii_alphanumeric() || *c == b'_'))
                        .map_or(bytes.len(), |p| i + p);
                    let word = &source[i..end];
                    if OP_WORDS.contains(&word) {
                        scan.chain();
                    } else if LEAD_WORDS.contains(&word) {
                        scan.operand();
                        scan.chain();
                    } else {
                        scan.operand();
                    }
                    i = end - 1;
                }
                _ => {}
            }
        }
        deepest = deepest.max(scan.level);
        // Far past any bound: the answer is settled, and the scan's cost
        // stays linear whatever the source.
        if deepest > 2 * MAX_DEPTH {
            return deepest;
        }
        i += 1;
    }
    deepest
}

/// The index of the first byte of `needle` at or after `from` (the end
/// when there is none).
fn find(bytes: &[u8], from: usize, needle: &[u8]) -> usize {
    bytes[from.min(bytes.len())..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map_or(bytes.len(), |p| from + p)
}

/// Past a `quote`-delimited literal opening at `at`: the index of its
/// closing quote (escapes skipped).
fn skip_quoted(bytes: &[u8], at: usize, quote: u8) -> usize {
    let mut i = at + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            q if q == quote => return i,
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

/// Past a char literal opening at `at` (`'a'`, `'\n'`, `'é'`) — or, for a
/// label (`'outer`), just the quote, as Rune's lexer tells them apart.
fn skip_char(source: &str, at: usize) -> usize {
    let bytes = source.as_bytes();
    if bytes.get(at + 1) == Some(&b'\\') {
        return skip_quoted(bytes, at, b'\'');
    }
    let Some(c) = source[at + 1..].chars().next() else {
        return at;
    };
    let after = at + 1 + c.len_utf8();
    if bytes.get(after) == Some(&b'\'') {
        after
    } else {
        at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brackets_and_chained_operators_count_but_not_literals_or_comments() {
        assert_eq!(depth("[[1], (2)]"), 2);
        assert_eq!(depth(r#"let s = "(((("; s"#), 1);
        assert_eq!(depth("// ((((\n1"), 0);
        assert_eq!(depth("/* [[[[ */ [1]"), 1);
        assert_eq!(depth(r#"[c, '(', '\'']"#), 1);
        assert_eq!(depth("'outer: loop { break 'outer; }"), 2);
        assert_eq!(depth(r#"["a\"(("]"#), 1);
        // A template is a level; text in it does not count, `${…}` does.
        assert_eq!(depth("`a ((( ${ [x] } b`"), 3);
        assert_eq!(depth("`\\${ not open`"), 1);
        // One chain counts each operator; `;` and `,` end a chain.
        assert_eq!(depth("1 + 2 + 3"), 2);
        assert_eq!(depth("a.b.c; d"), 2);
        assert_eq!(depth("[1 + 1, 2 + 2 + 2]"), 3);
        assert_eq!(depth("!!x"), 2);
        assert_eq!(depth("f().await"), 3);
        // A call or an index chains like an operator.
        assert_eq!(depth("a[0][0][0]"), 3);
        // A block ends a statement unless an operator follows it.
        assert_eq!(depth(&"if a == b { x } ".repeat(200)), 4);
        assert_eq!(depth("if a { x } else if b { y }"), 2);
        assert_eq!(depth("match match x { _ => 1 } { _ => 2 }"), 5);
        assert_eq!(depth("1 + {1} + {1} + {1}"), 4);
        assert_eq!(depth("asset + cast"), 1, "a word only counts whole");
    }

    #[test]
    fn a_source_past_either_bound_is_refused() {
        let n = MAX_DEPTH;
        let ok = format!("{}1{}", "[".repeat(n), "]".repeat(n));
        assert!(check(&ok).is_ok());
        let deep = format!("{}1{}", "[".repeat(n + 1), "]".repeat(n + 1));
        assert!(check(&deep).unwrap_err().contains("deeper than 128"));
        assert!(check(&format!("1{}", "+1".repeat(n + 1))).is_err());
        assert!(check(&format!("1{}", "+1".repeat(n - 1))).is_ok());
        assert!(check(&"1 + 1;".repeat(1000)).is_ok(), "statements reset");
        let long = "1;".repeat(MAX_SOURCE_BYTES / 2 + 1);
        assert!(check(&long).unwrap_err().contains("-byte cap"));
        // A chain of keyword-led expressions overflows Rune's parser too.
        let ifs = |n: usize| format!("{}x{}", "if ".repeat(n), " {}".repeat(n));
        assert!(check(&ifs(500)).unwrap_err().contains("deeper than 128"));
        assert!(check(&ifs(MAX_DEPTH / 2)).is_ok());
        // Unbalanced closers never underflow; Rune reports them.
        assert!(check(")))]]]}}}").is_ok());
    }

    /// A library at the bound still fits a run: its one `mod` wrap is the
    /// only level a run adds — a level more is refused.
    #[test]
    fn a_run_allows_exactly_the_library_wrap() {
        let lib = |n: usize| format!("pub fn f() {{ {}1{} }}", "[".repeat(n), "]".repeat(n));
        let ok = lib(MAX_DEPTH - depth(&lib(0)));
        assert_eq!(depth(&ok), MAX_DEPTH);
        assert!(check(&ok).is_ok());
        assert!(check_run(&format!("mod a {{\nuse crate::b;\n{ok}\n}}")).is_ok());
        let over = format!("mod a {{ mod b {{\n{ok}\n}} }}");
        assert!(check_run(&over).unwrap_err().contains("deeper than 128"));
    }
}
