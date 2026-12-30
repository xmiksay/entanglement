//! Permission modes (#560, ADR-0207): the mode table and its rule engine,
//! built on the capability vocabulary ([`crate::capability`]). Wired into
//! the dispatch ladder via `crate::policy::ModeResolver` (stage 4): a
//! session's mode, folded from `OutEvent::ModeChanged`, resolves every
//! call's grade here instead of through `Agent`.
//!
//! A [`Mode`] is a resolved grade table: a `default` grade, [`Rules`], run
//! [`Limits`]. [`ModeTable`] holds a named
//! set of them — the runtime's own four built-ins ([`ModeTable::builtin`]),
//! or an embedder's own table via [`ModeTable::new`] (ADR-0207 §2: "An
//! embedder building on the library supplies its own table").
//!
//! The table is **code, not configuration**: `skutter` compiles in
//! `research`/`plan`/`build`/`auto` and reads no `modes/` directory, ever. A
//! `config.yml` `modes:` block only *tunes* one of them ([`tune::apply`]) —
//! it can never define, add, or remove a mode, and it can only ever **add**
//! rules. [`Rules`] resolves deny > ask > allow, first match (#936), so an
//! added `deny` or `prompt` narrows a shipped `allow`, and nothing added can
//! reopen a shipped `deny`.

mod builtin;
pub mod describe;
mod limits;
pub(crate) mod rules;
mod tune;

pub use limits::{Limits, OnTimeout};
// `rule_tool_name`/`capability_class` are public purely for an embedder's
// config checks (`skutter`'s stale rule-name warning, #967).
pub use rules::{capability_class, rule_matches, rule_tool_name};
pub use rules::{Rules, PRECEDENCE};
pub use tune::{apply as apply_tuning, build_table, ModeTuning};

use anyhow::{bail, Result};
use entanglement_core::{Permission, PermissionProfile};
use serde::Deserialize;

use crate::capability::Capability;
use crate::tools::ArgKind;

/// Deserialize the config-surface spelling of a grade: `allow`/`deny`/
/// `prompt`. `prompt` is the YAML word for core's `Permission::Ask`
/// (ADR-0207 §4: "the config surface uses the word a user thinks in, the
/// enum keeps core's name") — used for the `default:` field in both a
/// built-in mode's YAML ([`builtin::RawMode`]) and nowhere else, since
/// `deny`/`allow`/`prompt` are list *names*, not scalar values, everywhere
/// else they appear. Any other spelling (including the enum's own `ask`) is
/// a config error, not a silent fallback. Public for an embedder's own config
/// (`skutter`'s `permissions:` ceiling).
pub fn deserialize_grade<'de, D>(deserializer: D) -> Result<Permission, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    match raw.as_str() {
        "allow" => Ok(Permission::Allow),
        "deny" => Ok(Permission::Deny),
        "prompt" => Ok(Permission::Ask),
        other => Err(serde::de::Error::custom(format!(
            "invalid grade '{other}': expected 'allow', 'deny', or 'prompt'"
        ))),
    }
}

/// The config-surface word for a grade — the inverse of
/// [`deserialize_grade`]: `allow`/`deny`/`prompt`.
pub fn grade_word(grade: Permission) -> &'static str {
    match grade {
        Permission::Allow => "allow",
        Permission::Deny => "deny",
        Permission::Ask => "prompt",
    }
}

/// The built-in modes ordered narrowest → widest (#763, ADR-0218): the one
/// ordering `request_mode`'s widening check, an agent's `default_mode`
/// validation, and core's child-spawn clamp
/// ([`entanglement_core::EngineConfig::mode_ladder`]) all read.
pub const BUILTIN_LADDER: [&str; 4] = ["research", "plan", "build", "auto"];

/// Position of `mode` on [`BUILTIN_LADDER`]; `None` for a name not on it.
pub fn ladder_rank(mode: &str) -> Option<usize> {
    BUILTIN_LADDER.iter().position(|m| *m == mode)
}

/// One resolved permission mode (ADR-0207 §2/§4): a name, the grade used
/// when nothing else matches, its rule table and its run limits. It carries
/// no sandbox posture: process confinement is a host-tool concern the
/// embedder owns (`skutter` reads it from the env, #978).
#[derive(Debug, Clone, PartialEq)]
pub struct Mode {
    pub name: String,
    pub default: Permission,
    pub rules: Rules,
    pub limits: Limits,
}

