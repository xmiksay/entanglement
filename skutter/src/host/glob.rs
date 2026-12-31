//! `glob` — list files matching a glob pattern (e.g. `**/*.rs`), paths
//! relative to the working directory. A bare directory pattern lists it
//! recursively and a zero-result call always explains itself (ADR-0150).

use super::list_files_with_extra_roots;
use crate::capability::Capability;
use crate::output::truncate_output;
use crate::path_grading::SessionWorkdirs;
use crate::state::ExtraRootStore;
use crate::tools::{ArgKind, PermissionScope, Tool};
use anyhow::{Context, Result};
use async_trait::async_trait;
use entanglement_core::{ContentPart, SessionId};
use serde::Deserialize;
use std::borrow::Cow;
use std::sync::Arc;

pub struct GlobTool {
    root: std::path::PathBuf,
    /// Keeps a match outside the root that a durable `read` entry covers
    /// (ADR-0132). `None` keeps strict containment.
    extra_roots: Option<Arc<ExtraRootStore>>,
    workdirs: Option<SessionWorkdirs>,
}

impl GlobTool {
    pub fn new(root: std::path::PathBuf) -> Self {
        Self {
            root,
            extra_roots: None,
            workdirs: None,
        }
    }

    /// Keep matches under a directory with a durable `read` entry in
    /// `extra` — see [`super::list_files_with_extra_roots`].
    pub fn with_extra_roots(mut self, extra: Arc<ExtraRootStore>) -> Self {
        self.extra_roots = Some(extra);
        self
    }

    /// Print paths relative to the calling session's workdir (#764,
    /// ADR-0224) — the base its relative arguments resolve against — so a
    /// listed path can be passed straight back.
    pub fn with_workdirs(mut self, workdirs: SessionWorkdirs) -> Self {
        self.workdirs = Some(workdirs);
        self
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobInput {
    pattern: String,
    /// Base directory the pattern is resolved under (Claude-Code `Glob.path`
    /// compat, ADR-0150). Absent → the working root.
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    exclude: Vec<String>,
}

#[async_trait]
impl Tool for GlobTool {
    fn join_workdir(
        &self,
        args: &mut serde_json::Map<String, serde_json::Value>,
        base: &str,
    ) -> bool {
        join_workdir(args, base)
    }

    /// The search pattern, itself a path glob, with the optional `path`
    /// base joined on exactly as the walk resolves it (ADR-0150), so a
    /// `glob(src/**)` rule sees the string the walk uses. No
    /// `escape_target`: a search never asks to leave the root, its walk
    /// drops what lies outside (ADR-0132).
    fn permission_scope(&self) -> PermissionScope {
        PermissionScope::arg(ArgKind::Path)
    }

    fn permission_arg(&self, input: &str) -> Option<String> {
        let value: serde_json::Value = serde_json::from_str(input).ok()?;
        let pattern = value.get("pattern")?.as_str()?;
        let base = value.get("path").and_then(|p| p.as_str());
        Some(joined_pattern(base, pattern))
    }

    fn script_bindings(&self) -> &'static [entanglement_runtime::tool_binding::ScriptBinding] {
        super::script_bindings::GLOB
    }
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("glob")
    }
    fn capabilities(&self) -> &'static [Capability] {
        &[Capability::Read]
    }
    fn description(&self) -> &str {
        "List files matching a glob pattern (e.g. `**/*.rs`) relative to the \
         working directory. A bare directory path lists it recursively; brace \
         sets like `**/*.{rs,md}` expand. Returns matching paths, one per \
         line. `.git` is always excluded; an optional `exclude` list of glob \
         patterns filters out additional paths."
    }
    fn schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Glob pattern (`**/*.rs`, `src/**/*.{toml,yml}`) or a bare directory path (listed recursively)."
                },
                "path": {
                    "type": "string",
                    "description": "Optional base directory to resolve `pattern` under (default: the working root)."
                },
                "exclude": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Glob patterns to exclude from results, e.g. `[\"target/**\", \"node_modules/**\"]`."
                }
            },
            "required": ["pattern"]
        })
    }
    async fn run(&self, input: &str) -> Result<String> {
        self.search(input, &self.root)
    }
    async fn run_for_session(
        &self,
        session: &SessionId,
        _request_id: &str,
        input: &str,
    ) -> Result<Vec<ContentPart>> {
        let shown = SessionWorkdirs::display_root(self.workdirs.as_ref(), session, &self.root);
        Ok(crate::tools::text_parts(self.search(input, &shown)?))
    }
}

