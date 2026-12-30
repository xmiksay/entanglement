//! A skill's `lib.rn` (#1020, ADR-0271): how `skutter`, a file-based head,
//! supplies script libraries. Each winning skill's `lib.rn` (any layer,
//! foreign dirs included) becomes the library named after the skill —
//! lowercased and mapped to an identifier (`git-tools` → `git_tools`) —
//! with the skill's description. The skill itself stays a description;
//! scripts call `git_tools::changed()`.

use entanglement_runtime::script_ident::script_ident;
use entanglement_runtime::script_library::ScriptLibrary;
use entanglement_runtime::skills::SkillRegistry;

/// The library file beside a skill's `SKILL.md`.
pub const LIB_FILE: &str = "lib.rn";

/// The library name a skill's `lib.rn` gets.
pub fn library_name(skill: &str) -> String {
    script_ident(&skill.to_ascii_lowercase())
}

/// Every skill's `lib.rn` in `registry` as a library, skill-name order. A
/// lib that is unreadable, refused (not fn-only, a reserved name), or whose
/// name an earlier skill took is skipped with a warning.
pub fn libraries(registry: &SkillRegistry) -> Vec<ScriptLibrary> {
    let mut out: Vec<ScriptLibrary> = Vec::new();
    // library name → the skill that supplied it
    let mut owners: std::collections::HashMap<String, String> = Default::default();
    for skill in registry.iter() {
        let Some(path) = skill.root_dir.as_ref().map(|d| d.join(LIB_FILE)) else {
            continue;
        };
        let source = match std::fs::read_to_string(&path) {
            Ok(source) => source,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                tracing::warn!(skill = %skill.name, path = %path.display(), "skipping unreadable lib.rn: {e}");
                continue;
            }
        };
        let name = library_name(&skill.name);
        if let Some(first) = owners.get(&name) {
            tracing::warn!(
                skill = %skill.name,
                path = %path.display(),
                "skipping lib.rn: skill `{first}` already supplies library `{name}`"
            );
            continue;
        }
        let lib = ScriptLibrary::new(name, source).with_description(skill.description.clone());
        match lib.check() {
            Ok(_) => {
                owners.insert(lib.name.clone(), skill.name.clone());
                out.push(lib);
            }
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
    use entanglement_runtime::skills::SkillMeta;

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
        let libs = libraries(&reg);
        let names: Vec<&str> = libs.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, ["git_tools"]);
        assert_eq!(libs[0].description.as_deref(), Some("Git-Tools skill"));
        assert!(libs[0].source.contains("pub fn hi"));
    }
}
