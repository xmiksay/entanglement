//! Permission grades, the rule-key matcher and approval scope.

use serde::{Deserialize, Serialize};

#[cfg(doc)]
use crate::protocol::{InMsg, OutEvent};

/// What the engine does when the model asks to run a host tool. Graded by
/// the runtime from the session's permission mode (#936: deny > ask > allow,
/// first match).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    /// Run immediately, no approval request.
    Allow,
    /// Emit [`OutEvent::ToolRequest`] and wait for the user.
    Ask,
    /// Refuse outright; the model is told the tool was denied by policy.
    Deny,
}

/// A rule set as plain data: `(pattern, grade)` pairs plus the grade used
/// when no rule matches. It carries no matcher of its own — the runtime
/// grades it with the one precedence every rule set uses (#936: a matching
/// `Deny` wins over a matching `Ask`, which wins over a matching `Allow`;
/// within a grade the first declared rule decides). `pattern` is a tool
/// name, `"*"`, a tool-with-argument glob `tool(pattern)` (#173), or a
/// tool-with-workdir glob `tool{pattern}` (#425) — e.g. `bash(git *)`,
/// `edit(src/*)`, `bash{/tmp/*}`; [`rule_matches`] matches one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionProfile {
    pub rules: Vec<(String, Permission)>,
    /// Used when no rule matches.
    pub default: Permission,
}

impl PermissionProfile {
    pub fn new(default: Permission) -> Self {
        Self {
            rules: Vec::new(),
            default,
        }
    }

    /// Add a rule. Declaration order only breaks a tie between two matching
    /// rules of the same grade.
    pub fn with(mut self, pattern: impl Into<String>, perm: Permission) -> Self {
        self.rules.push((pattern.into(), perm));
        self
    }
}

/// A rule key's argument scope, once split from its tool/capability part
/// (#173, #425): unscoped, a `tool(pattern)` command/path glob, or a
/// `tool{pattern}` workdir glob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuleScope<'a> {
    None,
    Arg(&'a str),
    Workdir(&'a str),
}

/// Whether a rule `key` matches a tool `name` + optional `arg`/`workdir`
/// (#173/#425). `key` is `*`, a bare tool name, `tool(pattern)`, or
/// `tool{pattern}`; a scoped rule matches only when the corresponding value
/// is present and its `*`/`?` glob matches. A bare key matches any call to
/// the tool, whatever its argument.
pub fn rule_matches(key: &str, name: &str, arg: Option<&str>, workdir: Option<&str>) -> bool {
    let (tool_pat, scope) = split_rule_key(key);
    if tool_pat != "*" && tool_pat != name {
        return false;
    }
    match scope {
        RuleScope::None => true,
        RuleScope::Arg(pat) => arg.is_some_and(|a| glob_match(pat, a)),
        RuleScope::Workdir(pat) => workdir.is_some_and(|w| glob_match(pat, w)),
    }
}

/// Split a rule key into its tool part and scope: `bash(git *)` ⇒
/// `("bash", Arg("git *"))`, `bash{/tmp/*}` ⇒ `("bash", Workdir("/tmp/*"))`,
/// `bash` ⇒ `("bash", None)`. A key without a matching trailing `)`/`}` is
/// treated as a plain tool name (no pattern).
fn split_rule_key(key: &str) -> (&str, RuleScope<'_>) {
    if let Some(open) = key.find('(') {
        if key.ends_with(')') {
            return (&key[..open], RuleScope::Arg(&key[open + 1..key.len() - 1]));
        }
    }
    if let Some(open) = key.find('{') {
        if key.ends_with('}') {
            return (
                &key[..open],
                RuleScope::Workdir(&key[open + 1..key.len() - 1]),
            );
        }
    }
    (key, RuleScope::None)
}

/// Minimal `*`/`?` wildcard match for argument-scoped permission rules
/// (#173): `*` matches any run of characters (including `/` and the empty
/// string), `?` matches exactly one, everything else is literal. Deliberately
/// separator-agnostic and free of `**`/character-classes — so `bash(git *)`,
/// `edit(src/*)` and `mcp__docs__*` all read naturally and core stays
/// dependency-free (ADR-0006).
fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    // Backtrack point: the last `*` seen and the text index it was matched from.
    let (mut star, mut resume) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            resume = ti;
            pi += 1;
        } else if let Some(s) = star {
            // Mismatch under a prior `*`: let it swallow one more char and retry.
            pi = s + 1;
            resume += 1;
            ti = resume;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// How long an [`InMsg::Approve`] grant lasts (#174). A bare `Approve` is
/// [`Once`][ApprovalScope::Once] — the historical one-shot behavior — so the
/// field defaults to it and older heads that omit it are unaffected. The runtime
/// records the wider scopes in a grant set so an *identical* later call (same
/// tool + argument) skips the
/// prompt: [`Session`][ApprovalScope::Session] for the life of the session (in
/// memory) or [`Always`][ApprovalScope::Always] persisted to the user's managed
/// grants file. A grant only ever upgrades an `Ask` to `Allow`; it never
/// overrides a `Deny` (policy stays a hard floor).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalScope {
    /// Approve just this one call — the next identical call asks again.
    #[default]
    Once,
    /// Approve every identical call for the rest of this session (in-memory).
    Session,
    /// Approve every identical call, now and in future sessions — persisted to
    /// the runtime's managed grants file.
    Always,
}

