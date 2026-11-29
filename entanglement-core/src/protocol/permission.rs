//! Permission grades, rule-set data and approval scope.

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
/// `edit(src/*)`, `bash{/tmp/*}`; the runtime's `mode::rule_matches` matches
/// one.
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
