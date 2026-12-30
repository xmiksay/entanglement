//! Grade-keyed rule resolution — the one precedence every rule set uses
//! (#936): **deny > ask > allow, first match**. Among every rule that
//! matches a call, a `deny` wins over a `prompt` (core's `Permission::Ask`),
//! which wins over an `allow`; within the winning grade the first declared
//! rule decides (it is the one a repeat escalation keys on, ADR-0247). No
//! rule matching leaves the mode's `default`.
//!
//! So an `allow` never carves an exception out of a `deny` or a `prompt`:
//! tuning a mode can only ever narrow what a shipped `deny` forbids, never
//! reopen it, and the reader learns a call's grade by asking "does any deny
//! match? any prompt? any allow?" — no lengths, kinds or order to weigh.
//!
//! A key matches either by tool (`bash`, `*`, `bash(git *)`, `bash{/tmp/*}`,
//! [`rule_matches`]) or, spelled bare as one of the five
//! capability classes (`read`/`write`/`exec`/`plan`/`control`), by any tool
//! carrying that capability ([`capability_class`]). A rule naming a
//! non-maskable tool never matches (ADR-0232), and `control` reaches only a
//! pure orchestration tool.
//!
//! **Compound commands** — a [`ArgKind::Command`] argument split on
//! `&&`/`||`/`;`/`|`/`&` (ADR-0197) — are graded per segment and folded to
//! the strictest; a command the splitter can't fully account for
//! ([`crate::shell_split::SplitOutcome::Opaque`]) grades at the mode's
//! `default` outright — no whole-string fallback guess.

use entanglement_core::Permission;

use crate::capability::Capability;
use crate::permission::min_permission;
use crate::shell_split::{self, SplitOutcome};
use crate::tools::ArgKind;

mod key;
pub use key::rule_matches;

/// One graded entry: the raw key exactly as written, the grade it carries,
/// and — for a bare capability-class key — which class it names, so a call
/// is tested against its capability slice instead of its tool name.
#[derive(Debug, Clone, PartialEq)]
struct Entry {
    key: String,
    grade: Permission,
    class: Option<Capability>,
}

impl Entry {
    fn matches(
        &self,
        tool_name: &str,
        capabilities: &[Capability],
        arg: Option<&str>,
        workdir: Option<&str>,
    ) -> bool {
        match self.class {
            // `control` reaches only a pure orchestration tool (ADR-0232):
            // its allow must not lift a mixed tool (`exec` + `control`) off
            // the mode's `default`.
            Some(Capability::Control) => capabilities == [Capability::Control],
            Some(class) => capabilities.contains(&class),
            // A rule naming a non-maskable tool is inert (ADR-0232): only its
            // class (`propose_plan`'s `plan`) or a `*` rule grades it, which
            // is what skutter's config warning (`config::mode_warn`) promises.
            None if rule_tool_name(&self.key) == tool_name
                && crate::tool_names::is_non_maskable(tool_name) =>
            {
                false
            }
            None => rule_matches(&self.key, tool_name, arg, workdir),
        }
    }
}

/// One mode's rule table: every `deny`/`allow`/`prompt` entry, in
/// declaration order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rules {
    entries: Vec<Entry>,
}

impl Rules {
    /// Build from the raw YAML `deny`/`allow`/`prompt` lists (ADR-0207 §4's
    /// three grade-keyed lists).
    pub fn from_lists(deny: &[String], allow: &[String], prompt: &[String]) -> Self {
        let mut rules = Rules::default();
        for key in deny {
            rules.push(key, Permission::Deny);
        }
        for key in allow {
            rules.push(key, Permission::Allow);
        }
        for key in prompt {
            rules.push(key, Permission::Ask);
        }
        rules
    }

    /// Add one rule. There is no removal: a `deny` added on top narrows,
    /// and nothing added can reopen a `deny`.
    pub(super) fn push(&mut self, key: &str, grade: Permission) {
        self.entries.push(Entry {
            key: key.to_string(),
            grade,
            class: capability_class(key),
        });
    }

