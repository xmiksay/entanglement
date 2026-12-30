//! `load_skill` — tier-2 skill loading (#115, epic #111, ADR-0037).
//!
//! One generic runtime-owned tool (not one tool per skill): the model calls
//! `load_skill { skill_name }` after picking a skill from `list_skills`
//! (ADR-0226; [`super::SkillRegistry::disclosures`] — the roster left the
//! system prompt).
//! The handler resolves it **deterministically** — never model reasoning:
//!
//! 1. Look the [`SkillMeta`] up by `name` in the startup index.
//! 2. Read the `SKILL.md` body and **substitute every relative payload path to an
//!    absolute one** before the text reaches the model. This closes Claude Code's
//!    known bug class (anthropics/claude-code#17741, #11011): the *model* resolving
//!    `references/x.md` against the wrong base and guessing. `SKILL_DIR` and the
//!    project root stay two strictly separate coordinate systems — a ref that does
//!    **not** resolve under the skill dir (a project-root path) is left untouched;
//!    there is no implicit CWD fallback.
//!
//! Unlike `agent`/`ask_user`, `load_skill` is a **real host tool** in the
//! [`ToolRegistry`](crate::tools::ToolRegistry), but `Capability::Control`
//! like the other discovery tools (ADR-0226): it reads only trusted skill
//! definitions, never an arbitrary path, so it is never graded. This handler
//! owns only resolution + substitution and returns the body as
//! an ordinary `tool_result` — never a spoofed user message, so the authorship
//! trail stays honest.
//!
//! **Provenance** (`skill_id`, tracked while a skill is "active" to feed the
//! `OutEvent::SkillActive` posture event and the audit trail — no longer a
//! tool mask, ADR-0194) is a runtime tool-execution-record field. This
//! handler surfaces `skill_id` in the result so the trail is already visible.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use entanglement_core::{ContentPart, SessionId};

use crate::capability::Capability;
use crate::tools::Tool;
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use regex::Regex;
use serde::Deserialize;

use super::{SessionSkills, SkillRegistry, SkillResolver};
use crate::tool_names::LOAD_SKILL_TOOL;

/// The `load_skill` host tool. Holds the shared, live-reloadable
/// [`SkillRegistry`] (#329: an `Arc<RwLock<..>>` so a definitions-dir change
/// swaps in a fresh registry without restarting the engine) and resolves a
/// `skill_name` against its *current* value deterministically.
pub struct LoadSkillTool {
    skills: SessionSkills,
    /// Whether the host serves `script` (#1029): off, a loaded skill's refs
    /// never point at running a `.rn`.
    script: bool,
    /// The embedder's description in place of [`DESCRIPTION`].
    description: Option<String>,
}

/// The default description: neutral about the host — it names no script
/// language, no library file and no tool the embedder may not have.
const DESCRIPTION: &str = "Load a skill's full instructions by name (list_skills shows them). \
    Returns the skill body with every file path resolved to an absolute path, plus a \
    list of its supporting files. Deterministic: the skill_name must match a listed \
    skill exactly.";

impl LoadSkillTool {
    pub fn new(registry: Arc<RwLock<Arc<SkillRegistry>>>) -> Self {
        Self {
            skills: SessionSkills::new(registry),
            script: true,
            description: None,
        }
    }

    /// Resolve each session's skills through `resolver` (ADR-0249), falling
    /// back to `registry`. The executor's
    /// [`skill_resolver`](crate::tool_runner::ToolExecutorBuilder::skill_resolver)
    /// already serves this itself (#998); construct it only to run
    /// `load_skill` outside the executor.
    pub fn with_resolver(
        registry: Arc<RwLock<Arc<SkillRegistry>>>,
        resolver: SkillResolver,
    ) -> Self {
        Self {
            skills: SessionSkills::new(registry).with_resolver(resolver),
            script: true,
            description: None,
        }
    }

    /// Whether the host serves `script` (#1029). Off, the tool never
    /// suggests running a skill's `.rn` file with it — pass `false` when the
    /// engine's [`script`](crate::EngineBuilder::script) knob is off.
    /// Default: on.
    pub fn script(mut self, enabled: bool) -> Self {
        self.script = enabled;
        self
    }

    /// Advertise the tool under `text` instead of the neutral default —
    /// one engine-wide text, so every session's surface stays identical.
    /// The executor-served `load_skill` takes it from
    /// [`load_skill_description`](crate::ToolExecutorBuilder::load_skill_description).
    pub fn with_description(mut self, text: impl Into<String>) -> Self {
        self.description = Some(text.into());
        self
    }
}

#[derive(Deserialize)]
struct LoadSkillInput {
    skill_name: String,
}

