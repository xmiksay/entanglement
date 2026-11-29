//! Startup warning for a `config.yml` `modes:` tuning rule a shipped bare
//! same-tool rule already outranks (#936). Under deny > prompt > allow a
//! bare `rhai` prompt in `build` matches every launch, so a tuned
//! `allow: ["rhai(scripts/*)"]` — the way to lift that prompt before #936 —
//! now loads and grades nothing. Only the bare same-tool case is checked: a
//! scoped shipped rule (`bash(rm -r*)`) would need a pattern-overlap test,
//! and a class deny is already a hard error in `mode::tune`.

use entanglement_core::Permission;
use serde_yaml::Value;

use super::RawLayer;
use crate::mode::{capability_class, rule_tool_name, ModeTable};

/// A tuning entry a shipped rule shadows: `(source, mode, entry, shipped
/// grade)`.
type Shadowed = (String, String, String, Permission);

/// Every `modes: <mode>: allow|prompt` entry, per layer, whose tool the
/// built-in mode already grades stricter with a bare rule.
pub(super) fn shadowed_tuning_rules(layers: &[RawLayer]) -> Vec<Shadowed> {
    let Ok(table) = ModeTable::builtin() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for layer in layers {
        let Some(modes) = layer.doc.get("modes").and_then(Value::as_mapping) else {
            continue;
        };
        for (name, rules) in modes {
            let (Some(name), Some(rules)) = (name.as_str(), rules.as_mapping()) else {
                continue;
            };
            let Some(mode) = table.get(name) else {
                continue;
            };
            for (key, grade) in [("allow", Permission::Allow), ("prompt", Permission::Ask)] {
                let entries = rules.get(key).and_then(Value::as_sequence).into_iter();
                for entry in entries.flatten().filter_map(Value::as_str) {
                    if capability_class(entry).is_some() {
                        continue;
                    }
                    match mode.rules.bare_tool_grade(rule_tool_name(entry)) {
                        Some(shipped) if stricter(shipped, grade) => out.push((
                            layer.source.clone(),
                            name.to_string(),
                            entry.to_string(),
                            shipped,
                        )),
                        _ => {}
                    }
                }
            }
        }
    }
    out
}

fn stricter(a: Permission, b: Permission) -> bool {
    let rank = |p| match p {
        Permission::Deny => 0,
        Permission::Ask => 1,
        Permission::Allow => 2,
    };
    rank(a) < rank(b)
}

/// Log one warning per shadowed tuning rule new since this root's previous
/// load ([`super::warn_once`]). Returns how many it logged.
pub(super) fn warn_shadowed_tuning_rules(
    layers: &[RawLayer],
    root: Option<&std::path::Path>,
) -> usize {
    let shadowed = shadowed_tuning_rules(layers);
    let keys: Vec<String> = shadowed
        .iter()
        .map(|(s, m, e, _)| format!("{s}\0{m}\0{e}"))
        .collect();
    let fresh = super::warn_once::fresh(super::warn_once::scope("shadow", root, layers), &keys);
    let mut logged = 0;
    for ((source, mode, entry, shipped), _) in shadowed.into_iter().zip(fresh).filter(|(_, f)| *f) {
        logged += 1;
        let shipped = match shipped {
            Permission::Deny => "deny",
            Permission::Ask => "prompt",
            Permission::Allow => "allow",
        };
        tracing::warn!(
            %source,
            %mode,
            %entry,
            "config.yml tuning rule never takes effect: mode `{mode}` ships a bare \
             `{tool}` {shipped} rule, and deny > prompt > allow (#936) lets nothing \
             laxer on the same tool through",
            tool = rule_tool_name(&entry),
        );
    }
    logged
}

#[cfg(test)]
mod tests {
    use super::super::ConfigLayer;
    use super::*;

    fn layers(yaml: &str) -> Vec<RawLayer> {
        vec![RawLayer {
            layer: ConfigLayer::User,
            source: "test (user)".to_string(),
            doc: serde_yaml::from_str(yaml).unwrap(),
        }]
    }

    fn entries(yaml: &str) -> Vec<String> {
        shadowed_tuning_rules(&layers(yaml))
            .into_iter()
            .map(|(_, _, e, _)| e)
            .collect()
    }

    /// The pre-#936 way to lift `build`'s script prompt is now inert.
    #[test]
    fn an_allow_under_a_shipped_bare_prompt_warns() {
        let yaml = "modes:\n  build:\n    allow: [\"rhai(scripts/*)\", \"rhai\"]\n";
        assert_eq!(entries(yaml), ["rhai(scripts/*)", "rhai"]);
        assert_eq!(
            shadowed_tuning_rules(&layers(yaml))[0].3,
            Permission::Ask,
            "names the shipped grade"
        );
    }

    #[test]
    fn a_rule_no_bare_shipped_rule_outranks_does_not_warn() {
        // `auto` ships no bare `rhai` rule; a prompt does not shadow a
        // prompt; a class key and a scoped-only shipped rule are out of scope.
        let yaml = "modes:\n  auto:\n    allow: [\"rhai(x)\"]\n  build:\n    \
                    prompt: [\"rhai(x)\"]\n    allow: [write, \"bash(git push origin x)\"]\n";
        assert!(entries(yaml).is_empty(), "{:?}", entries(yaml));
    }

    #[test]
    fn a_repeated_load_warns_once() {
        let l = layers("modes:\n  build:\n    allow: [\"rhai(shadow_once/*)\"]\n");
        assert_eq!(warn_shadowed_tuning_rules(&l, None), 1);
        assert_eq!(warn_shadowed_tuning_rules(&l, None), 0);
    }
}
