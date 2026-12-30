//! Composing a script's tool output: the rendered return value or error —
//! a run's only two outcomes (#1019: `print` output is not part of it).

use crate::output::truncate_head_tail;
use crate::tools::ToolRegistry;

use super::engine::Ended;
use super::spec;

/// Compose the tool output: the return value (or the error), bounded to
/// [`crate::output::MAX_OUTPUT_BYTES`] with a head+tail split (#622).
pub(super) fn format_output(ended: Ended, tools: &ToolRegistry) -> (String, bool) {
    let (line, is_error) = result_line(ended, tools);
    (truncate_head_tail(line), is_error)
}

/// The final `=> <value>` / `script error: …` line for a run — shared by the
/// blocking composition above and the background path (#637), whose final
/// poll carries it.
///
/// A script that named a function or module the context does not bind gets
/// the binding reference for `tools` appended: that is the "guessed the
/// wrong binding" failure, and the catalogue lets the model self-correct on
/// its next call. It rides the tail of the output, which survives
/// `truncate_head_tail`.
pub(super) fn result_line(ended: Ended, tools: &ToolRegistry) -> (String, bool) {
    match ended {
        Ended::Value(value) => (format!("=> {}", value.text), false),
        Ended::Error { text, names, .. } => {
            let hint = if names {
                spec::binding_hint(tools)
            } else {
                String::new()
            };
            (format!("script error: {text}{hint}"), true)
        }
        Ended::TimedOut(text) => (format!("script error: {text}"), true),
        Ended::Stopped => ("script error: script stopped".to_string(), true),
    }
}