#[async_trait]
impl Tool for LoadSkillTool {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(LOAD_SKILL_TOOL)
    }
    fn capabilities(&self) -> &'static [Capability] {
        &[Capability::Control]
    }
    fn advertised(&self) -> bool {
        true
    }
    fn description(&self) -> &str {
        self.description.as_deref().unwrap_or(DESCRIPTION)
    }
    fn points_at_script(&self) -> bool {
        self.script
    }
    fn schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "skill_name": {
                    "type": "string",
                    "description": "Exact `name` of a skill from list_skills."
                }
            },
            "required": ["skill_name"]
        })
    }
    async fn run(&self, input: &str) -> Result<String> {
        // Snapshot the current registry `Arc` (cheap — a refcount bump)
        // rather than holding the lock across the lookup, so a concurrent
        // reload's write lock is never contended by this async call.
        load(&self.skills.live(), &skill_name(input)?, self.script)
    }

    async fn run_for_session(
        &self,
        session: &SessionId,
        _request_id: &str,
        input: &str,
    ) -> Result<Vec<ContentPart>> {
        let text = load(
            &self.skills.for_session(session),
            &skill_name(input)?,
            self.script,
        )?;
        Ok(crate::tools::text_parts(text))
    }
}

fn skill_name(input: &str) -> Result<String> {
    let parsed: LoadSkillInput = serde_json::from_str(input)
        .context("invalid input to load_skill: expected {\"skill_name\": string}")?;
    Ok(parsed.skill_name)
}

/// Parse the `skill_id: <name>\n` header a successful [`render`] result begins
/// with. `None` for anything else — in particular the "tool `load_skill`
/// failed: …" text [`crate::tools::ToolRegistry::execute`] synthesizes for an
/// `Err` (unknown skill) — so the runtime skill-active posture
/// (#400, ADR-0106; posture-only since ADR-0194) only activates on an actual
/// load, never a failed attempt.
pub fn parse_skill_id(content: &str) -> Option<&str> {
    content.strip_prefix("skill_id: ")?.lines().next()
}

/// Deterministic resolution of `skill_name` against `registry`. Pure over the
/// registry + filesystem so it is unit-tested directly (unknown skill /
/// path substitution). Separated from [`Tool::run`] for exactly that reason.
fn load(registry: &SkillRegistry, skill_name: &str, script: bool) -> Result<String> {
    let skill = registry
        .get(skill_name)
        .ok_or_else(|| anyhow!("unknown skill `{skill_name}`: it is not in the skill index"))?;
    Ok(render_skill_for(skill, script))
}

/// Render one skill's full instructions the way `load_skill` returns them
/// (ADR-0228): under a `skill_id` header, the path-substituted body, then
/// the `available_refs` listing. A skill is a description only — script
/// code is a script library, listed by `list_skills` (ADR-0271).
/// Shared by the model-facing [`load`] and the agent-definition **preload**
/// (#117), so a preloaded skill reads identically to one the model loads itself.
pub fn render_skill(skill: &super::SkillMeta) -> String {
    render_skill_for(skill, true)
}

/// [`render_skill`], pointing at `script` for a `.rn` ref only while the
/// host serves it (#1029).
pub fn render_skill_for(skill: &super::SkillMeta, script: bool) -> String {
    // Built-ins have no on-disk home (`root_dir == None`): they are single-file,
    // so there are no relative payload paths to resolve and no refs to list.
    let (content, refs) = match skill.root_dir.as_deref() {
        Some(dir) => (substitute_paths(&skill.body, dir), list_refs(dir)),
        None => (skill.body.clone(), Vec::new()),
    };
    render(
        &skill.name,
        skill.root_dir.as_deref(),
        &content,
        &refs,
        script,
    )
}

/// Rewrite relative payload paths in `body` to absolute paths under `skill_dir`.
///
/// Two mechanisms, both deterministic against the filesystem at load time:
/// - the explicit `${SKILL_DIR}` / `$SKILL_DIR` placeholder → the absolute skill
///   directory (an author's unambiguous escape hatch);
/// - any relative path token that **resolves to an existing entry under the skill
///   dir** → its absolute path. A token that does not resolve there (a
///   project-root ref like `src/main.rs`) is a different coordinate system and is
///   left untouched — no implicit CWD fallback.
fn substitute_paths(body: &str, skill_dir: &Path) -> String {
    let dir_str = skill_dir.to_string_lossy();
    let body = body
        .replace("${SKILL_DIR}", &dir_str)
        .replace("$SKILL_DIR", &dir_str);

    static PATH_TOKEN: OnceLock<Regex> = OnceLock::new();
    // A path-ish token: starts with a word char or `.`, may contain `/._-`. The
    // existence probe below is what actually decides a rewrite, so the regex only
    // needs to bound candidates loosely.
    let re = PATH_TOKEN.get_or_init(|| Regex::new(r"[A-Za-z0-9_.][A-Za-z0-9_./-]*").unwrap());

    re.replace_all(&body, |caps: &regex::Captures| {
        let tok = &caps[0];
        // Strip trailing sentence punctuation so `references/x.md.` at a line end
        // still probes `references/x.md` and keeps the `.` as a literal suffix.
        let path = tok.trim_end_matches(['.', ',', ';', ':', ')']);
        let suffix = &tok[path.len()..];
        // Only relative, slash-bearing tokens are payload-path candidates; a bare
        // word (`read`) or an already-absolute path is never rewritten.
        if path.is_empty() || Path::new(path).is_absolute() || !path.contains('/') {
            return tok.to_string();
        }
        let candidate = skill_dir.join(path);
        if candidate.exists() {
            format!("{}{suffix}", candidate.display())
        } else {
            tok.to_string()
        }
    })
    .into_owned()
}

