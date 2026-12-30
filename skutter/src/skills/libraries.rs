//! A skill's `lib.rn` (#1020, ADR-0271): how `skutter`, a file-based head,
//! supplies script libraries. Each winning skill's `lib.rn` (any layer,
//! foreign dirs included) becomes the library named after the skill —
//! lowercased and mapped to an identifier (`git-tools` → `git_tools`) —
//! with the skill's description. The skill itself stays a description;
//! scripts call `git_tools::changed()`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use entanglement_runtime::script_ident::script_ident;
use entanglement_runtime::script_library::ScriptLibrary;
use entanglement_runtime::skills::{SkillMeta, SkillRegistry};

/// The library file beside a skill's `SKILL.md`.
pub const LIB_FILE: &str = "lib.rn";

/// The library name a skill's `lib.rn` gets.
pub fn library_name(skill: &str) -> String {
    script_ident(&skill.to_ascii_lowercase())
}

/// Every skill's `lib.rn` in `registry` as a library, name order. A
/// lib that is unreadable or refused (not fn-only, a reserved name) is
/// skipped with a warning. Two skills whose names map to one library name
/// (`Git-Tools`, `git-tools` → `git_tools`) both lose it, with a warning
/// naming them: the registry keeps no layer to decide by, and sort order
/// is no precedence.
pub fn libraries(registry: &SkillRegistry) -> Vec<ScriptLibrary> {
    // library name → the skills with a lib.rn that map to it
    let mut by_name: BTreeMap<String, Vec<(&SkillMeta, PathBuf)>> = BTreeMap::new();
    for skill in registry.iter() {
        let Some(path) = skill.root_dir.as_ref().map(|d| d.join(LIB_FILE)) else {
            continue;
        };
        if path.exists() {
            by_name
                .entry(library_name(&skill.name))
                .or_default()
                .push((skill, path));
        }
    }
    let mut out: Vec<ScriptLibrary> = Vec::new();
    for (name, owners) in by_name {
        let [(skill, path)] = owners.as_slice() else {
            let skills: Vec<&str> = owners.iter().map(|(s, _)| s.name.as_str()).collect();
            tracing::warn!(
                "skipping lib.rn of skills {skills:?}: each would be library `{name}` — rename \
                 all but one"
            );
            continue;
        };
        let source = match std::fs::read_to_string(path) {
            Ok(source) => source,
            Err(e) => {
                tracing::warn!(skill = %skill.name, path = %path.display(), "skipping unreadable lib.rn: {e}");
                continue;
            }
        };
        let lib = ScriptLibrary::new(name, source).with_description(skill.description.clone());
        match lib.check() {
            Ok(_) => out.push(lib),
            Err(why) => {
                tracing::warn!(skill = %skill.name, path = %path.display(), "skipping lib.rn: {why}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(reg: &mut SkillRegistry, name: &str, dir: &std::path::Path, lib: Option<&str>) {
        let dir = dir.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(lib) = lib {
            std::fs::write(dir.join(LIB_FILE), lib).unwrap();
        }
        let mut meta = SkillMeta::new(name, format!("{name} skill"), "body");
        meta.root_dir = Some(dir);
        reg.insert(meta);
    }

    #[test]
    fn each_lib_rn_is_the_library_named_after_its_skill_and_a_bad_one_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let mut reg = SkillRegistry::default();
        skill(&mut reg, "Git-Tools", dir.path(), Some("pub fn hi() { 1 }"));
        skill(
            &mut reg,
            "git.tools",
            dir.path(),
            Some("pub fn other() { 1 }"),
        );
        skill(&mut reg, "broken", dir.path(), Some("print(1);"));
        skill(&mut reg, "http", dir.path(), Some("pub fn get() { 1 }"));
        skill(&mut reg, "plain", dir.path(), None);
        reg.insert(SkillMeta::new("builtin", "d", "body"));
        skill(&mut reg, "Kb", dir.path(), Some("pub fn hi() { 1 }"));
        let libs = libraries(&reg);
        let names: Vec<&str> = libs.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, ["kb"]);
        assert_eq!(libs[0].description.as_deref(), Some("Kb skill"));
        assert!(libs[0].source().contains("pub fn hi"));
    }

    /// Two skills mapping to one library name both lose it, whatever
    /// their sort order — never one by accident.
    #[test]
    fn a_name_clash_after_mapping_refuses_both() {
        for (a, b) in [("Git-Tools", "git-tools"), ("git.tools", "Git-Tools")] {
            let dir = tempfile::tempdir().unwrap();
            let mut reg = SkillRegistry::default();
            skill(&mut reg, a, dir.path(), Some("pub fn a() { 1 }"));
            skill(&mut reg, b, dir.path(), Some("pub fn b() { 1 }"));
            skill(&mut reg, "other", dir.path(), Some("pub fn o() { 1 }"));
            let names: Vec<String> = libraries(&reg).into_iter().map(|l| l.name).collect();
            assert_eq!(names, ["other"], "{a} vs {b}");
        }
    }
}
