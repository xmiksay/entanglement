//! The host tools' script functions (#933, module paths since #1019): the
//! library's engine binds no file or process function of its own, so each
//! tool declares the async functions it is callable as
//! ([`Tool::script_bindings`]). Every call climbs the same dispatch seam as a
//! direct one (ADR-0227). The `doc` lines are what the `script` spec lists
//! under "Host bindings".
//!
//! Where `rune-modules` has an IO API the binding keeps its shape —
//! `fs::read_to_string(path)` (exact content, as `rune-modules`' `fs`) and
//! `fs::write(path, contents)` (the `std::fs::write` shape `rune-modules`
//! lacks); `bash` backs the runtime's `process::Command`
//! ([`BASH_COMMAND`]). Every tool with no such API lives under
//! `host::`. Rune has no overloading, so optional inputs ride a trailing
//! options object on a `<fn>_with` variant (`#{path: "src"}`) — except
//! `bash`, whose optional keys include `background`, a detached job a script
//! must not start: it takes its one option, `workdir`, positionally
//! (`host::bash_in`).
//!
//! [`Tool::script_bindings`]: entanglement_runtime::Tool::script_bindings

use entanglement_runtime::host_ns::{CommandOutput, ScriptArg, ScriptBinding, ScriptCommand};

use ScriptArg::{Map, Str};

const fn text(
    path: &'static str,
    params: &'static [(&'static str, ScriptArg)],
    doc: &'static str,
) -> ScriptBinding {
    ScriptBinding {
        path,
        params,
        json: false,
        budget_key: None,
        doc,
    }
}

/// The structured search variants (ADR-0206): the reply is parsed into a
/// script object, not a newline-joined string a script would hand-parse.
const fn json(
    path: &'static str,
    params: &'static [(&'static str, ScriptArg)],
    doc: &'static str,
) -> ScriptBinding {
    ScriptBinding {
        json: true,
        ..text(path, params, doc)
    }
}

// The escape-root note rides on the `read` lines, the file bindings a model
// reaches for first: the library's intro only says "any check the host
// adds", since the gate is skutter's (#968).
pub const READ: &[ScriptBinding] = &[
    text(
        "host::read",
        &[("path", Str)],
        r#"host::read(path).await -> Ok("{lineno}: {line}" text), NOT parseable as JSON/YAML — use fs::read_to_string for that
a path outside the project root asks first (the escape-root gate), as edits and writes do"#,
    ),
    text(
        "host::read_with",
        &[("path", Str), ("options", Map)],
        "host::read_with(path, #{offset, limit}).await -> as host::read, from line `offset` (1-based), at most `limit` lines",
    ),
];

/// Graded as `read` inside the root; out of it the call fails with no
/// escape-root card ([`super::read::ReadRawTool`]).
pub const READ_RAW: &[ScriptBinding] = &[text(
    "fs::read_to_string",
    &[("path", Str)],
    "fs::read_to_string(path).await -> Ok(the exact file content), for json/yaml/toml::from_string (graded as `read`); project root only: a path outside it is an Err with no escape-root card, use host::read there",
)];

pub const GLOB: &[ScriptBinding] = &[
    text(
        "host::glob",
        &[("pattern", Str)],
        "host::glob(pattern).await -> Ok(newline-joined text of matching paths)",
    ),
    text(
        "host::glob_with",
        &[("pattern", Str), ("options", Map)],
        "host::glob_with(pattern, #{path, exclude}).await -> as host::glob under base dir `path`, minus the `exclude` globs",
    ),
];

pub const GREP: &[ScriptBinding] = &[
    text(
        "host::grep",
        &[("pattern", Str)],
        "host::grep(pattern).await -> Ok(newline-joined text of matching lines)",
    ),
    text(
        "host::grep_with",
        &[("pattern", Str), ("options", Map)],
        "host::grep_with(pattern, #{path, exclude, case_insensitive}).await -> as host::grep, `path` a directory or a glob filter",
    ),
];

pub const GLOB_JSON: &[ScriptBinding] = &[
    json(
        "host::glob_json",
        &[("pattern", Str)],
        "host::glob_json(pattern).await -> Ok(#{files: path-string array, notices: string array}); same walk as host::glob, structured (empty files + a notice is the zero-match shape); grades as glob — prefer it over hand-splitting glob's newline text",
    ),
    json(
        "host::glob_json_with",
        &[("pattern", Str), ("options", Map)],
        "host::glob_json_with(pattern, #{path, exclude}).await -> as host::glob_json, with host::glob_with's options",
    ),
];

pub const GREP_JSON: &[ScriptBinding] = &[
    json(
        "host::grep_json",
        &[("pattern", Str)],
        "host::grep_json(pattern).await -> Ok(#{matches: {path, lineno, line} record array, notices: string array}); same scan as host::grep, structured; grades as grep — prefer it over hand-splitting grep's newline text",
    ),
    json(
        "host::grep_json_with",
        &[("pattern", Str), ("options", Map)],
        "host::grep_json_with(pattern, #{path, exclude, case_insensitive}).await -> as host::grep_json, with host::grep_with's options",
    ),
];