impl ApprovalScope {
    /// Whether this is the default one-shot scope. Drives `skip_serializing_if`
    /// so a bare `Approve` stays wire-identical to the pre-#174 shape.
    pub fn is_once(&self) -> bool {
        matches!(self, ApprovalScope::Once)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_key_matches_every_call_to_its_tool() {
        assert!(rule_matches("bash", "bash", None, None));
        assert!(rule_matches("bash", "bash", Some("ls"), Some("/tmp")));
        assert!(rule_matches("*", "edit", Some("x"), None));
        assert!(!rule_matches("bash", "edit", None, None));
    }

    #[test]
    fn an_argument_scoped_key_needs_a_matching_argument() {
        assert!(rule_matches(
            "bash(git *)",
            "bash",
            Some("git status"),
            None
        ));
        assert!(!rule_matches("bash(git *)", "bash", Some("ls -la"), None));
        assert!(!rule_matches("bash(git *)", "bash", None, None));
        assert!(rule_matches(
            "edit(src/*)",
            "edit",
            Some("src/a/b.rs"),
            None
        ));
        assert!(!rule_matches(
            "edit(src/*)",
            "edit",
            Some("Cargo.toml"),
            None
        ));
        // A `*(pattern)` key scopes every tool.
        assert!(rule_matches("*(git *)", "edit", Some("git x"), None));
    }

    #[test]
    fn a_workdir_scoped_key_matches_only_the_workdir() {
        assert!(rule_matches(
            "bash{/tmp/*}",
            "bash",
            Some("ls"),
            Some("/tmp/x")
        ));
        assert!(!rule_matches(
            "bash{/tmp/*}",
            "bash",
            Some("ls"),
            Some("/etc")
        ));
        // The command never stands in for a workdir.
        assert!(!rule_matches("bash{/tmp/*}", "bash", Some("/tmp/x"), None));
    }

    #[test]
    fn wildcard_star_matches_across_separators_and_question_matches_one() {
        assert!(glob_match("git *", "git status"));
        // The space before `*` is literal, so a bare `git` (no subcommand) misses.
        assert!(!glob_match("git *", "git"));
        assert!(glob_match("git*", "git")); // trailing `*` may match empty
        assert!(glob_match("src/*", "src/a/b/c.rs"));
        assert!(glob_match("a?c", "abc"));
        assert!(!glob_match("a?c", "ac"));
        assert!(!glob_match("git *", "cargo build"));
        assert!(glob_match("*", "anything at all"));
        assert!(glob_match("exact", "exact"));
        assert!(!glob_match("exact", "exacts"));
    }

    #[test]
    fn split_rule_key_parses_tool_and_pattern() {
        assert_eq!(split_rule_key("bash"), ("bash", RuleScope::None));
        assert_eq!(split_rule_key("*"), ("*", RuleScope::None));
        assert_eq!(
            split_rule_key("bash(git *)"),
            ("bash", RuleScope::Arg("git *"))
        );
        assert_eq!(
            split_rule_key("edit(src/*)"),
            ("edit", RuleScope::Arg("src/*"))
        );
        assert_eq!(
            split_rule_key("bash{/tmp/*}"),
            ("bash", RuleScope::Workdir("/tmp/*"))
        );
        // A malformed key with no closing paren/brace stays a plain name.
        assert_eq!(split_rule_key("bash(oops"), ("bash(oops", RuleScope::None));
        assert_eq!(split_rule_key("bash{oops"), ("bash{oops", RuleScope::None));
    }
}