impl Mode {
    /// Grade a [`entanglement_core::PermissionProfile`] (plain rule data: the
    /// config ceiling, an embedder's per-tenant rules) as a [`Mode`]: the
    /// same key grammar, the five capability-class spellings included, and
    /// the same deny > ask > allow precedence (#936). An empty-rules
    /// allow-all profile converts to a mode that allows everything.
    pub fn from_permission_profile(profile: &PermissionProfile) -> Self {
        let mut rules = Rules::default();
        for (key, grade) in &profile.rules {
            rules.push(key, *grade);
        }
        Mode {
            name: "ceiling".to_string(),
            default: profile.default,
            rules,
            limits: Limits::default(),
        }
    }

    /// Whether a `script` launch is **read-graded** here (#1048, ADR-0273):
    /// a rule of this mode denies the `write` or the `exec` class (the
    /// built-in `research`, `plan`). Only such a class rule decides — not
    /// a `default: deny`, a bare `script` rule or a ceiling — so the launch
    /// is then graded on [`Capability::Read`] alone and never force-allowed.
    pub(crate) fn read_grades_scripts(&self) -> bool {
        self.rules.class_is_denied(Capability::Write)
            || self.rules.class_is_denied(Capability::Exec)
    }

    /// Resolve the grade for one call under this mode. `capabilities` is the
    /// tool's own [`Capability`] slice ([`crate::capability::capability_of`]);
    /// `arg`/`workdir` scope a `tool(pattern)`/`tool{pattern}` rule
    /// ([`rule_matches`]);
    /// `kind` is the tool's declared argument kind — a
    /// [`ArgKind::Command`] grades per compound segment (ADR-0197).
    pub fn resolve(
        &self,
        tool_name: &str,
        capabilities: &[Capability],
        arg: Option<&str>,
        kind: ArgKind,
        workdir: Option<&str>,
    ) -> Permission {
        rules::resolve(
            &self.rules,
            self.default,
            tool_name,
            capabilities,
            arg,
            kind,
            workdir,
        )
    }

    /// The key and grade of the rule that decided [`resolve`](Self::resolve)'s
    /// grade for the same call; `None` when `default` did (ADR-0247).
    pub(crate) fn deciding_rule(
        &self,
        tool_name: &str,
        capabilities: &[Capability],
        arg: Option<&str>,
        kind: ArgKind,
        workdir: Option<&str>,
    ) -> Option<(String, Permission)> {
        rules::deciding_rule(
            &self.rules,
            self.default,
            tool_name,
            capabilities,
            arg,
            kind,
            workdir,
        )
    }
}

/// A named set of modes. Construction validates only that names are unique
/// — two modes named `research` would make [`ModeTable::get`] silently pick
/// one, which is a worse failure than refusing to build the table at all.
#[derive(Debug, Clone, PartialEq)]
pub struct ModeTable {
    modes: Vec<Mode>,
}

impl ModeTable {
    /// The runtime's own four built-ins: `research`, `plan`, `build`,
    /// `auto` (ADR-0207 §2).
    pub fn builtin() -> Result<Self> {
        Self::new(builtin::modes()?)
    }

    /// Build a table from an arbitrary mode list — the seam an embedder uses
    /// to supply its own table instead of the built-in four (ADR-0207 §2).
    pub fn new(modes: Vec<Mode>) -> Result<Self> {
        for (i, mode) in modes.iter().enumerate() {
            if modes[..i].iter().any(|m| m.name == mode.name) {
                bail!("duplicate mode name '{}'", mode.name);
            }
        }
        Ok(Self { modes })
    }