pub const EDIT: &[ScriptBinding] = &[
    text(
        "host::edit",
        &[("path", Str), ("oldString", Str), ("newString", Str)],
        "host::edit(path, old, new).await -> replace the one occurrence of `old`; never cut by the script budget",
    ),
    text(
        "host::edit_with",
        &[
            ("path", Str),
            ("oldString", Str),
            ("newString", Str),
            ("options", Map),
        ],
        "host::edit_with(path, old, new, #{replaceAll: true}).await -> as host::edit, every occurrence",
    ),
];

pub const WRITE: &[ScriptBinding] = &[text(
    "fs::write",
    &[("path", Str), ("content", Str)],
    "fs::write(path, contents).await -> replace the whole file (Ok(the tool's confirmation text)); never cut by the script budget",
)];

/// `timeout` carries the script's remaining budget (#419): a child process
/// in flight outlives a dropped script future. `host::bash_in` fills the
/// same field a `bash{pattern}` rule and the escape-root check read
/// (ADR-0130).
pub const BASH: &[ScriptBinding] = &[
    ScriptBinding {
        budget_key: Some("timeout"),
        ..text(
            "host::bash",
            &[("command", Str)],
            "host::bash(command).await -> Ok(the output text) of sh -c, bounded by the script's remaining budget (process::Command for argv-style calls)",
        )
    },
    ScriptBinding {
        budget_key: Some("timeout"),
        ..text(
            "host::bash_in",
            &[("command", Str), ("workdir", Str)],
            "host::bash_in(command, workdir).await -> as host::bash in `workdir`, which is what a workdir-scoped permission rule matches",
        )
    },
];

/// `bash` backs `process::Command`: the quoted command line lands in
/// `command`, `current_dir` in `workdir` (what a workdir-scoped rule and the
/// escape-root check read) and `timeout` gets the remaining budget (#419).
/// Its text is split back into the command's parts ([`split_bash_output`]).
pub const BASH_COMMAND: ScriptCommand = ScriptCommand {
    command_key: "command",
    workdir_key: Some("workdir"),
    budget_key: Some("timeout"),
    split_output: Some(split_bash_output),
};

/// The `[stderr]` marker `bash` puts between its two streams.
const STDERR_MARK: &str = "[stderr]\n";

/// `bash`'s one text — an optional capture-warning line, the `[exit N]` (or
/// `[killed: …]`) header, stdout, then a `[stderr]` block — back into the
/// command's parts, so a script's `output().await?.stdout` is the clean
/// stdout. The warning and a `[killed: …]` header are diagnostics: they go
/// to `stderr`. Best effort: a stream that itself prints `[stderr]` on a
/// line moves the split, and the tool's own tail/byte bounds still apply.
fn split_bash_output(text: &str, exit_code: Option<i32>) -> CommandOutput {
    let mut rest = text;
    let mut stderr = String::new();
    while rest.starts_with("[warning: ") {
        let end = rest.find('\n').map_or(rest.len(), |i| i + 1);
        stderr.push_str(&rest[..end]);
        rest = &rest[end..];
    }
    if rest.starts_with("[exit ") || rest.starts_with("[killed: ") {
        let end = rest.find('\n').map_or(rest.len(), |i| i + 1);
        if rest.starts_with("[killed: ") {
            stderr.push_str(&rest[..end]);
        }
        rest = &rest[end..];
    }
    let stdout = match rest.rfind(STDERR_MARK) {
        Some(at) => {
            stderr.push_str(&rest[at + STDERR_MARK.len()..]);
            &rest[..at]
        }
        None => rest,
    };
    CommandOutput {
        code: exit_code,
        stdout: stdout.to_string(),
        stderr,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(text: &str, code: Option<i32>) -> (Option<i32>, String, String) {
        let out = split_bash_output(text, code);
        (out.code, out.stdout, out.stderr)
    }

    /// #1019: `process::Command`'s `stdout` is the command's own stdout —
    /// no `[exit N]` header — and `stderr` is the `[stderr]` block.
    #[test]
    fn bash_text_splits_into_status_stdout_and_stderr() {
        let none = String::new();
        assert_eq!(
            split("[exit 0]\nhello\n", Some(0)),
            (Some(0), "hello\n".into(), none.clone())
        );
        assert_eq!(
            split("[exit 2]\nout\n[stderr]\nboom\n", Some(2)),
            (Some(2), "out\n".into(), "boom\n".into())
        );
        // A stdout with no final newline runs straight into the marker.
        assert_eq!(
            split("[exit 1]\nabc[stderr]\nboom\n", Some(1)),
            (Some(1), "abc".into(), "boom\n".into())
        );
        assert_eq!(
            split("[exit 0]\n", Some(0)),
            (Some(0), none.clone(), none.clone())
        );
    }

    /// The capture warning and a timeout's `[killed: …]` header are
    /// diagnostics, never stdout.
    #[test]
    fn diagnostics_go_to_stderr() {
        let (code, stdout, stderr) = split(
            "[warning: output capture failed — broken pipe]\n[exit 0]\npartial",
            Some(0),
        );
        assert_eq!((code, stdout.as_str()), (Some(0), "partial"));
        assert!(
            stderr.starts_with("[warning: output capture failed"),
            "{stderr}"
        );
        let (code, stdout, stderr) = split(
            "[killed: timed out after 3s]\nsofar\n[stderr]\nlate\n",
            None,
        );
        assert_eq!((code, stdout.as_str()), (None, "sofar\n"));
        assert_eq!(stderr, "[killed: timed out after 3s]\nlate\n");
    }
}
