//! Apply a `config.yml` `modes:` tuning entry over a built-in mode
//! (ADR-0207 §5). Tuning only ever **adds** rules — there is deliberately no
//! removal syntax. Under the one precedence (#936: deny > ask > allow, first
//! match) an added `deny` or `prompt` narrows a shipped `allow`, and nothing
//! added can reopen a shipped `deny`.
//!
//! Tuning may never change `default`. An `allow`/`prompt` that a
//! capability-class `deny` of the mode already shadows could never take
//! effect, so [`apply`] rejects it loudly instead of loading a silent no-op:
//! `research: allow: ["write(*)"]` names no class, yet every call it covers
//! is a `write`-capable one `deny: [write]` refuses first (a `script` rule
//! there is accepted: the launch is read-graded, #1048). The caller
//! supplies the capability resolver, which keeps this module free of a
//! `ToolRegistry` dependency.

use std::collections::HashMap;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use super::rules::{capability_class, rule_tool_name};
use super::{builtin, Mode, ModeTable};
use crate::capability::Capability;
use crate::tool_names::SCRIPT_TOOL;
use entanglement_core::Permission;

/// One mode's tuning entry from `config.yml`'s `modes:` block — the same
/// `deny`/`allow`/`prompt` list shape as [`super::builtin::RawMode`]
/// (ADR-0207 §4/§5). `default` is kept as a raw, never-parsed string purely
/// so [`apply`] can name-and-reject an attempt to set it, instead of serde
/// silently accepting and ignoring the key.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModeTuning {
    #[serde(default)]
    pub default: Option<String>,
    /// Rules to add to the mode's allow list.
    #[serde(default)]
    pub allow: Vec<String>,
    /// Rules to add to the mode's deny list.
    #[serde(default)]
    pub deny: Vec<String>,
    /// Rules to add to the mode's prompt list — the config spelling of
    /// `Permission::Ask` (ADR-0207 §4).
    #[serde(default)]
    pub prompt: Vec<String>,
}

/// Apply `tuning` over `mode` (an already-resolved built-in), returning the
/// tuned mode or a load error naming `mode.name` and the offending key.
/// `capability_of` resolves a tool name to its declared capabilities; a name
/// it doesn't recognize is treated as carrying none, since an unknown tool
/// name is a dispatch-time error, never a reason to reject a tuning rule
/// here.
pub fn apply(
    mode: &Mode,
    tuning: &ModeTuning,
    capability_of: &dyn Fn(&str) -> Option<&'static [Capability]>,
) -> Result<Mode> {
    if tuning.default.is_some() {
        bail!(
            "mode '{}': tuning cannot change the default grade",
            mode.name
        );
    }
    for key in tuning.allow.iter().chain(tuning.prompt.iter()) {
        reject_if_weakens_class_deny(mode, key, capability_of)?;
    }

    let mut rules = mode.rules.clone();
    for key in &tuning.deny {
        rules.push(key, Permission::Deny);
    }
    for key in &tuning.allow {
        rules.push(key, Permission::Allow);
    }
    for key in &tuning.prompt {
        rules.push(key, Permission::Ask);
    }

    Ok(Mode {
        name: mode.name.clone(),
        default: mode.default,
        rules,
        limits: mode.limits,
    })
}

/// A rule is shadowed iff it grants (via `allow` or `prompt`) a capability
/// the mode already class-denies: either the key names the class directly
/// (bare `write`), or it's a tool rule whose named tool carries that
/// capability (`write(*)` names the literal tool `write`, resolved through
/// `capability_of` — a scoped key never names a class). The deny wins every
/// such call, so the rule could never take effect. A `script` rule is
/// judged on the capabilities its launch is graded on: `Read` alone in a
/// mode that read-grades it.
fn reject_if_weakens_class_deny(
    mode: &Mode,
    key: &str,
    capability_of: &dyn Fn(&str) -> Option<&'static [Capability]>,
) -> Result<()> {
    if let Some(class) = capability_class(key) {
        if mode.rules.class_is_denied(class) {
            bail!(
                "mode '{}': tuning rule '{key}' can never take effect — the mode class-denies \
                 it, and a deny always wins",
                mode.name
            );
        }
        return Ok(());
    }
    let tool = rule_tool_name(key);
    // A read-graded `script` launch (#1048) is graded on `Read` alone, so a
    // `script` rule takes effect wherever `read` is not class-denied.
    let capabilities = if tool == SCRIPT_TOOL && mode.read_grades_scripts() {
        Some([Capability::Read].as_slice())
    } else {
        capability_of(tool)
    };
    if let Some(capabilities) = capabilities {
        if capabilities.iter().any(|c| mode.rules.class_is_denied(*c)) {
            bail!(
                "mode '{}': tuning rule '{key}' grants a capability class-denied in this mode — \
                 it can never take effect, a deny always wins",
                mode.name
            );
        }
    }
    Ok(())
}

