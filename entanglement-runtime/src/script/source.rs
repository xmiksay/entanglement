//! The run's source and its compile (#1019). The script runs as one
//! function body (Rune's script mode): its top-level statements execute in
//! order and the last expression is its value. A prefix on its first line
//! binds `args`; each library the script reaches is appended after it as
//! `mod <library> { … }` (ADR-0271) — items are hoisted, so every line of
//! the script keeps its number. The script is parsed alone first, so only
//! an error of a library's own is ever blamed on it.

use std::ops::Range;
use std::sync::Arc;

use rune::compile::LinkerError;
use rune::diagnostics::{Diagnostic, FatalDiagnosticKind};
use rune::runtime::Unit;
use rune::termcolor::Buffer;
use rune::{Context, Diagnostics, Options, Source, Sources};

use super::context::ARGS_FN;
use super::mcp_launch::mentions;
use crate::script_library::Library;

/// A compiled run: its unit, and the sources an error is rendered against.
pub(super) struct Compiled {
    pub(super) unit: Arc<Unit>,
    pub(super) sources: Sources,
}

/// Compile `script` plus `libs` against `ctx`. The script is parsed alone
/// first: its own syntax error is reported as is, never blamed on a
/// library spliced after it. A library whose name the script defines at
/// its root (`fn deploy`, `use mcp::kb`) is left out — the script's own
/// item wins its name. A library an error points into is left out —
/// logged with its name, once per reason — and the rest compiled again, so
/// a broken library costs only the scripts that call it. `Err` is the
/// rendered diagnostics, with a note for each left-out library the error
/// names.
pub(super) fn compile(ctx: &Context, script: &str, libs: &[Library]) -> Result<Compiled, String> {
    // No newline after the prefix: line 1 of the error snippets stays the
    // script's line 1 (only its columns shift by the prefix). Rune's script
    // mode takes no `//!` inner docs anywhere in a body, prefix or not.
    let head = format!("let args = {ARGS_FN}(); {script}\n");
    super::nesting::check_run(&head)?;
    let Ok(defined) = super::paths::root_items(&head) else {
        return build(ctx, head).map_err(|failure| failure.text);
    };
    let mut dropped: Vec<(String, String)> = Vec::new();
    let mut kept: Vec<&Library> = Vec::new();
    for lib in libs {
        if defined.contains(&lib.name) {
            dropped.push((
                lib.name.clone(),
                format!(
                    "script library `{0}` was left out of this run: the script defines its own \
                     `{0}` at its root, which takes the name",
                    lib.name
                ),
            ));
        } else {
            kept.push(lib);
        }
    }
    loop {
        let (text, ranges) = assemble(&head, &kept);
        // Every part was checked as it came in; this bounds the whole, so no
        // path reaches Rune's recursive parser with a source it overflows on.
        super::nesting::check_run(&text)?;
        let failure = match build(ctx, text) {
            Ok(compiled) => return Ok(compiled),
            Err(failure) => failure,
        };
        let bad: Vec<usize> = (0..kept.len())
            .filter(|&i| failure.at.iter().any(|(at, _)| ranges[i].contains(at)))
            .collect();
        if bad.is_empty() {
            let mut text = failure.text;
            let named: Vec<_> = dropped.iter().filter(|(n, _)| mentions(&text, n)).collect();
            for (_, note) in named {
                text.push('\n');
                text.push_str(note);
            }
            return Err(text);
        }
        for &i in bad.iter().rev() {
            let lib = kept.remove(i);
            let reasons: Vec<&str> = failure
                .at
                .iter()
                .filter(|(at, _)| ranges[i].contains(at))
                .map(|(_, why)| why.as_str())
                .collect();
            if crate::log_once::first(&format!("library-compile\0{}\0{reasons:?}", lib.name)) {
                tracing::warn!(
                    library = %lib.name,
                    "script library left out of a run: it does not compile:\n{}",
                    failure.text
                );
            }
            dropped.push((
                lib.name.clone(),
                format!(
                    "script library `{}` does not compile in this run and was left out:\n{}",
                    lib.name, failure.text
                ),
            ));
        }
    }
}