/// Absolute paths of every supporting file under `skill_dir` (recursively),
/// excluding the top-level `SKILL.md` marker. Sorted for a stable listing.
fn list_refs(skill_dir: &Path) -> Vec<PathBuf> {
    let mut refs = Vec::new();
    collect_refs(skill_dir, skill_dir, &mut refs);
    refs.sort();
    refs
}

fn collect_refs(root: &Path, dir: &Path, refs: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            collect_refs(root, &path, refs);
        } else if meta.is_file() {
            // The SKILL.md at the skill root is the marker, not a reference.
            let is_marker = path.parent() == Some(root)
                && path.file_name().and_then(|n| n.to_str()) == Some(super::SKILL_FILE);
            if !is_marker {
                refs.push(path);
            }
        }
    }
}

/// Render the tool result: `skill_id` + skill dir header, the path-substituted
/// body, then the (loaded-on-demand) reference listing.
fn render(
    name: &str,
    skill_dir: Option<&Path>,
    content: &str,
    refs: &[PathBuf],
    script: bool,
) -> String {
    let mut out = String::new();
    out.push_str(&format!("skill_id: {name}\n"));
    if let Some(dir) = skill_dir {
        out.push_str(&format!("skill_dir: {}\n", dir.display()));
    }
    out.push('\n');
    out.push_str(content.trim_end());
    out.push_str("\n\n");
    if refs.is_empty() {
        out.push_str("available_refs: none");
    } else if script {
        out.push_str(
            "available_refs (read on demand; run a `.rn` script \
             with `script` {\"path\": ..., \"args\": {...}}):\n",
        );
        push_refs(&mut out, refs);
    } else {
        out.push_str("available_refs (read on demand):\n");
        push_refs(&mut out, refs);
    }
    out
}