/// Build the runtime's mode table for one process (ADR-0207 stage 6c): the
/// four built-ins, each tuned by its `config.yml` `modes:` entry if present.
/// `tuning`'s keys must name one of the four built-in modes — there is no
/// syntax to define a fifth (§2) — so an unrecognized key is a loud config
/// error, not a silently-ignored typo. `capability_of` should be backed by
/// the live [`crate::tools::ToolRegistry`] (`crate::capability::capability_of`)
/// so [`apply`]'s guard resolves a rule's real capability set, not a guess.
pub fn build_table(
    tuning: &HashMap<String, ModeTuning>,
    capability_of: &dyn Fn(&str) -> Option<&'static [Capability]>,
) -> Result<ModeTable> {
    let builtins = builtin::modes().context("built-in permission modes must parse")?;
    for name in tuning.keys() {
        if !builtins.iter().any(|m| &m.name == name) {
            bail!(
                "config.yml `modes: {name}`: not a built-in permission mode \
                 (research/plan/build/auto) — a mode can only be tuned, never defined"
            );
        }
    }
    let modes = builtins
        .into_iter()
        .map(|m| match tuning.get(&m.name) {
            Some(t) => apply(&m, t, capability_of),
            None => Ok(m),
        })
        .collect::<Result<Vec<_>>>()?;
    ModeTable::new(modes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mode::{builtin, Rules};
    use crate::tools::ArgKind;

    fn research() -> Mode {
        builtin::modes()
            .expect("built-ins parse")
            .into_iter()
            .find(|m| m.name == "research")
            .expect("research exists")
    }

    /// A minimal stand-in for stage 4's registry-backed resolver: enough to
    /// exercise the guard without a `ToolRegistry` in this self-contained
    /// module.
    fn capability_of(name: &str) -> Option<&'static [Capability]> {
        match name {
            "write" | "edit" => Some(&[Capability::Write]),
            "bash" => Some(&[Capability::Exec]),
            "read" => Some(&[Capability::Read]),
            _ => None,
        }
    }

    #[test]
    fn adding_a_scoped_exec_allow_is_accepted() {
        let tuning = ModeTuning {
            allow: vec!["bash(cargo check)".to_string()],
            ..Default::default()
        };
        let tuned = apply(&research(), &tuning, &capability_of)
            .expect("this is exactly the ADR §5 example");
        assert_eq!(
            tuned.resolve(
                "bash",
                &[Capability::Exec],
                Some("cargo check"),
                ArgKind::Command,
                None
            ),
            Permission::Allow
        );
    }

    #[test]
    fn widening_allow_with_a_class_denied_class_name_is_rejected() {
        let tuning = ModeTuning {
            allow: vec!["write".to_string()],
            ..Default::default()
        };
        let err = apply(&research(), &tuning, &capability_of)
            .expect_err("research denies the write class; tuning must not undo that");
        assert!(err.to_string().contains("write"));
    }

    #[test]
    fn widening_allow_with_a_scoped_rule_over_the_class_deny_is_rejected() {
        // "write(*)" names no class, but resolves (via capability_of) to the
        // same Capability::Write that research's built-in `deny: [write]`
        // refuses first — the rule could never take effect.
        let tuning = ModeTuning {
            allow: vec!["write(*)".to_string()],
            ..Default::default()
        };
        let err = apply(&research(), &tuning, &capability_of)
            .expect_err("research: allow: [\"write(*)\"] must be rejected");
        assert!(err.to_string().contains("write(*)"));
    }

    #[test]
    fn widening_prompt_with_a_class_denied_capability_is_rejected() {
        let tuning = ModeTuning {
            prompt: vec!["write(*)".to_string()],
            ..Default::default()
        };
        apply(&research(), &tuning, &capability_of)
            .expect_err("prompt widening must be guarded exactly like allow widening");
    }

    /// #1048: `research`/`plan` read-grade a `script` launch, so a
    /// `script` rule takes effect there — `prompt: [script]` cards every
    /// launch. A mode that class-denies `read` still rejects it: even a
    /// read-graded launch is denied there.
    #[test]
    fn script_rules_take_effect_in_read_grading_modes() {
        let caps = |name: &str| match name {
            "script" => Some([Capability::Read, Capability::Write, Capability::Exec].as_slice()),
            other => capability_of(other),
        };
        let tuned = |mode: &str, tuning: ModeTuning| {
            build_table(&HashMap::from([(mode.to_string(), tuning)]), &caps)
        };
        let prompt = ModeTuning {
            prompt: vec!["script".to_string()],
            ..Default::default()
        };
        let table = tuned("research", prompt).expect("a script prompt takes effect");
        let research = table.get("research").expect("research exists");
        assert_eq!(
            research.resolve("script", &[Capability::Read], None, ArgKind::None, None),
            Permission::Ask
        );
        let scoped = ModeTuning {
            allow: vec!["script(scripts/*)".to_string()],
            ..Default::default()
        };
        tuned("plan", scoped).expect("a scoped script allow is accepted");

        let no_read = Mode {
            rules: Rules::from_lists(&["write".to_string(), "read".to_string()], &[], &[]),
            ..research.clone()
        };
        let allow = ModeTuning {
            allow: vec!["script".to_string()],
            ..Default::default()
        };
        let err = apply(&no_read, &allow, &caps).expect_err("read is class-denied");
        assert!(err.to_string().contains("script"), "{err}");
    }

    /// A scoped `*` rule names no tool; the class deny still wins every
    /// call it covers, so it is accepted (#936: no length to out-rank).
    #[test]
    fn a_scoped_star_rule_is_accepted() {
        let tuning = ModeTuning {
            allow: vec!["*(scripts/*)".to_string()],
            ..Default::default()
        };
        let tuned = apply(&research(), &tuning, &capability_of).expect("a `*` rule is fine");
        assert_eq!(
            tuned.resolve(
                "write",
                &[Capability::Write],
                Some("scripts/x"),
                ArgKind::Path,
                None
            ),
            Permission::Deny
        );
    }

    #[test]
    fn changing_default_is_rejected() {
        let tuning = ModeTuning {
            default: Some("allow".to_string()),
            ..Default::default()
        };
        apply(&research(), &tuning, &capability_of).expect_err("default is not tunable");
    }

    #[test]
    fn adding_a_deny_rule_is_never_guarded() {
        let tuning = ModeTuning {
            deny: vec!["bash(curl *)".to_string()],
            ..Default::default()
        };
        let tuned = apply(&research(), &tuning, &capability_of).expect("narrowing always allowed");
        assert_eq!(
            tuned.resolve(
                "bash",
                &[Capability::Exec],
                Some("curl x"),
                ArgKind::Command,
                None
            ),
            Permission::Deny
        );
    }

    #[test]
    fn a_rule_naming_an_unrecognized_tool_is_never_guarded() {
        let tuning = ModeTuning {
            allow: vec!["mcp__foo__bar".to_string()],
            ..Default::default()
        };
        apply(&research(), &tuning, &capability_of)
            .expect("an unresolvable tool name carries no known capability to weaken");
    }

    #[test]
    fn adding_two_tool_allows_round_trips_through_resolve() {
        let tuning = ModeTuning {
            allow: vec![
                "bash(cargo check)".to_string(),
                "bash(cargo test *)".to_string(),
            ],
            ..Default::default()
        };
        let tuned = apply(&research(), &tuning, &capability_of).expect("both accepted");
        assert_eq!(
            tuned.resolve(
                "bash",
                &[Capability::Exec],
                Some("cargo test --lib"),
                ArgKind::Command,
                None
            ),
            Permission::Allow
        );
    }

    #[test]
    fn build_table_with_no_tuning_is_the_plain_built_ins() {
        let table = build_table(&HashMap::new(), &capability_of).expect("no tuning is always ok");
        let mut names: Vec<&str> = table.names().collect();
        names.sort_unstable();
        assert_eq!(names, vec!["auto", "build", "plan", "research"]);
    }

    /// The task's own acceptance case: `research: allow: ["bash(cargo check)"]`
    /// is accepted and actually widens `research`.
    #[test]
    fn build_table_applies_tuning_to_the_named_mode() {
        let mut tuning = HashMap::new();
        tuning.insert(
            "research".to_string(),
            ModeTuning {
                allow: vec!["bash(cargo check)".to_string()],
                ..Default::default()
            },
        );
        let table = build_table(&tuning, &capability_of).expect("valid tuning");
        let research = table.get("research").expect("research exists");
        assert_eq!(
            research.resolve(
                "bash",
                &[Capability::Exec],
                Some("cargo check"),
                ArgKind::Command,
                None
            ),
            Permission::Allow
        );
        // An untouched mode is unaffected.
        let build = table.get("build").expect("build exists");
        assert_eq!(
            build.resolve("edit", &[Capability::Write], None, ArgKind::None, None),
            Permission::Allow
        );
    }

    /// The task's own rejection case: `research: allow: ["write(*)"]` must be
    /// rejected — `build_table` propagates `apply`'s guard.
    #[test]
    fn build_table_propagates_the_capability_guard_rejection() {
        let mut tuning = HashMap::new();
        tuning.insert(
            "research".to_string(),
            ModeTuning {
                allow: vec!["write(*)".to_string()],
                ..Default::default()
            },
        );
        let err = build_table(&tuning, &capability_of)
            .expect_err("research: allow: [\"write(*)\"] must be rejected");
        assert!(err.to_string().contains("write(*)"), "got: {err}");
    }

    /// ADR-0207 §2: the four built-ins are fixed — `modes:` can tune one,
    /// never define a fifth.
    #[test]
    fn build_table_rejects_an_unknown_mode_name() {
        let mut tuning = HashMap::new();
        tuning.insert("researchx".to_string(), ModeTuning::default());
        let err = build_table(&tuning, &capability_of)
            .expect_err("an unrecognized mode name in `modes:` must be a loud error");
        assert!(err.to_string().contains("researchx"), "got: {err}");
    }
}
