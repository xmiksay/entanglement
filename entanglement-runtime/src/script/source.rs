//! The run's source and its compile (#1019). The script runs as one
//! function body (Rune's script mode): its top-level statements execute in
//! order and the last expression is its value. A prefix on its first line
//! binds `args`; the skill modules are appended after it — items are
//! hoisted, so every line of the script keeps its number.

use std::sync::Arc;

use rune::runtime::Unit;
use rune::termcolor::Buffer;
use rune::{Context, Diagnostics, Options, Source, Sources};

use super::context::ARGS_FN;

/// A compiled run: its unit, and the sources an error is rendered against.
pub(super) struct Compiled {
    pub unit: Arc<Unit>,
    pub sources: Sources,
}

/// Compile `script` (plus the `skill` module source, [`super::namespaces::
/// skill_source`]) against `ctx`. `Err` is the rendered diagnostics.
pub(super) fn compile(ctx: &Context, script: &str, skills: &str) -> Result<Compiled, String> {
    // No newline after the prefix: line 1 of the error snippets stays the
    // script's line 1 (only its columns shift by the prefix). Rune's script
    // mode takes no `//!` inner docs anywhere in a body, prefix or not.
    let text = format!("let args = {ARGS_FN}(); {script}\n{skills}");
    // Every part was checked as it came in; this bounds the whole, so no
    // path reaches Rune's recursive parser with a source it overflows on.
    super::nesting::check_run(&text)?;
    let mut sources = Sources::new();
    let source = Source::new("script", text).map_err(|e| e.to_string())?;
    sources.insert(source).map_err(|e| e.to_string())?;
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
        Ok(_) | Err(_) => Err(render(&diagnostics, &sources)),
    }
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
