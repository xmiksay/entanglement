//! Startup warning for a `config.yml` rule — a `modes:` tuning rule or a
//! `permissions:` ceiling rule — whose tool name can never match a call.
//!
//! ADR-0166 shipped this exact posture for the old agent-borne `tools:`
//! mask and `permission:` rule keys; ADR-0207 stage 4c deleted the mask
//! (and with it `is_recognized_mask_entry`'s only caller,
//! `warn_unrecognized_mask_entries`) but not the failure mode: a rule naming
//! a renamed or nonexistent tool still loads silently and grades nothing — a
//! typo is an invisible no-op. This module restores the warning for the rule
//! language that replaced the mask, reusing `is_recognized_mask_entry`
//! unchanged rather than inventing a second vocabulary check. A *known* name
//! dispatch never grades under its own name (`mcp`, the discovery tools, the
//! script-only read variants `read_raw`/`*_json`, the bookkeeping Control
//! tools — `tool_vocab::non_maskable_reason`, #843/#849) is the same
//! invisible no-op and warns with the reason instead. For `propose_plan`
//! the no-op is enforced, not incidental: the matcher skips a rule naming a
//! non-maskable tool (`mode::rules`), so only its `plan` class grades it.
//! A key whose *scope* the matcher never tests is the registered tool's
//! question, so it is only collected here ([`scoped_rules`]) and checked
//! once the registry exists ([`super::scope_warn`], #962).

use serde_yaml::{Mapping, Value};

use super::scope_warn::{is_scoped, ScopedRule};
use super::RawLayer;
use crate::mode::{capability_class, rule_tool_name};
use crate::tool_vocab::{is_recognized_mask_entry, non_maskable_reason};

/// The three rule-list keys a `modes:` mode entry (`mode::ModeTuning`) and
/// the `permissions:` ceiling (`config::ceiling::RawCeiling`) both carry.
/// Kept as a local constant instead of deserializing through either type —
/// this module works on the raw pre-merge YAML of each layer, not the final
/// merged config.
const GRADE_KEYS: [&str; 3] = ["allow", "deny", "prompt"];

/// The `scope` a `permissions:` ceiling rule is reported under (a `modes:`
/// rule reports its mode name).
pub(super) const CEILING_SCOPE: &str = "permissions";

/// `(source, scope, entry)` for every rule in any layer's own `modes:` block
/// (scope = the mode name) or `permissions:` block (scope =
/// [`CEILING_SCOPE`]) whose tool name can never match: one the compile-time
/// vocabulary can't vouch for, or a non-maskable one. Checked against each
/// layer's *own* YAML — not the final merged config — so the warning names
/// the file that actually wrote the offending line, mirroring
/// `ceiling_warn`'s per-layer approach. The rule's tool part (everything
/// before an argument/workdir scope, [`rule_tool_name`]) is what's checked
/// against the vocabulary: an exact-argument scoped rule like
/// `bash(cargo check)` carries no wildcard of its own and must not
/// false-positive just because the whole entry isn't a known literal. The
/// scope itself is checked later, against the registry ([`scoped_rules`]).
/// An unscoped `mcp__<server>__<tool>` name, a bare capability class key,
/// or a bare `*` is never flagged (MCP tools register after config load); a
/// tool-name glob like `mcp__gh__*` is, since rule keys never glob the tool
/// part ([`no_match_reason`]).
pub(super) fn stale_rule_names(layers: &[RawLayer]) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for (source, scope, entry) in every_rule(layers) {
        if is_stale(entry) {
            out.push((source.to_string(), scope.to_string(), entry.to_string()));
        }
    }
    out
}

/// The 0.8 name of the `script` tool (#1019).
const RETIRED_SCRIPT_TOOL: &str = "rhai";