    /// Whether `class` carries an exact (unscoped) `deny` entry — the
    /// tuning guard's question (ADR-0207 §5).
    pub(super) fn class_is_denied(&self, class: Capability) -> bool {
        self.entries
            .iter()
            .any(|e| e.class == Some(class) && e.grade == Permission::Deny)
    }

    /// The strictest grade among the bare (unscoped, non-class) rules naming
    /// exactly `tool`. Such a rule matches every call to `tool`, so under
    /// deny > prompt > allow nothing laxer on the same tool can ever take
    /// effect — `skutter`'s tuning check warns on that no-op.
    pub fn bare_tool_grade(&self, tool: &str) -> Option<Permission> {
        self.entries
            .iter()
            .filter(|e| e.class.is_none() && e.key == tool)
            .map(|e| e.grade)
            .reduce(min_permission)
    }

    /// Every rule as `(key, grade)`, in declaration order — display-only
    /// (`skutter inspect modes`).
    pub fn iter(&self) -> impl Iterator<Item = (&str, Permission)> {
        self.entries.iter().map(|e| (e.key.as_str(), e.grade))
    }

    /// The deciding entry for one call: the first matching `deny`, else the
    /// first matching `prompt`, else the first matching `allow`.
    fn first_match(
        &self,
        tool_name: &str,
        capabilities: &[Capability],
        arg: Option<&str>,
        workdir: Option<&str>,
    ) -> Option<&Entry> {
        [Permission::Deny, Permission::Ask, Permission::Allow]
            .into_iter()
            .find_map(|grade| {
                self.entries
                    .iter()
                    .find(|e| e.grade == grade && e.matches(tool_name, capabilities, arg, workdir))
            })
    }
}

/// A bare (unscoped) key spelled exactly like one of the five capability
/// classes always names the class, never the same-named literal tool
/// (`read`, `write` are both class names *and* real registered tools). A
/// *scoped* key (`write(pattern)`) always names the literal tool instead,
/// since scoping is only defined for tools.
pub fn capability_class(key: &str) -> Option<Capability> {
    match key {
        "read" => Some(Capability::Read),
        "write" => Some(Capability::Write),
        "exec" => Some(Capability::Exec),
        "plan" => Some(Capability::Plan),
        "control" => Some(Capability::Control),
        _ => None,
    }
}

/// The tool name a rule key names: everything before an argument (`(`) or
/// workdir (`{`) scope, or the whole key if unscoped. Public for `skutter`'s
/// stale-rule-name config check, which validates the tool part of a key
/// like `bash(cargo check)` against the compile-time vocabulary.
pub fn rule_tool_name(key: &str) -> &str {
    let cut = key.find(['(', '{']).unwrap_or(key.len());
    &key[..cut]
}

/// The grade of the deciding argument- or workdir-scoped rule for literal
/// `tool` that matches `arg`; `None` when none does. ADR-0227's "explicit
/// `http(...)` rule" test: a bare tool or class entry never counts. `skip`
/// drops entries by key (the project layer's, which must not unlock).
pub(crate) fn scoped_grade(
    rules: &Rules,
    tool: &str,
    arg: Option<&str>,
    skip: impl Fn(&str) -> bool,
) -> Option<Permission> {
    let scoped = Rules {
        entries: rules
            .entries
            .iter()
            .filter(|e| {
                e.class.is_none()
                    && rule_tool_name(&e.key) == tool
                    && e.key != tool
                    && !skip(&e.key)
            })
            .cloned()
            .collect(),
    };
    scoped.first_match(tool, &[], arg, None).map(|e| e.grade)
}

/// The precedence in one sentence — what `skutter inspect modes` prints.
pub const PRECEDENCE: &str = "deny > prompt > allow: any matching deny wins, else any matching \
     prompt, else any matching allow, else the default; within a grade the \
     first rule decides.";