fn push_refs(out: &mut String, refs: &[PathBuf]) {
    for r in refs {
        out.push_str(&format!("- {}\n", r.display()));
    }
    // Trim the trailing newline for a tidy result.
    out.truncate(out.trim_end().len());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::SkillMeta;

    fn skill(name: &str, root_dir: Option<PathBuf>, body: &str) -> SkillMeta {
        SkillMeta {
            name: name.into(),
            description: "d".into(),
            root_dir,
            body: body.into(),
        }
    }

    fn registry(skills: Vec<SkillMeta>) -> SkillRegistry {
        let mut reg = SkillRegistry::default();
        for s in skills {
            reg.insert(s);
        }
        reg
    }

    #[test]
    fn capability_is_control() {
        let reg = Arc::new(RwLock::new(Arc::new(SkillRegistry::default())));
        assert_eq!(
            LoadSkillTool::new(reg).capabilities(),
            &[Capability::Control]
        );
    }

    #[test]
    fn parse_skill_id_reads_the_header_of_a_successful_load() {
        let reg = registry(vec![skill("commit", None, "run `git commit`")]);
        let out = load(&reg, "commit", true).unwrap();
        assert_eq!(parse_skill_id(&out), Some("commit"));
    }

    #[test]
    fn parse_skill_id_is_none_for_a_failed_load() {
        // Mirrors the `tool `load_skill` failed: …` text `ToolRegistry::execute`
        // synthesizes for an `Err` — no `skill_id:` header to parse.
        let reg = registry(vec![]);
        let err = load(&reg, "nope", true).unwrap_err();
        let synthesized = format!("tool `load_skill` failed: {err:#}");
        assert_eq!(parse_skill_id(&synthesized), None);
    }

    #[test]
    fn unknown_skill_is_an_error() {
        let reg = registry(vec![]);
        let err = load(&reg, "nope", true).unwrap_err();
        assert!(format!("{err:#}").contains("unknown skill"), "got: {err:#}");
    }

    #[test]
    fn built_in_body_returned_verbatim_with_skill_id() {
        // No root_dir ⇒ no substitution, no refs.
        let reg = registry(vec![skill("commit", None, "run `git commit`")]);
        let out = load(&reg, "commit", true).unwrap();
        assert!(out.contains("skill_id: commit"), "got: {out}");
        assert!(out.contains("run `git commit`"), "got: {out}");
        assert!(out.contains("available_refs: none"), "got: {out}");
    }

    #[test]
    fn relative_refs_become_absolute_project_refs_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("myskill");
        std::fs::create_dir_all(skill_dir.join("references")).unwrap();
        std::fs::write(skill_dir.join("references/guide.md"), "g").unwrap();

        // Body mixes a skill-dir ref (exists under the skill dir), a project-root
        // ref (does not), and a placeholder.
        let body = "See references/guide.md for details. Edit src/main.rs. Dir is ${SKILL_DIR}.";
        let reg = registry(vec![skill("myskill", Some(skill_dir.clone()), body)]);
        let out = load(&reg, "myskill", true).unwrap();

        let abs_ref = skill_dir.join("references/guide.md");
        assert!(
            out.contains(&abs_ref.display().to_string()),
            "relative ref not made absolute; got: {out}"
        );
        // The trailing period after the ref is preserved as a literal.
        assert!(
            out.contains(&format!("{} for details", abs_ref.display())),
            "trailing punctuation dropped; got: {out}"
        );
        // Project-root ref lives in a separate coordinate system — untouched.
        assert!(
            out.contains("src/main.rs"),
            "project-root ref must not be rewritten; got: {out}"
        );
        assert!(
            !out.contains(&skill_dir.join("src/main.rs").display().to_string()),
            "project-root ref wrongly resolved under skill dir; got: {out}"
        );
        // ${SKILL_DIR} placeholder resolved to the absolute skill dir.
        assert!(
            out.contains(&format!("Dir is {}", skill_dir.display())),
            "placeholder not substituted; got: {out}"
        );
    }

    #[test]
    fn available_refs_list_supporting_files_not_skill_md() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("myskill");
        std::fs::create_dir_all(skill_dir.join("references")).unwrap();
        std::fs::create_dir_all(skill_dir.join("scripts")).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "marker").unwrap();
        std::fs::write(skill_dir.join("references/a.md"), "a").unwrap();
        std::fs::write(skill_dir.join("scripts/run.sh"), "s").unwrap();

        let reg = registry(vec![skill("myskill", Some(skill_dir.clone()), "body")]);
        let out = load(&reg, "myskill", true).unwrap();

        assert!(out.contains("available_refs"), "got: {out}");
        assert!(
            out.contains(&skill_dir.join("references/a.md").display().to_string()),
            "got: {out}"
        );
        assert!(
            out.contains(&skill_dir.join("scripts/run.sh").display().to_string()),
            "got: {out}"
        );
        // The marker file is not a reference.
        assert!(
            !out.contains(&skill_dir.join("SKILL.md").display().to_string()),
            "SKILL.md must not be listed as a ref; got: {out}"
        );
    }

    /// #1029: with `script` off a skill's refs never point at running a
    /// `.rn` file (the description names no tool either way, #1022); the
    /// refs are still listed.
    #[test]
    fn without_script_nothing_points_at_a_script_run() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("myskill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "marker").unwrap();
        std::fs::write(skill_dir.join("x.rn"), "1").unwrap();
        let reg = registry(vec![skill("myskill", Some(skill_dir.clone()), "body")]);

        let off = load(&reg, "myskill", false).unwrap();
        assert!(off.contains("available_refs (read on demand):\n- "));
        assert!(
            off.contains(&skill_dir.join("x.rn").display().to_string()),
            "{off}"
        );
        assert!(!off.contains("`script`"), "{off}");
        assert!(load(&reg, "myskill", true).unwrap().contains("`script`"));
    }

    /// #1022: the default description is neutral — no language, no library
    /// file, no `read` tool, the same with `script` on or off — and an
    /// embedder's text replaces it.
    #[test]
    fn the_description_is_neutral_and_overridable() {
        let live = Arc::new(RwLock::new(Arc::new(SkillRegistry::default())));
        let on = LoadSkillTool::new(live.clone());
        let off = LoadSkillTool::new(live.clone()).script(false);
        assert_eq!(on.description(), off.description());
        for word in ["script", "Rune", ".rn", "lib.", "`read`"] {
            assert!(
                !on.description().contains(word),
                "{word}: {}",
                on.description()
            );
        }
        let mine = LoadSkillTool::new(live).with_description("Open a playbook.");
        assert_eq!(mine.description(), "Open a playbook.");
    }
}