/// Refuse a rule naming the 0.8 `rhai` tool — bare or scoped — in any
/// layer's `modes:` or `permissions:` block. A typo only warns, but a
/// `deny: [rhai]` that silently stopped denying when the tool became
/// `script` must not load: old names are an error, not a no-op (#1019).
pub(super) fn reject_retired_rules(layers: &[RawLayer]) -> anyhow::Result<()> {
    match every_rule(layers).find(|(_, _, entry)| rule_tool_name(entry) == RETIRED_SCRIPT_TOOL) {
        Some((source, scope, entry)) => anyhow::bail!(
            "{source}: `{scope}` rule `{entry}` names the `rhai` tool, which is `script` since \
             0.9 — rename it (`script`, `script(<path>)`)"
        ),
        None => Ok(()),
    }
}

/// Every rule key that names a recognized tool (or `*`) and carries an
/// argument or workdir scope, for [`super::scope_warn`] to check once the
/// registry exists. A stale name is left to [`stale_rule_names`]: its scope
/// is moot.
pub(super) fn scoped_rules(layers: &[RawLayer]) -> Vec<ScopedRule> {
    every_rule(layers)
        .filter(|(_, _, entry)| capability_class(entry).is_none() && !is_stale(entry))
        .filter(|(_, _, entry)| is_scoped(entry))
        .map(|(source, scope, entry)| ScopedRule {
            source: source.to_string(),
            scope: scope.to_string(),
            entry: entry.to_string(),
        })
        .collect()
}

/// `(source, scope, entry)` for every string rule in any layer's own
/// `modes:` block (scope = the mode name) or `permissions:` block (scope =
/// [`CEILING_SCOPE`]).
fn every_rule(layers: &[RawLayer]) -> impl Iterator<Item = (&str, &str, &str)> {
    layers.iter().flat_map(|layer| {
        let modes = layer
            .doc
            .get("modes")
            .and_then(Value::as_mapping)
            .into_iter()
            .flatten()
            .filter_map(|(k, v)| Some((k.as_str()?, v.as_mapping()?)));
        let ceiling = layer
            .doc
            .get(CEILING_SCOPE)
            .and_then(Value::as_mapping)
            .map(|m| (CEILING_SCOPE, m));
        modes.chain(ceiling).flat_map(move |(scope, rules)| {
            rule_entries(rules).map(move |entry| (layer.source.as_str(), scope, entry))
        })
    })
}

/// Every string rule under `rules`' grade lists.
fn rule_entries(rules: &Mapping) -> impl Iterator<Item = &str> {
    GRADE_KEYS
        .iter()
        .filter_map(|grade| rules.get(*grade).and_then(Value::as_sequence))
        .flatten()
        .filter_map(Value::as_str)
}

fn is_stale(entry: &str) -> bool {
    rule_never_matches(entry).is_some()
}

/// Why rule key `entry` can never match a call, or `None` when it can: the
/// same vocabulary check as a `config.yml` rule, for a rule list that lives
/// elsewhere — an agent's `disallowed_tools` (#936).
pub(crate) fn rule_never_matches(entry: &str) -> Option<String> {
    if capability_class(entry).is_some() {
        return None;
    }
    let tool = rule_tool_name(entry);
    no_match_reason(entry).or_else(|| {
        (!is_recognized_mask_entry(tool))
            .then(|| format!("`{tool}` is not a known tool name — a stale or typo'd name"))
    })
}

/// Why a rule whose tool part is a *known* spelling still never matches: a
/// non-maskable name, a tool-name glob — rule keys match the tool part
/// exactly, only a bare `*` is a wildcard (the runtime matcher's
/// `rule_matches`) — or the removed `call` tool.
fn no_match_reason(entry: &str) -> Option<String> {
    let tool = rule_tool_name(entry);
    if tool != "*" && tool.contains(['*', '?']) {
        return Some(format!(
            "rule tool names match exactly — `{tool}` is no glob here (only a bare `*` is); \
             name each tool, e.g. `mcp__<server>__<tool>`"
        ));
    }
    if let Some(reason) = non_maskable_reason(tool) {
        return Some(reason);
    }
    // A deny written against the removed tool used to bind `bash` too; say
    // so, or the user never learns their deny stopped being enforced.
    if tool == "call" {
        return Some(format!(
            "the argv `call` tool was removed (#916) and `{entry}` no longer \
             binds `bash` — rewrite it as `bash(...)`"
        ));
    }
    None
}