/// The run's text — `head`, the prefixed script, then each library as its
/// `mod` — and each library's byte range in it.
fn assemble(head: &str, libs: &[&Library]) -> (String, Vec<Range<usize>>) {
    let mut text = head.to_string();
    let mut ranges = Vec::with_capacity(libs.len());
    for lib in libs {
        // Inside `mod a`, a bare `b::f()` would resolve under `a`: every
        // other library a source calls by path is imported from the crate
        // root. Only a path use: a `use` of a name the source also defines
        // (`pub fn search()` beside a `search` library) would clash. Not
        // `a` itself — that would clash with an `a::a` function; a library
        // calls its own functions bare.
        let uses: String = libs
            .iter()
            .filter(|other| other.name != lib.name && lib.parsed.roots.contains(&other.name))
            .map(|other| format!("use crate::{};\n", other.name))
            .collect();
        let start = text.len() + 1;
        text.push_str(&format!(
            "\nmod {} {{\n{uses}{}\n}}",
            lib.name,
            lib.source()
        ));
        ranges.push(start..text.len());
        text.push('\n');
    }
    (text, ranges)
}

/// A failed compile: the rendered diagnostics, and where each fatal one
/// points (a byte offset into the run's text) with its message.
struct Failure {
    text: String,
    at: Vec<(usize, String)>,
}

fn build(ctx: &Context, text: String) -> Result<Compiled, Failure> {
    let plain = |text: String| Failure {
        text,
        at: Vec::new(),
    };
    let mut sources = Sources::new();
    let source = Source::new("script", text).map_err(|e| plain(e.to_string()))?;
    sources.insert(source).map_err(|e| plain(e.to_string()))?;
    let mut diagnostics = Diagnostics::without_warnings();
    let mut options = Options::default();
    options.script(true);
    let mut loader = OneFile;
    let unit = rune::prepare(&mut sources)
        .with_source_loader(&mut loader)
        .with_context(ctx)
        .with_diagnostics(&mut diagnostics)
        .with_options(&options)
        .build();
    match unit {
        Ok(unit) if !diagnostics.has_error() => Ok(Compiled {
            unit: Arc::new(unit),
            sources,
        }),
        Ok(_) | Err(_) => Err(Failure {
            text: render(&diagnostics, &sources),
            at: error_offsets(&diagnostics),
        }),
    }
}

/// Where each fatal diagnostic points, with its message.
fn error_offsets(diagnostics: &Diagnostics) -> Vec<(usize, String)> {
    use rune::ast::Spanned;
    let mut at = Vec::new();
    for diagnostic in diagnostics.diagnostics() {
        let Diagnostic::Fatal(fatal) = diagnostic else {
            continue;
        };
        match fatal.kind() {
            FatalDiagnosticKind::CompileError(e) => {
                at.push((e.span().range().start, e.to_string()))
            }
            FatalDiagnosticKind::LinkError(LinkerError::MissingFunction {
                hash, spans, ..
            }) => {
                let why = format!("missing function {hash}");
                at.extend(
                    spans
                        .iter()
                        .map(|(span, _)| (span.range().start, why.clone())),
                );
            }
            _ => {}
        }
    }
    at
}

/// A script is one file (ADR-0228): `mod name;` loads nothing, whatever
/// the source's path — refused here, never left to Rune's filesystem
/// loader.
struct OneFile;

impl rune::compile::SourceLoader for OneFile {
    fn load(
        &mut self,
        _root: &rune::alloc::path::Path,
        item: &rune::Item,
        span: &dyn rune::ast::Spanned,
    ) -> rune::compile::Result<Source> {
        Err(rune::compile::Error::msg(
            span,
            format!("`mod {item};` is not supported: a script is one file"),
        ))
    }
}

/// Diagnostics as plain text.
fn render(diagnostics: &Diagnostics, sources: &Sources) -> String {
    let mut out = Buffer::no_color();
    match diagnostics.emit(&mut out, sources) {
        Ok(()) => String::from_utf8_lossy(out.as_slice())
            .trim_end()
            .to_string(),
        Err(e) => format!("the script does not compile ({e})"),
    }
}

/// A runtime error as plain text, with its source location when known.
pub(super) fn render_vm_error(error: &rune::runtime::VmError, sources: &Sources) -> String {
    let mut out = Buffer::no_color();
    match error.emit(&mut out, sources) {
        Ok(()) => String::from_utf8_lossy(out.as_slice())
            .trim_end()
            .to_string(),
        Err(_) => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use rune::compile::SourceLoader;

    /// The loader refuses outright, whatever it is asked for: a source with
    /// a path never reaches the filesystem.
    #[test]
    fn the_loader_never_loads() {
        let item = rune::ItemBuf::with_item(["other"]).unwrap();
        let root = rune::alloc::path::Path::new("/tmp/x.rn");
        let span = rune::ast::Span::new(0, 1);
        let err = super::OneFile.load(root, &item, &span).unwrap_err();
        assert!(err.to_string().contains("a script is one file"), "{err}");
    }
}
