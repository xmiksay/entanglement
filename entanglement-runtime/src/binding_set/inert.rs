//! A rule naming a pure binding never applies: a pure call is never
//! graded (ADR-0272), so a mode's `deny: [kb::slug]` or an agent's
//! `disallowed_tools: [kb::slug]` is a silent no-op — the same trap as a
//! rule naming a non-maskable tool (#843), and it warns the same way:
//! once, naming where the rule lives.

use std::sync::{PoisonError, RwLock};

use entanglement_core::AgentCatalog;

use crate::mode::{rule_tool_name, ModeTable};
use crate::script::Bound;

/// `(where, rule)` for every mode rule and agent `disallowed_tools` key
/// whose tool part is one of `pure` — `mode <name>` / `agent <name>`.
pub(crate) fn inert_rules(
    pure: &[&str],
    modes: &ModeTable,
    agents: &AgentCatalog,
) -> Vec<(String, String)> {
    let names = |key: &str| pure.contains(&rule_tool_name(key));
    let mut out = Vec::new();
    for name in modes.names() {
        let Some(mode) = modes.get(name) else {
            continue;
        };
        for (key, _) in mode.rules.iter().filter(|(k, _)| names(k)) {
            out.push((format!("mode `{name}`"), key.to_string()));
        }
    }
    for agent in agents.iter() {
        for key in agent.disallowed_tools.iter().filter(|k| names(k)) {
            out.push((format!("agent `{}`", agent.name), key.clone()));
        }
    }
    out
}

/// Log each rule naming one of `bound`'s pure bindings, once per process.
pub(crate) fn warn_inert_rules(bound: &[Bound], modes: &ModeTable, agents: &RwLock<AgentCatalog>) {
    let pure: Vec<&str> = bound
        .iter()
        .filter(|b| b.function.is_pure())
        .map(|b| b.path.as_str())
        .collect();
    if pure.is_empty() {
        return;
    }
    let agents = agents.read().unwrap_or_else(PoisonError::into_inner);
    for (source, rule) in inert_rules(&pure, modes, &agents) {
        if crate::log_once::first(&format!("pure-binding-rule\0{source}\0{rule}")) {
            tracing::warn!(
                %source,
                %rule,
                "rule never applies: it names a pure script binding, which is never graded"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mode::{Limits, Mode, Rules};
    use entanglement_core::{Agent, Permission};

    #[test]
    fn a_mode_rule_or_agent_key_naming_a_pure_binding_is_reported() {
        let s = |l: &[&str]| l.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        let mode = Mode {
            name: "build".into(),
            default: Permission::Allow,
            rules: Rules::from_lists(
                &s(&["kb::slug", "kb::page_edit"]),
                &[],
                &s(&["kb::slug(x)"]),
            ),
            limits: Limits::default(),
        };
        let modes = ModeTable::new(vec![mode]).unwrap();
        let mut agents = AgentCatalog::default();
        agents.insert(Agent {
            name: "reviewer".into(),
            description: String::new(),
            system_prompt: String::new(),
            model: None,
            provider: None,
            default_mode: None,
            disallowed_tools: s(&["kb::slug", "write"]),
        });
        let found = inert_rules(&["kb::slug"], &modes, &agents);
        assert_eq!(
            found,
            [
                ("mode `build`".to_string(), "kb::slug".to_string()),
                ("mode `build`".to_string(), "kb::slug(x)".to_string()),
                ("agent `reviewer`".to_string(), "kb::slug".to_string()),
            ]
        );
        assert!(inert_rules(&["kb::other"], &modes, &agents).is_empty());
    }
}
