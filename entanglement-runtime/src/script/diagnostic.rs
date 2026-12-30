//! What a check reports (#1042): plain data, no Rune type — an embedder
//! shows it beside the source it checked (a library page on save, an
//! editor's gutter).

use std::ops::Range;

use serde::{Deserialize, Serialize};

/// What a source is checked as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceKind {
    /// A script, as the `script` tool runs it (`args` bound).
    Script,
    /// The script library of this name (ADR-0271): fn-only, compiled as a
    /// run that calls it would — replacing a same-named library of the
    /// session's.
    Library(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// The source does not compile, or is refused: a run fails.
    Error,
    /// A run goes ahead, but not as written (a library left out).
    Warning,
}

/// Where in the checked source a diagnostic points.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    /// 1-based line of its start.
    pub line: usize,
    /// 1-based column of its start, in characters.
    pub column: usize,
    pub end_line: usize,
    pub end_column: usize,
    /// Its byte range in the source.
    pub bytes: Range<usize>,
}

impl Span {
    /// The span of `bytes` in `source` (clamped to it).
    pub(crate) fn of(source: &str, bytes: Range<usize>) -> Self {
        let (line, column) = line_col(source, bytes.start);
        let (end_line, end_column) = line_col(source, bytes.end.max(bytes.start));
        Self {
            line,
            column,
            end_line,
            end_column,
            bytes,
        }
    }
}

/// One finding of a check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub severity: Severity,
    pub message: String,
    /// `None` when it is about the source as a whole (its size, a library
    /// it calls).
    pub span: Option<Span>,
}

impl Diagnostic {
    pub(crate) fn error(message: impl Into<String>, span: Option<Span>) -> Self {
        Self {
            severity: Severity::Error,
            message: message.into(),
            span,
        }
    }

    pub(crate) fn warning(message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Warning,
            message: message.into(),
            span: None,
        }
    }
}

/// 1-based line and character column of byte `at` (clamped, and floored
/// to a character boundary).
fn line_col(source: &str, at: usize) -> (usize, usize) {
    let mut at = at.min(source.len());
    while !source.is_char_boundary(at) {
        at -= 1;
    }
    let before = &source[..at];
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    (
        before.matches('\n').count() + 1,
        before[line_start..].chars().count() + 1,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_count_lines_and_characters_from_one() {
        let src = "let a = 1;\nlet é = x;\n";
        let x = src.find('x').unwrap();
        let span = Span::of(src, x..x + 1);
        assert_eq!((span.line, span.column), (2, 9));
        assert_eq!((span.end_line, span.end_column), (2, 10));
        assert_eq!(span.bytes, x..x + 1);
        assert_eq!(Span::of(src, 0..0).line, 1);
        // Past the end, or inside a character: clamped, never a panic.
        assert_eq!(Span::of(src, 999..999).line, 3);
        let e = src.find('é').unwrap();
        assert_eq!(Span::of(src, e + 1..e + 1).column, 5);
    }
}