/// The grade one call resolves to under `rules` + `default`, and the rule
/// that decided it (`None`: the default did). A [`ArgKind::Command`]
/// argument grades per compound segment (ADR-0197) and folds to the
/// strictest — any segment `Deny` denies the whole command; the deciding
/// rule is the one of the first segment at the folded grade. A simple
/// command is one segment.
///
/// [`SplitOutcome::Opaque`] grades at `default` directly — a construct the
/// splitter can't fully account for is never graded on a guess (ADR-0207
/// §4): a mode's `default` already *is* the safe fallback here.
fn decide<'a>(
    rules: &'a Rules,
    default: Permission,
    tool_name: &str,
    capabilities: &[Capability],
    arg: Option<&str>,
    kind: ArgKind,
    workdir: Option<&str>,
) -> (Permission, Option<&'a Entry>) {
    let single = |arg: Option<&str>| {
        rules
            .first_match(tool_name, capabilities, arg, workdir)
            .map_or((default, None), |e| (e.grade, Some(e)))
    };
    let command = arg.filter(|_| kind == ArgKind::Command);
    let Some(command) = command else {
        return single(arg);
    };
    let SplitOutcome::Segments(segments) = shell_split::split(command) else {
        return (default, None);
    };
    let mut folded: Option<(Permission, Option<&Entry>)> = None;
    for seg in &segments {
        let (grade, entry) = single(Some(seg));
        if grade == Permission::Deny {
            return (grade, entry);
        }
        if folded.is_none_or(|(acc, _)| min_permission(acc, grade) != acc) {
            folded = Some((grade, entry));
        }
    }
    folded.unwrap_or((Permission::Allow, None))
}

/// Resolve the grade for one call under a mode's `default` + [`Rules`],
/// per compound segment for a command argument ([`decide`]).
pub fn resolve(
    rules: &Rules,
    default: Permission,
    tool_name: &str,
    capabilities: &[Capability],
    arg: Option<&str>,
    kind: ArgKind,
    workdir: Option<&str>,
) -> Permission {
    decide(rules, default, tool_name, capabilities, arg, kind, workdir).0
}