impl GlobTool {
    /// The walk, with result paths relative to `shown`.
    fn search(&self, input: &str, shown: &std::path::Path) -> Result<String> {
        let parsed: GlobInput = serde_json::from_str(input)
            .context("invalid input to glob: expected {\"pattern\": string, ...}")?;
        let pattern = joined_pattern(parsed.path.as_deref(), &parsed.pattern);
        tracing::debug!(pattern = %pattern, root = %self.root.display(), "glob tool executing");
        let list = list_files_with_extra_roots(
            &self.root,
            &pattern,
            &parsed.exclude,
            self.extra_roots.as_deref(),
        )?;
        tracing::debug!(
            files = list.files.len(),
            matched_dirs = list.matched_dirs,
            skipped_errors = list.skipped_errors,
            out_of_root = list.out_of_root,
            "glob tool enumerated entries",
        );
        let mut out = String::new();
        for p in &list.files {
            let rel = p.strip_prefix(shown).unwrap_or(p);
            out.push_str(&rel.to_string_lossy());
            out.push('\n');
        }
        if out.is_empty() {
            // A zero-result call always explains itself (ADR-0016, extended by
            // ADR-0150): to the model an empty string is indistinguishable
            // from a typo'd pattern, so name the cause instead.
            if list.matched_dirs > 0 {
                let dirs_word = if list.matched_dirs == 1 {
                    "directory"
                } else {
                    "directories"
                };
                let suggested = suggest_files_pattern(&pattern);
                return Ok(format!(
                    "pattern `{}` matched {} {} but no files (files are filtered out). \
                     Try `{}` to list files inside those directories.",
                    pattern, list.matched_dirs, dirs_word, suggested,
                ));
            }
            if list.skipped_errors > 0 {
                return Ok(format!(
                    "pattern `{}` matched no files; {} entries were skipped due to read errors \
                     (see engine logs with `RUST_LOG=entanglement_core::host=warn`).",
                    pattern, list.skipped_errors,
                ));
            }
            let mut msg = format!("pattern `{pattern}` matched no files.");
            if list.out_of_root > 0 {
                msg.push_str(&format!(
                    " {} match(es) outside the project root were excluded.",
                    list.out_of_root,
                ));
            }
            if list.scan_capped {
                msg.push_str(
                    " The walk stopped after scanning 100000 entries — narrow the pattern.",
                );
            }
            return Ok(msg);
        }
        // Truncate first so the cap notice survives the head-only byte cut.
        let mut result = truncate_output(out);
        if list.capped {
            result.push_str("\n[capped at 1000 results — narrow the pattern]");
        }
        if list.scan_capped {
            result.push_str("\n[walk stopped after scanning 100000 entries — narrow the pattern]");
        }
        tracing::debug!(output_len = result.len(), "glob tool result");
        Ok(result)
    }
}

/// Resolve the optional `path` base directory onto `pattern` — the same
/// string the permission layer grades (ADR-0150). An empty/blank base is
/// ignored rather than joined: a leading `/` would re-root the walk at the
/// filesystem root via `Path::join`.
pub(crate) fn joined_pattern(base: Option<&str>, pattern: &str) -> String {
    match base.map(|b| b.trim_end_matches('/')) {
        Some(b) if !b.is_empty() => format!("{b}/{pattern}"),
        _ => pattern.to_string(),
    }
}

/// `glob`'s path grading (ADR-0224), shared by `glob_json`: a relative
/// `path` joins onto the workdir, an absent one becomes it — unless an
/// absolute `pattern` already names where to search.
pub(crate) fn join_workdir(
    args: &mut serde_json::Map<String, serde_json::Value>,
    base: &str,
) -> bool {
    let absolute_pattern = args
        .get("pattern")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|p| std::path::Path::new(p).is_absolute());
    if absolute_pattern && !args.contains_key("path") {
        return false;
    }
    crate::path_grading::join_or_default(args, "path", base)
}

/// Suggest a pattern that will actually match files when the user-supplied one
/// matched only directories. Appends `/*` unless the pattern already ends in
/// `/*` (a `dir/*` or `**/*` shape — already trying to list files, so the
/// "matched only dirs" outcome is a real finding we just echo back).
pub(crate) fn suggest_files_pattern(pattern: &str) -> String {
    if pattern.ends_with("/*") {
        pattern.to_string()
    } else {
        format!("{pattern}/*")
    }
}

#[cfg(test)]
mod tests {
    use super::{joined_pattern, suggest_files_pattern, GlobTool};
    use crate::capability::Capability;
    use crate::tools::Tool;

    #[test]
    fn capability_is_read() {
        assert_eq!(
            GlobTool::new(std::env::temp_dir()).capabilities(),
            &[Capability::Read]
        );
    }

    #[test]
    fn suggest_appends_slash_star_for_bare_doublestar() {
        assert_eq!(suggest_files_pattern("**"), "**/*");
    }

    #[test]
    fn suggest_appends_for_dir_prefix() {
        assert_eq!(suggest_files_pattern("src/**"), "src/**/*");
    }

    #[test]
    fn suggest_leaves_existing_glob_alone() {
        assert_eq!(suggest_files_pattern("**/*"), "**/*");
        assert_eq!(suggest_files_pattern("src/**/*"), "src/**/*");
    }

    #[test]
    fn joined_pattern_prefixes_base_dir() {
        assert_eq!(joined_pattern(Some("src"), "**/*.rs"), "src/**/*.rs");
        assert_eq!(joined_pattern(Some("src/"), "*.rs"), "src/*.rs");
    }

    #[test]
    fn joined_pattern_ignores_blank_base() {
        assert_eq!(joined_pattern(None, "**/*.rs"), "**/*.rs");
        assert_eq!(joined_pattern(Some(""), "**/*.rs"), "**/*.rs");
        assert_eq!(joined_pattern(Some("/"), "**/*.rs"), "**/*.rs");
    }
}
