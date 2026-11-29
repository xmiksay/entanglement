//! [`WirePolicy`]: which [`InMsg`] variants [`Holly::send_from_wire`][super::Holly::send_from_wire]
//! admits (#937).

use crate::protocol::InMsg;

use super::ConfigError;

/// The trusted-only kinds an embedder may admit off the wire with
/// [`WirePolicy::allow`]: every variant [`InMsg::wire_allowed`] refuses except
/// `resume`, which is internal (`#[serde(skip)]`) and never arrives on a wire.
/// A new trusted-only variant stays unadmittable until it is added here.
const OPT_IN: &[&str] = &[
    "tool_result",
    "spawn",
    "hibernate_session",
    "mcp_add",
    "mcp_remove",
    "mcp_auth",
    "set_mode",
    "revert_files",
    "fork_session",
    "set_workdir",
];

/// Which [`InMsg`] variants [`Holly::send_from_wire`][super::Holly::send_from_wire]
/// admits, per variant. The default is the built-in allowlist
/// ([`InMsg::wire_allowed`]); an embedder whose own head authenticates and
/// gates a trusted-only frame admits it by its wire `kind` tag — e.g. a web
/// app that checks the user may switch to the requested mode admits
/// `set_mode`:
///
/// ```
/// use entanglement_core::{EngineConfig, WirePolicy};
///
/// let cfg = EngineConfig {
///     wire_policy: WirePolicy::default().allow("set_mode")?,
///     ..EngineConfig::default()
/// };
/// # Ok::<(), entanglement_core::ConfigError>(())
/// ```
///
/// Admitting a kind moves that frame's check into the embedder's head: core
/// then routes it from the wire exactly as from [`Holly::send`][super::Holly::send].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WirePolicy {
    admitted: Vec<&'static str>,
}

impl WirePolicy {
    /// Also admit the trusted-only variant whose wire `kind` tag is `kind`
    /// (`"set_mode"`, `"revert_files"`, …). Fails with
    /// [`ConfigError::NotWireAdmittable`] for a name that is not a trusted-only
    /// kind — an unknown or misspelt one, a kind the default already admits,
    /// or `resume` — so a typo never silently leaves the frame refused.
    pub fn allow(mut self, kind: &str) -> Result<Self, ConfigError> {
        let Some(kind) = OPT_IN.iter().copied().find(|k| *k == kind) else {
            return Err(ConfigError::NotWireAdmittable(kind.to_string()));
        };
        if !self.admitted.contains(&kind) {
            self.admitted.push(kind);
        }
        Ok(self)
    }

    /// Whether `msg` may arrive from an untrusted wire head under this policy.
    pub fn admits(&self, msg: &InMsg) -> bool {
        msg.wire_allowed() || self.admitted.contains(&msg.variant_name())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::protocol::{McpAuthAction, McpServerSpec, SessionId};

    /// Every variant the default refuses, except the internal `Resume`.
    fn trusted_only(s: &SessionId) -> Vec<InMsg> {
        vec![
            InMsg::tool_result(s.clone(), "r1", "x"),
            InMsg::Spawn {
                session: s.clone(),
                parent: None,
                predecessor: None,
                agent: "general".into(),
                prompt: "go".into(),
                user: None,
                model: None,
                mode: None,
                workdir: None,
            },
            InMsg::HibernateSession { session: s.clone() },
            InMsg::McpAdd {
                name: "srv".into(),
                config: McpServerSpec {
                    command: Some("srv".into()),
                    args: vec![],
                    env: HashMap::new(),
                    url: None,
                    headers: HashMap::new(),
                    disabled: false,
                },
            },
            InMsg::McpRemove { name: "srv".into() },
            InMsg::McpAuth {
                name: "srv".into(),
                action: McpAuthAction::Check,
            },
            InMsg::SetMode {
                session: s.clone(),
                mode: "auto".into(),
            },
            InMsg::RevertFiles {
                session: s.clone(),
                to_turn: None,
            },
            InMsg::ForkSession {
                session: s.clone(),
                at_turn: None,
            },
            InMsg::SetWorkdir {
                session: s.clone(),
                dir: "sub".into(),
                approve: None,
            },
        ]
    }

    #[test]
    fn the_default_policy_is_the_built_in_allowlist() {
        let s = SessionId::new("s1");
        let policy = WirePolicy::default();
        for msg in trusted_only(&s) {
            assert!(!policy.admits(&msg), "`{}` admitted", msg.variant_name());
        }
        assert!(policy.admits(&InMsg::prompt(s, "hi")));
    }

    #[test]
    fn each_trusted_only_kind_can_be_admitted_on_its_own() {
        let s = SessionId::new("s1");
        let all = trusted_only(&s);
        assert_eq!(all.len(), OPT_IN.len(), "OPT_IN and this list drifted");
        for msg in &all {
            let policy = WirePolicy::default()
                .allow(msg.variant_name())
                .expect("a trusted-only kind is admittable");
            for other in &all {
                assert_eq!(
                    policy.admits(other),
                    other.variant_name() == msg.variant_name(),
                    "allowing `{}` must admit only it, not `{}`",
                    msg.variant_name(),
                    other.variant_name()
                );
            }
        }
    }

    #[test]
    fn resume_unknown_and_default_kinds_are_refused() {
        for kind in ["resume", "setmode", "prompt", ""] {
            assert_eq!(
                WirePolicy::default().allow(kind),
                Err(ConfigError::NotWireAdmittable(kind.to_string()))
            );
        }
        let s = SessionId::new("s1");
        let resume = InMsg::Resume {
            session: s,
            records: Vec::new(),
        };
        let mut policy = WirePolicy::default();
        for kind in OPT_IN {
            policy = policy.allow(kind).expect("opt-in kind");
        }
        assert!(!policy.admits(&resume), "Resume is never wire-admitted");
    }

    #[test]
    fn allowing_a_kind_twice_is_idempotent() {
        let once = WirePolicy::default().allow("set_mode").unwrap();
        let twice = once.clone().allow("set_mode").unwrap();
        assert_eq!(once, twice);
    }
}