/// Log one warning per stale rule. Called once per config load. Non-fatal,
/// exactly like ADR-0166's original: a rule this check can't vouch for is
/// *suspicious*, not *provably wrong* (the compile-time vocabulary itself
/// can lag a brand-new tool), so it degrades the one rule loudly rather than
/// aborting startup.
///
/// Logs only a finding new since this root's previous load
/// ([`super::warn_once`], #785/#813). Returns how many it logged.
pub(super) fn warn_stale_rule_names(layers: &[RawLayer], root: Option<&std::path::Path>) -> usize {
    let stale = stale_rule_names(layers);
    let keys: Vec<String> = stale
        .iter()
        .map(|(s, m, e)| format!("{s}\0{m}\0{e}"))
        .collect();
    let fresh = super::warn_once::fresh(super::warn_once::scope("mode", root, layers), &keys);
    let mut logged = 0;
    for ((source, scope, entry), _) in stale.into_iter().zip(fresh).filter(|(_, f)| *f) {
        logged += 1;
        match no_match_reason(&entry) {
            Some(reason) => tracing::warn!(
                %source,
                %scope,
                %entry,
                "config.yml rule can never match a call — it has no effect: {reason}"
            ),
            None => tracing::warn!(
                %source,
                %scope,
                %entry,
                "config.yml rule names an unrecognized tool — likely a stale or \
                 typo'd name; it will silently never match anything"
            ),
        }
    }
    logged
}

#[cfg(test)]
mod tests {
    use super::super::ConfigLayer;
    use super::*;

    fn layer(layer: ConfigLayer, yaml: &str) -> RawLayer {
        RawLayer {
            layer,
            source: format!("test ({})", layer.label()),
            doc: serde_yaml::from_str(yaml).unwrap(),
        }
    }

    #[test]
    fn a_nonsense_tool_name_warns() {
        let layers = vec![layer(
            ConfigLayer::Project,
            "modes:\n  research:\n    allow: [\"totally_bogus_tool\"]\n",
        )];
        let stale = stale_rule_names(&layers);
        assert_eq!(
            stale,
            vec![(
                "test (project)".to_string(),
                "research".to_string(),
                "totally_bogus_tool".to_string(),
            )]
        );
    }

    /// #785: a reload re-running the same load logs nothing new; a changed
    /// finding still warns.
    #[test]
    fn a_repeated_load_warns_once_per_finding() {
        let yaml = "modes:\n  research:\n    allow: [\"dedupe_785_bogus\"]\n";
        let layers = vec![layer(ConfigLayer::Project, yaml)];
        assert_eq!(warn_stale_rule_names(&layers, None), 1);
        assert_eq!(warn_stale_rule_names(&layers, None), 0);
        let changed = vec![layer(
            ConfigLayer::Project,
            "modes:\n  research:\n    allow: [\"dedupe_785_other\"]\n",
        )];
        assert_eq!(warn_stale_rule_names(&changed, None), 1);
    }