/// The key and grade of the rule that decided [`resolve`]'s grade, when it
/// is a scoped rule naming the tool (`bash(rm -r*)`) — the repeat
/// escalation's "same call" (ADR-0247). `None` when the mode's `default`
/// decided, or a rule as wide as the default: a class (`exec`), a `*`, or a
/// bare tool name, each of which would make every call of the tool "the
/// same".
pub(crate) fn deciding_rule(
    rules: &Rules,
    default: Permission,
    tool_name: &str,
    capabilities: &[Capability],
    arg: Option<&str>,
    kind: ArgKind,
    workdir: Option<&str>,
) -> Option<(String, Permission)> {
    decide(rules, default, tool_name, capabilities, arg, kind, workdir)
        .1
        .filter(|e| e.class.is_none() && rule_tool_name(&e.key) == tool_name && e.key != tool_name)
        .map(|e| (e.key.clone(), e.grade))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_grade_sees_only_argument_scoped_rules_for_the_tool() {
        let rules = Rules::from_lists(
            &["http(DELETE *)".to_string()],
            &[
                "exec".to_string(),
                "http".to_string(),
                "http(GET https://a.io/*)".to_string(),
            ],
            &[],
        );
        let g = |arg: &str| scoped_grade(&rules, "http", Some(arg), |_| false);
        assert_eq!(g("GET https://a.io/x"), Some(Permission::Allow));
        assert_eq!(g("DELETE https://a.io/x"), Some(Permission::Deny));
        assert_eq!(
            g("POST https://a.io/x"),
            None,
            "bare `http`/`exec` never count"
        );
    }

    /// #936: an allow never reopens a deny, however specific — the old
    /// longest-match carve-out (`write(plans/*)` over `deny: [write]`) is
    /// gone.
    #[test]
    fn a_matching_deny_wins_over_a_more_specific_allow() {
        let rules = Rules::from_lists(
            &["write".to_string()],
            &["write(.entanglement/plans/*.md)".to_string()],
            &[],
        );
        let g = |arg| {
            resolve(
                &rules,
                Permission::Ask,
                "write",
                &[Capability::Write],
                Some(arg),
                ArgKind::Path,
                None,
            )
        };
        assert_eq!(g(".entanglement/plans/phase1.md"), Permission::Deny);
        assert_eq!(g("README.md"), Permission::Deny);
    }

    #[test]
    fn a_scoped_deny_narrows_a_bare_allow() {
        let rules = Rules::from_lists(&["bash(rm *)".to_string()], &["bash".to_string()], &[]);
        let g = |cmd| {
            resolve(
                &rules,
                Permission::Ask,
                "bash",
                &[Capability::Exec],
                Some(cmd),
                ArgKind::Command,
                None,
            )
        };
        assert_eq!(g("rm -rf x"), Permission::Deny);
        assert_eq!(g("ls"), Permission::Allow);
    }

    /// deny > ask > allow, whatever the keys' kinds, lengths or order.
    #[test]
    fn the_strictest_matching_grade_wins() {
        let caps = [Capability::Read, Capability::Write, Capability::Exec];
        let g = |deny: &[&str], allow: &[&str], prompt: &[&str], arg| {
            let l = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            let rules = Rules::from_lists(&l(deny), &l(allow), &l(prompt));
            resolve(
                &rules,
                Permission::Allow,
                "script",
                &caps,
                arg,
                ArgKind::Path,
                None,
            )
        };
        // A bare prompt on the tool beats a longer scoped allow and a class
        // allow; a `*` deny beats a named allow and a class allow.
        let ok = Some("ok/x.rn");
        assert_eq!(
            g(&[], &["script(ok/*)", "write"], &["script"], ok),
            Permission::Ask
        );
        assert_eq!(g(&["*"], &["script", "write"], &[], ok), Permission::Deny);
        // A class deny beats a named allow.
        assert_eq!(g(&["exec"], &["script(ok/*)"], &[], ok), Permission::Deny);
        // A class prompt beats a `*` allow.
        assert_eq!(g(&[], &["*"], &["write"], ok), Permission::Ask);
        // A rule that does not match the argument takes no part.
        assert_eq!(
            g(&["script(bad/*)"], &["script"], &[], ok),
            Permission::Allow
        );
        // Same key under two grades: the stricter.
        assert_eq!(
            g(&["script"], &["script"], &["script"], ok),
            Permission::Deny
        );
        assert_eq!(g(&[], &["script"], &["script"], ok), Permission::Ask);
    }

    #[test]
    fn unmatched_call_falls_through_to_default() {
        let rules = Rules::default();
        assert_eq!(
            resolve(
                &rules,
                Permission::Ask,
                "bash",
                &[Capability::Exec],
                Some("curl x"),
                ArgKind::Command,
                None
            ),
            Permission::Ask
        );
    }

    #[test]
    fn bare_class_key_denies_every_tool_with_that_capability_not_just_the_literal_name() {
        // "write" in a deny list must be the class, matching any tool that
        // declares Capability::Write (here: "edit"), not a tool-rule keyed
        // to a literal tool named "write".
        let rules = Rules::from_lists(&["write".to_string()], &[], &[]);
        assert_eq!(
            resolve(
                &rules,
                Permission::Allow,
                "edit",
                &[Capability::Write],
                None,
                ArgKind::None,
                None
            ),
            Permission::Deny
        );
    }

    /// Within the winning grade the first declared rule decides — the key a
    /// repeat escalation keys on (ADR-0247).
    #[test]
    fn the_first_rule_of_the_winning_grade_decides() {
        let rules = Rules::from_lists(
            &[],
            &["exec".to_string()],
            &["bash(rm -r*)".to_string(), "bash(rm *)".to_string()],
        );
        assert_eq!(
            deciding_rule(
                &rules,
                Permission::Allow,
                "bash",
                &[Capability::Exec],
                Some("rm -r x"),
                ArgKind::Command,
                None
            ),
            Some(("bash(rm -r*)".to_string(), Permission::Ask))
        );
    }

    #[test]
    fn deny_on_any_segment_denies_the_whole_compound_command() {
        let rules = Rules::from_lists(
            &["bash(rm *)".to_string()],
            &["bash(find *)".to_string()],
            &[],
        );
        assert_eq!(
            resolve(
                &rules,
                Permission::Ask,
                "bash",
                &[Capability::Exec],
                Some("find . && rm x"),
                ArgKind::Command,
                None
            ),
            Permission::Deny
        );
    }

    #[test]
    fn unparseable_compound_command_grades_at_default_not_a_guess() {
        let rules = Rules::from_lists(&[], &["bash(find *)".to_string()], &[]);
        assert_eq!(
            resolve(
                &rules,
                Permission::Ask,
                "bash",
                &[Capability::Exec],
                Some("find . > out.txt"),
                ArgKind::Command,
                None
            ),
            Permission::Ask,
            "output redirection is Opaque to the splitter; must not ride the find allow"
        );
        assert_eq!(
            resolve(
                &rules,
                Permission::Deny,
                "bash",
                &[Capability::Exec],
                Some("find . > out.txt"),
                ArgKind::Command,
                None
            ),
            Permission::Deny,
            "Opaque grades at whatever `default` the mode has, not a fixed fallback"
        );
    }

    /// ADR-0232: a rule naming a non-maskable tool never matches — the plan
    /// class stays `propose_plan`'s only gate, both ways, and a `*` rule
    /// still reaches it.
    #[test]
    fn a_rule_naming_propose_plan_is_inert_its_class_decides() {
        let plan = [Capability::Plan];
        let g = |deny: &[&str], allow: &[&str]| {
            let s = |l: &[&str]| l.iter().map(|k| k.to_string()).collect::<Vec<_>>();
            let rules = Rules::from_lists(&s(deny), &s(allow), &[]);
            resolve(
                &rules,
                Permission::Ask,
                "propose_plan",
                &plan,
                None,
                ArgKind::None,
                None,
            )
        };
        assert_eq!(g(&["plan"], &["propose_plan"]), Permission::Deny);
        assert_eq!(g(&["propose_plan"], &["plan"]), Permission::Allow);
        assert_eq!(
            g(&["propose_plan"], &[]),
            Permission::Ask,
            "falls to default"
        );
        assert_eq!(
            g(&["*"], &["plan"]),
            Permission::Deny,
            "`*` still reaches it"
        );
        // Every other tool keeps its named rules.
        let rules = Rules::from_lists(&["agent".to_string()], &["control".to_string()], &[]);
        let control = [Capability::Control];
        assert_eq!(
            resolve(
                &rules,
                Permission::Ask,
                "agent",
                &control,
                None,
                ArgKind::None,
                None
            ),
            Permission::Deny
        );
    }

    /// ADR-0232: the built-ins' `control` allow must not widen a tool that
    /// also carries another class — it follows that class instead.
    #[test]
    fn the_control_class_only_matches_a_pure_control_tool() {
        let research = Rules::from_lists(
            &["write".to_string(), "plan".to_string()],
            &["read".to_string(), "control".to_string()],
            &[],
        );
        let g = |rules: &Rules, caps: &[Capability]| {
            resolve(
                rules,
                Permission::Ask,
                "mixed",
                caps,
                None,
                ArgKind::None,
                None,
            )
        };
        let write_control = [Capability::Write, Capability::Control];
        let exec_control = [Capability::Exec, Capability::Control];
        assert_eq!(g(&research, &write_control), Permission::Deny);
        assert_eq!(
            g(&research, &exec_control),
            Permission::Ask,
            "exec: default"
        );
        let plan = Rules::from_lists(
            &["write".to_string()],
            &[
                "read".to_string(),
                "plan".to_string(),
                "control".to_string(),
            ],
            &[],
        );
        assert_eq!(g(&plan, &exec_control), Permission::Ask);
        assert_eq!(g(&plan, &[Capability::Control]), Permission::Allow);
        let build = Rules::from_lists(&[], &["exec".to_string(), "control".to_string()], &[]);
        assert_eq!(g(&build, &exec_control), Permission::Allow);
    }

    /// Only a bare, non-class key naming exactly the tool counts, and the
    /// strictest such grade wins.
    #[test]
    fn bare_tool_grade_reads_only_exact_unscoped_keys() {
        let s = |v: &[&str]| v.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        let rules = Rules::from_lists(
            &s(&["bash(rm *)", "write"]),
            &s(&["script"]),
            &s(&["script", "bash(git push*)"]),
        );
        assert_eq!(rules.bare_tool_grade("script"), Some(Permission::Ask));
        assert_eq!(rules.bare_tool_grade("bash"), None);
        assert_eq!(rules.bare_tool_grade("write"), None, "a class key");
    }
}
