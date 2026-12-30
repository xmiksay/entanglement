//! The run's source and its compile (#1019). The script runs as one
//! function body (Rune's script mode): its top-level statements execute in
//! order and the last expression is its value. A prefix on its first line
//! binds `args`; each library the script reaches is appended after it as
//! `mod <library> { … }` (ADR-0271) — items are hoisted, so every line of
//! the script keeps its number.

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
    pub unit: Arc<Unit>,
    pub sources: Sources,
}

/// Compile `script` plus `libs` against `ctx`. A library an error points
/// into is left out — logged with its name — and the rest compiled again,
/// so a broken library costs only the scripts that call it. `Err` is the
/// rendered diagnostics, with a note for each left-out library the error
/// names.
pub(super) fn compile(ctx: &Context, script: &str, libs: &[Library]) -> Result<Compiled, String> {
    let mut kept: Vec<&Library> = libs.iter().collect();
    let mut dropped: Vec<(String, String)> = Vec::new();
    loop {
        let (text, ranges) = assemble(script, &kept);
        // Every part was checked as it came in; this bounds the whole, so no
        // path reaches Rune's recursive parser with a source it overflows on.
        super::nesting::check_run(&text)?;
        let failure = match build(ctx, text) {
            Ok(compiled) => return Ok(compiled),
            Err(failure) => failure,
        };
        let bad: Vec<usize> = (0..kept.len())
            .filter(|&i| failure.at.iter().any(|&at| ranges[i].contains(&at)))
            .collect();
        if bad.is_empty() {
            let mut text = failure.text;
            let named: Vec<_> = dropped.iter().filter(|(n, _)| mentions(&text, n)).collect();
            for (name, why) in named {
                text.push_str(&format!(
                    "\nscript library `{name}` does not compile in this run and was left \
                     out:\n{why}"
                ));
            }
            return Err(text);
        }
        for &i in bad.iter().rev() {
            let lib = kept.remove(i);
            tracing::warn!(
                library = %lib.name,
                "script library left out of this run: it does not compile:\n{}",
                failure.text
            );
            dropped.push((lib.name.clone(), failure.text.clone()));
        }
    }
}

/// The run's text, and each library's byte range in it.
fn assemble(script: &str, libs: &[&Library]) -> (String, Vec<Range<usize>>) {
    // No newline after the prefix: line 1 of the error snippets stays the
    // script's line 1 (only its columns shift by the prefix). Rune's script
    // mode takes no `//!` inner docs anywhere in a body, prefix or not.
    let mut text = format!("let args = {ARGS_FN}(); {script}\n");
    let mut ranges = Vec::with_capacity(libs.len());
    for lib in libs {
        // Inside `mod a`, a bare `b::f()` would resolve under `a`: every
        // other library a source names is imported from the crate root. Not
        // `a` itself — that would clash with an `a::a` function; a library
        // calls its own functions bare.
        let uses: String = libs
            .iter()
            .filter(|other| other.name != lib.name && mentions(lib.source(), &other.name))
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
/// points (byte offsets into the run's text).
struct Failure {
    text: String,
    at: Vec<usize>,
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

/// Where each fatal diagnostic points.
fn error_offsets(diagnostics: &Diagnostics) -> Vec<usize> {
    use rune::ast::Spanned;
    let mut at = Vec::new();
    for diagnostic in diagnostics.diagnostics() {
        let Diagnostic::Fatal(fatal) = diagnostic else {
            continue;
        };
        match fatal.kind() {
            FatalDiagnosticKind::CompileError(e) => at.push(e.span().range().start),
            FatalDiagnosticKind::LinkError(LinkerError::MissingFunction { spans, .. }) => {
                at.extend(spans.iter().map(|(span, _)| span.range().start));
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