    #[test]
    fn a_renamed_tool_name_still_warns_like_adr_0166s_original_examples() {
        let layers = vec![layer(
            ConfigLayer::User,
            "modes:\n  build:\n    deny: [\"agent_spawn\"]\n",
        )];
        let stale = stale_rule_names(&layers);
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].2, "agent_spawn");
    }

    #[test]
    fn a_legitimate_mcp_tool_does_not_warn() {
        let layers = vec![layer(
            ConfigLayer::Project,
            "modes:\n  research:\n    allow: [\"mcp__docs__search\"]\n",
        )];
        assert!(stale_rule_names(&layers).is_empty());
    }

    #[test]
    fn a_legitimate_scoped_bash_rule_does_not_warn() {
        let layers = vec![layer(
            ConfigLayer::Project,
            "modes:\n  research:\n    allow: [\"bash(cargo *)\"]\n",
        )];
        assert!(stale_rule_names(&layers).is_empty());
    }

    /// The tool part (`bash`) is what's checked, not the whole entry — an
    /// exact-argument scoped rule with no glob character must not
    /// false-positive just because it lacks a `*`.
    #[test]
    fn an_exact_scoped_rule_with_no_wildcard_does_not_warn() {
        let layers = vec![layer(
            ConfigLayer::Project,
            "modes:\n  research:\n    allow: [\"bash(cargo check)\"]\n",
        )];
        assert!(stale_rule_names(&layers).is_empty());
    }

    #[test]
    fn a_capability_class_name_does_not_warn() {
        let layers = vec![layer(
            ConfigLayer::Project,
            "modes:\n  build:\n    deny: [\"write\"]\n",
        )];
        assert!(stale_rule_names(&layers).is_empty());
    }

    /// ADR-0228 retired skill-declared `skill__*` tools: a rule naming one
    /// is stale now.
    #[test]
    fn a_retired_skill_tool_warns() {
        let layers = vec![layer(
            ConfigLayer::Project,
            "modes:\n  build:\n    prompt: [\"skill__deploy__ship\"]\n",
        )];
        assert_eq!(stale_rule_names(&layers).len(), 1);
    }

    /// ADR-0228: the launch grades on its script `path`, so a scoped
    /// `script(...)` rule is as valid as a bare `script`. (Whether `build`'s
    /// shipped bare `script` prompt outranks it is `shadow_warn`'s check.)
    #[test]
    fn scoped_and_bare_script_rules_do_not_warn() {
        let layers = vec![layer(
            ConfigLayer::Project,
            "modes:\n  build:\n    allow: [\"script(scripts/*)\", \"script\"]\n",
        )];
        assert!(stale_rule_names(&layers).is_empty());
    }

    /// #1019: the tool is `script`; a 0.8 `rhai(...)` or bare `rhai` rule
    /// would grade nothing — a `deny` silently stops denying — so it is a
    /// load error in a mode rule and in the ceiling alike.
    #[test]
    fn an_old_rhai_rule_is_an_error() {
        for yaml in [
            "modes:\n  build:\n    deny: [\"rhai\"]\n",
            "modes:\n  build:\n    allow: [\"rhai(scripts/*)\"]\n",
            "permissions:\n  deny: [\"rhai\"]\n",
        ] {
            let layers = vec![layer(ConfigLayer::Project, yaml)];
            let err = reject_retired_rules(&layers).expect_err(yaml).to_string();
            assert!(err.contains("`rhai`") && err.contains("script"), "{err}");
        }
        let ok = vec![layer(
            ConfigLayer::Project,
            "modes:\n  build:\n    deny: [\"script\", \"script(x/*)\"]\n",
        )];
        assert!(reject_retired_rules(&ok).is_ok());
    }

    #[test]
    fn no_modes_block_reports_nothing() {
        let layers = vec![layer(ConfigLayer::User, "verbose: true\n")];
        assert!(stale_rule_names(&layers).is_empty());
    }

    /// #843: a known name dispatch never grades under its own name is as
    /// inert as a typo — in a mode rule and in the ceiling alike.
    #[test]
    fn non_maskable_names_warn_in_mode_and_ceiling_rules() {
        let layers = vec![layer(
            ConfigLayer::User,
            "modes:\n  build:\n    deny: [\"mcp\", \"list_mcp\"]\n\
             permissions:\n  deny: [\"glob_json\", \"mcp(*)\", \"bash\"]\n",
        )];
        let stale: Vec<(String, String)> = stale_rule_names(&layers)
            .into_iter()
            .map(|(_, scope, entry)| (scope, entry))
            .collect();
        let want = |scope: &str, entry: &str| (scope.to_string(), entry.to_string());
        assert_eq!(
            stale,
            vec![
                want("build", "mcp"),
                want("build", "list_mcp"),
                want(CEILING_SCOPE, "glob_json"),
                want(CEILING_SCOPE, "mcp(*)"),
            ]
        );
    }

    /// #849: a rule naming a bookkeeping Control tool warns, in a mode rule
    /// and in the ceiling; the builtin-style `plan` class rule that actually
    /// gates `propose_plan` does not, nor does a rule naming `agent` (graded).
    #[test]
    fn bookkeeping_control_tool_rules_warn_but_their_class_and_agent_do_not() {
        let tools = [
            "poll",
            "ask_user",
            "update_tasks",
            "request_mode",
            "propose_plan",
        ];
        let list = tools.map(|t| format!("\"{t}\"")).join(", ");
        let layers = vec![layer(
            ConfigLayer::User,
            &format!(
                "modes:\n  plan:\n    deny: [{list}, \"plan\", \"agent\", \"agent_send\"]\n\
                 permissions:\n  prompt: [\"propose_plan(*)\", \"control\"]\n"
            ),
        )];
        let stale: Vec<(String, String)> = stale_rule_names(&layers)
            .into_iter()
            .map(|(_, scope, entry)| (scope, entry))
            .collect();
        let mut want: Vec<(String, String)> = tools
            .iter()
            .map(|t| ("plan".to_string(), t.to_string()))
            .collect();
        want.push((CEILING_SCOPE.to_string(), "propose_plan(*)".to_string()));
        assert_eq!(stale, want);
        let why = no_match_reason("propose_plan").unwrap();
        assert!(why.contains("name `plan` instead"), "{why}");
    }

    /// ADR-0235: the spawning pair grades on its target, so a scoped rule
    /// on either is live; a scoped rule on a tool dispatch never grades
    /// still warns.
    #[test]
    fn scoped_spawning_rules_do_not_warn_but_a_scoped_non_maskable_one_does() {
        let layers = vec![layer(
            ConfigLayer::User,
            "modes:\n  build:\n    deny: [\"agent(plan)\", \"agent_send(acme:*)\", \"poll(x)\"]\n",
        )];
        let stale: Vec<String> = stale_rule_names(&layers)
            .into_iter()
            .map(|(_, _, entry)| entry)
            .collect();
        assert_eq!(stale, vec!["poll(x)".to_string()]);
    }

    #[test]
    fn a_per_tool_mcp_rule_and_class_keys_do_not_warn() {
        let layers = vec![layer(
            ConfigLayer::User,
            "modes:\n  build:\n    deny: [\"mcp__gh__x\", \"exec\", \"control\", \"*(*.pem)\"]\n\
             permissions:\n  default: allow\n  prompt: [\"plan\", \"mcp__gh__create\"]\n",
        )];
        assert!(stale_rule_names(&layers).is_empty());
    }

    /// A scoped key on a non-maskable tool keeps its own, more specific
    /// reason; the scope itself is checked against the registry later.
    #[test]
    fn a_scoped_non_maskable_rule_warns_by_name() {
        let why = no_match_reason("load_skill(x)").unwrap();
        assert!(why.contains("discovery tool"), "{why}");
        let discovery = layer(
            ConfigLayer::User,
            "modes:\n  build:\n    deny: [\"load_skill(x)\", \"mcp_tools(gh)\"]\n",
        );
        assert_eq!(stale_rule_names(&[discovery]).len(), 2);
    }

    /// #962: a scoped key naming a known tool is collected for the
    /// registry check, never judged by name; a stale name is not.
    #[test]
    fn scoped_keys_are_collected_for_the_registry_check() {
        let layers = vec![layer(
            ConfigLayer::User,
            "modes:\n  build:\n    deny: [\"read{/tmp/*}\", \"bash\", \"bassh(x)\", \"write\"]\n\
             permissions:\n  prompt: [\"mcp__gh__x(foo)\"]\n",
        )];
        assert_eq!(stale_entries_of(&layers), ["bassh(x)"]);
        let scoped: Vec<(String, String)> = scoped_rules(&layers)
            .into_iter()
            .map(|r| (r.scope, r.entry))
            .collect();
        assert_eq!(
            scoped,
            [
                ("build".to_string(), "read{/tmp/*}".to_string()),
                (CEILING_SCOPE.to_string(), "mcp__gh__x(foo)".to_string()),
            ]
        );
    }

    /// #878: every tool that does take an argument keeps its scoped rules
    /// silent — the wildcard tool and a workdir scope too.
    #[test]
    fn scoped_rules_on_argument_taking_tools_do_not_warn() {
        let keys = [
            "bash(cargo *)",
            "agent(plan)",
            "agent_send(acme:*)",
            "read(src/*)",
            "write(docs/*)",
            "edit(src/*)",
            "apply_patch(src/*)",
            "glob(src/**)",
            "grep(src/*)",
            "script(scripts/*)",
            "web_fetch(https://docs.rs/*)",
            "http(GET https://api.github.com/*)",
            "*(*.pem)",
            "bash{/tmp/*}",
            "mcp__gh__create",
        ];
        let list = keys.map(|k| format!("\"{k}\"")).join(", ");
        let layers = vec![layer(
            ConfigLayer::User,
            &format!("modes:\n  build:\n    allow: [{list}]\n"),
        )];
        assert!(
            stale_rule_names(&layers).is_empty(),
            "{:?}",
            stale_rule_names(&layers)
        );
    }

    /// An unrecognized tool part keeps the stale-name warning rather than
    /// blaming the scope.
    #[test]
    fn a_scoped_typo_warns_as_unrecognized() {
        assert_eq!(no_match_reason("bassh(cargo *)"), None);
        let layers = vec![layer(
            ConfigLayer::User,
            "modes:\n  build:\n    deny: [\"bassh(cargo *)\"]\n",
        )];
        assert_eq!(stale_rule_names(&layers).len(), 1);
    }

    #[test]
    fn a_typo_in_the_ceiling_warns() {
        let layers = vec![layer(
            ConfigLayer::User,
            "permissions:\n  deny: [\"bassh\"]\n",
        )];
        let stale = stale_rule_names(&layers);
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].1, CEILING_SCOPE);
    }

    /// #843: rule keys match the tool part exactly, so a server-wide
    /// `mcp__gh__*` rule denies nothing.
    #[test]
    fn a_tool_name_glob_rule_warns() {
        let layers = vec![layer(
            ConfigLayer::User,
            "modes:\n  build:\n    deny: [\"mcp__gh__*\", \"list_?\"]\n",
        )];
        let stale = stale_rule_names(&layers);
        assert_eq!(stale.len(), 2, "{stale:?}");
        let why = no_match_reason("mcp__gh__*").unwrap();
        assert!(why.contains("no glob here"), "{why}");
    }

    fn stale_entries(yaml: &str) -> Vec<String> {
        stale_entries_of(&[layer(ConfigLayer::User, yaml)])
    }

    fn stale_entries_of(layers: &[RawLayer]) -> Vec<String> {
        stale_rule_names(layers)
            .into_iter()
            .map(|(_, _, entry)| entry)
            .collect()
    }

    /// #916: the argv `call` tool is gone, so a rule still naming it — bare
    /// or scoped — warns like any other stale tool name.
    #[test]
    fn a_rule_naming_the_removed_call_tool_warns() {
        let stale = stale_entries("modes:\n  build:\n    deny: [\"call\", \"call(git *)\"]\n");
        assert_eq!(stale, ["call", "call(git *)"]);
        let why = no_match_reason("call(rm *)").unwrap();
        assert!(why.contains("rewrite it as `bash(...)`"), "{why}");
    }
}