    pub fn get(&self, name: &str) -> Option<&Mode> {
        self.modes.iter().find(|m| m.name == name)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.modes.iter().map(|m| m.name.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The task's own worked example (ADR-0207 §4), pinned against the real
    /// built-in `research` mode rather than a synthetic one.
    #[test]
    fn research_matches_the_worked_example() {
        let table = ModeTable::builtin().expect("built-ins parse");
        let research = table.get("research").expect("research exists");

        assert_eq!(
            research.resolve("edit", &[Capability::Write], None, ArgKind::None, None),
            Permission::Deny,
            "edit -> Deny (Write is class-denied)"
        );
        assert_eq!(
            research.resolve("read", &[Capability::Read], None, ArgKind::None, None),
            Permission::Allow,
            "read -> Allow (Read is class-allowed)"
        );
        assert_eq!(
            research.resolve(
                "bash",
                &[Capability::Exec],
                Some("find ."),
                ArgKind::Command,
                None
            ),
            Permission::Allow,
            "bash find . -> Allow (bash(find *) scoped rule)"
        );
        assert_eq!(
            research.resolve(
                "bash",
                &[Capability::Exec],
                Some("curl x"),
                ArgKind::Command,
                None
            ),
            Permission::Ask,
            "bash curl x -> Ask (the default)"
        );
    }

    #[test]
    fn grade_word_round_trips_through_deserialize_grade() {
        for grade in [Permission::Allow, Permission::Ask, Permission::Deny] {
            let yaml = serde_yaml::Value::String(grade_word(grade).to_string());
            assert_eq!(deserialize_grade(yaml).expect("parses"), grade);
        }
    }

    #[test]
    fn builtin_table_has_exactly_the_four_modes() {
        let table = ModeTable::builtin().expect("built-ins parse");
        let mut names: Vec<&str> = table.names().collect();
        names.sort_unstable();
        assert_eq!(names, vec!["auto", "build", "plan", "research"]);
    }

    #[test]
    fn ladder_names_exactly_the_builtin_modes() {
        let table = ModeTable::builtin().expect("built-ins parse");
        let mut names: Vec<&str> = table.names().collect();
        let mut ladder = BUILTIN_LADDER.to_vec();
        names.sort_unstable();
        ladder.sort_unstable();
        assert_eq!(names, ladder);
        assert!(ladder_rank("research") < ladder_rank("auto"));
        assert_eq!(ladder_rank("bogus"), None);
    }

    #[test]
    fn duplicate_mode_names_are_rejected() {
        let base = ModeTable::builtin().expect("built-ins parse");
        let research = base.get("research").expect("research exists").clone();
        let dup = research.clone();
        assert!(ModeTable::new(vec![research, dup]).is_err());
    }

    /// A `config.yml` `permissions: {deny: [write]}` ceiling must deny every
    /// write-capable tool, not just a literal tool named `write`.
    #[test]
    fn ceiling_from_permission_profile_denies_by_capability_class() {
        let profile = PermissionProfile::new(Permission::Allow).with("write", Permission::Deny);
        let ceiling = Mode::from_permission_profile(&profile);
        assert_eq!(
            ceiling.resolve("edit", &[Capability::Write], None, ArgKind::None, None),
            Permission::Deny,
            "edit is Write-capable even though the ceiling rule is spelled `write`"
        );
        assert_eq!(
            ceiling.resolve("read", &[Capability::Read], None, ArgKind::None, None),
            Permission::Allow
        );
    }

    /// The ceiling grades with the one precedence (#936): a scoped allow
    /// never reopens a class deny.
    #[test]
    fn ceiling_scoped_allow_never_reopens_a_class_deny() {
        let profile = PermissionProfile::new(Permission::Allow)
            .with("write", Permission::Deny)
            .with("write(.entanglement/plans/*.md)", Permission::Allow);
        let ceiling = Mode::from_permission_profile(&profile);
        assert_eq!(
            ceiling.resolve(
                "write",
                &[Capability::Write],
                Some(".entanglement/plans/phase1.md"),
                ArgKind::Path,
                None
            ),
            Permission::Deny
        );
        assert_eq!(
            ceiling.resolve(
                "write",
                &[Capability::Write],
                Some("README.md"),
                ArgKind::Path,
                None
            ),
            Permission::Deny
        );
    }

    /// #1048: only a mode rule denying the `write` or `exec` class
    /// read-grades a launch — not a `default: deny`, nor a bare `script`
    /// or scoped write deny.
    #[test]
    fn only_a_write_or_exec_class_deny_read_grades_scripts() {
        let table = ModeTable::builtin().expect("built-ins parse");
        let grades = |name: &str| table.get(name).expect(name).read_grades_scripts();
        assert!(grades("research") && grades("plan"));
        assert!(!grades("build") && !grades("auto"));
        let mode = |default, deny: &[&str]| Mode {
            name: "m".to_string(),
            default,
            rules: Rules::from_lists(
                &deny.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                &[],
                &[],
            ),
            limits: Limits::default(),
        };
        assert!(!mode(Permission::Deny, &[]).read_grades_scripts());
        assert!(!mode(Permission::Allow, &["script", "write(src/*)"]).read_grades_scripts());
        assert!(mode(Permission::Allow, &["exec"]).read_grades_scripts());
    }

    #[test]
    fn embedder_can_supply_its_own_table() {
        let custom = Mode {
            name: "custom".to_string(),
            default: Permission::Deny,
            rules: Rules::default(),
            limits: Limits::default(),
        };
        let table = ModeTable::new(vec![custom]).expect("single-mode table is valid");
        assert!(table.get("custom").is_some());
        assert!(table.get("research").is_none());
    }
}
