//! Filesystem discovery of `SKILL.md` files, split out of `mod.rs` (issue
//! #451): walking the layered dirs (embedded built-ins, user, project) into
//! raw `(layer, source, content)` records, independent of frontmatter parsing
//! (which stays in `mod.rs` next to [`super::SkillMeta`]).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::{SkillLayer, SkillMeta, SKILL_FILE};
use crate::layers::{Strictness, UserLayer};

/// skutter's own section of the scripting guide: its `fs`/`host::`/
/// `process` modules (#1022).
pub const SCRIPT_ADDENDUM: &str = include_str!("script_addendum.md");

/// The built-in `script` skill: the runtime's guide for what skutter binds
/// — `http` (it always wires an `http_gate`), `process` over `bash`, its
/// host tools' module bindings, MCP and skill libraries — plus
/// [`SCRIPT_ADDENDUM`].
pub fn script_guide() -> SkillMeta {
    entanglement_runtime::script::ScriptGuide::new()
        .http(true)
        .process(true)
        .tool_bindings(true)
        .addendum(SCRIPT_ADDENDUM)
        .skill()
}

/// A discovered skill *before* parsing: which layer it came from (#186), a
/// display label for its origin (`built-in (script)` or the file path), the
/// pre-resolved `root_dir`, and the raw file content — or, for a built-in,
/// the skill itself.
pub(super) struct RawSkill {
    pub(super) layer: SkillLayer,
    pub(super) strictness: Strictness,
    pub(super) source: String,
    pub(super) root_dir: Option<PathBuf>,
    pub(super) content: String,
    pub(super) built: Option<SkillMeta>,
}

/// Enumerate every `SKILL.md` in precedence order — embedded built-ins, then the
/// user dir, then the project dir — without parsing. Later entries win on a
/// `name` collision, so consumers keep the last match. A missing dir is fine; an
/// unreadable dir or file is an error. A missing explicit [`UserLayer::Dir`]
/// is warned by [`crate::layers::load_layers`].
pub(super) fn discover(root: &Path, user: &UserLayer) -> Result<Vec<RawSkill>> {
    let guide = script_guide();
    let built_ins = vec![RawSkill {
        layer: SkillLayer::BuiltIn,
        strictness: Strictness::Strict,
        source: format!("built-in ({})", guide.name),
        root_dir: None,
        content: String::new(),
        built: Some(guide),
    }];
    crate::layers::load_layers(root, "skills", user, built_ins, discover_dir)
}

/// Every user and project skill layer dir [`discover`] reads, existing or
/// not — what the write floor protects (ADR-0228): a `SKILL.md`/`lib.rn`
/// written under one is a skill every later session loads.
pub fn skill_dirs(root: &Path, user: &UserLayer) -> Vec<PathBuf> {
    let record = |_: SkillLayer, dir: &Path, _: Strictness, acc: &mut Vec<PathBuf>| {
        acc.push(dir.to_path_buf());
        Ok(())
    };
    // The recorder never fails, so neither does the walk over candidates.
    crate::layers::load_layers(root, "skills", user, Vec::new(), record).unwrap_or_default()
}

/// Append every `SKILL.md` under `dir` (recursively), tagged with `layer`, to
/// `raws`. A missing dir is fine; an unreadable dir or file is an error.
/// Symlinked duplicates (a link to an already-seen file, or a directory cycle)
/// are deduped by canonical path.
fn discover_dir(
    layer: SkillLayer,
    dir: &Path,
    strictness: Strictness,
    raws: &mut Vec<RawSkill>,
) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    let mut found: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    walk(dir, &mut found, &mut seen)?;
    // Sort for deterministic collision resolution within a single layer.
    found.sort();
    for skill_md in found {
        let content = std::fs::read_to_string(&skill_md)
            .with_context(|| format!("reading skill file {}", skill_md.display()))?;
        // `root_dir` is the SKILL.md's directory — resolved once, here.
        let root_dir = skill_md.parent().map(Path::to_path_buf);
        raws.push(RawSkill {
            layer,
            strictness,
            source: skill_md.display().to_string(),
            root_dir,
            content,
            built: None,
        });
    }
    Ok(())
}

/// Recursively collect `SKILL.md` paths under `dir` — the shared
/// [`crate::layers::walk_files`] walker (symlink dedupe + cycle break)
/// filtered to the marker file.
pub(super) fn walk(
    dir: &Path,
    found: &mut Vec<PathBuf>,
    seen: &mut HashSet<PathBuf>,
) -> Result<()> {
    crate::layers::walk_files(dir, found, seen, &|p| {
        p.file_name().and_then(|n| n.to_str()) == Some(SKILL_FILE)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_dirs_are_every_project_layer_and_the_user_layer() {
        let root = Path::new("/proj");
        let dirs = skill_dirs(root, &UserLayer::Dir(PathBuf::from("/mine/skills")));
        for want in [
            "/proj/.entanglement/skills",
            "/proj/.claude/skills",
            "/proj/.agents/skills",
            "/mine/skills",
        ] {
            assert!(dirs.contains(&PathBuf::from(want)), "{want}: {dirs:?}");
        }
    }
}
