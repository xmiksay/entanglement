//! Agent narrowing (#936): an agent's `disallowed_tools` deny the calls they
//! match on top of whatever the resolver grades — the mode is the base tool
//! posture, the agent only ever narrows it. The executor wraps every
//! resolver, the default one and an embedder's own, in [`AgentNarrowing`],
//! so the guarantee holds whoever grades; asked once per session of a call's
//! ancestor chain, an ancestor agent's list binds every sub-agent below it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use entanglement_core::{Agent, Permission, SessionId};

use super::{Grade, PermissionResolver, ResolveCtx};
use crate::capability::capability_of;
use crate::mode::{rules, Rules};
use crate::permission::{permission_scope, permission_workdir};
use crate::permission_path::grading_arg;
use crate::tools::SharedRegistry;

pub(crate) struct AgentNarrowing {
    inner: Arc<dyn PermissionResolver>,
    /// Each session's agent, as the executor folds it.
    active: Arc<Mutex<HashMap<SessionId, Agent>>>,
    registry: SharedRegistry,
    root: Option<PathBuf>,
}

impl AgentNarrowing {
    pub(crate) fn new(
        inner: Arc<dyn PermissionResolver>,
        active: Arc<Mutex<HashMap<SessionId, Agent>>>,
        registry: SharedRegistry,
        root: Option<PathBuf>,
    ) -> Self {
        Self {
            inner,
            active,
            registry,
            root,
        }
    }

    /// The name of `ctx.session`'s agent when its `disallowed_tools` deny
    /// this call, graded like a mode rule (classes, scopes, compound
    /// commands per segment).
    fn disallowed_by(&self, ctx: &ResolveCtx<'_>, tool: &str, input: &str) -> Option<String> {
        let (name, rules) = {
            let active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
            let agent = active.get(ctx.session)?;
            if agent.disallowed_tools.is_empty() {
                return None;
            }
            let rules = Rules::from_lists(&agent.disallowed_tools, &[], &[]);
            (agent.name.clone(), rules)
        };
        let registry = self.registry.read().unwrap_or_else(PoisonError::into_inner);
        let caps = match ctx.capabilities {
            Some(caps) => caps,
            None => capability_of(tool, &registry).unwrap_or(&[]),
        };
        let arg = grading_arg(&registry, tool, input, self.root.as_deref());
        let kind = permission_scope(&registry, tool).arg;
        let workdir = permission_workdir(&registry, tool, input);
        let grade = rules::resolve(
            &rules,
            Permission::Allow,
            tool,
            caps,
            arg.as_deref(),
            kind,
            workdir.as_deref(),
        );
        (grade == Permission::Deny).then_some(name)
    }
}

#[async_trait]
impl PermissionResolver for AgentNarrowing {
    async fn resolve(&self, ctx: &ResolveCtx<'_>, tool: &str, input: &str) -> Grade {
        let grade = self.inner.resolve(ctx, tool, input).await;
        if matches!(grade, Grade::Deny(_)) {
            return grade;
        }
        match self.disallowed_by(ctx, tool, input) {
            Some(agent) => Grade::deny(format!(
                "tool `{tool}` is disallowed for agent `{agent}` (its `disallowed_tools`)"
            )),
            None => grade,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::Capability;

    struct Fixed(Grade);

    #[async_trait]
    impl PermissionResolver for Fixed {
        async fn resolve(&self, _: &ResolveCtx<'_>, _: &str, _: &str) -> Grade {
            self.0.clone()
        }
    }

    fn agent(name: &str, disallowed: &[&str]) -> Agent {
        Agent {
            name: name.into(),
            description: String::new(),
            system_prompt: String::new(),
            model: None,
            provider: None,
            default_mode: None,
            disallowed_tools: disallowed.iter().map(|k| k.to_string()).collect(),
        }
    }

    fn narrowing(inner: Grade, agents: &[(&SessionId, Agent)]) -> AgentNarrowing {
        let active = agents
            .iter()
            .map(|(s, a)| ((*s).clone(), a.clone()))
            .collect();
        AgentNarrowing::new(
            Arc::new(Fixed(inner)),
            Arc::new(Mutex::new(active)),
            crate::test_tools::stub_tools().shared(),
            None,
        )
    }

    #[tokio::test]
    async fn a_disallowed_rule_denies_with_the_agents_name_whatever_the_mode_allows() {
        let s = SessionId::new("s");
        let r = narrowing(Grade::Allow, &[(&s, agent("reviewer", &["sh(rm *)"]))]);
        let ctx = ResolveCtx::new(&s);
        let denied = r.resolve(&ctx, "sh", r#"{"command":"rm -r x"}"#).await;
        let Grade::Deny(Some(why)) = denied else {
            panic!("expected a reasoned deny, got {denied:?}");
        };
        assert!(why.contains("agent `reviewer`"), "{why}");
        // Every segment of a compound command is checked.
        let compound = r.resolve(&ctx, "sh", r#"{"command":"ls && rm x"}"#).await;
        assert!(matches!(compound, Grade::Deny(Some(_))), "{compound:?}");
        assert_eq!(
            r.resolve(&ctx, "sh", r#"{"command":"ls"}"#).await,
            Grade::Allow
        );
    }

    /// An agent never widens: an unmatched call keeps the mode's grade, and
    /// a mode deny keeps its own reason.
    #[tokio::test]
    async fn an_agent_only_narrows() {
        let s = SessionId::new("s");
        let ask = narrowing(Grade::Ask(None), &[(&s, agent("a", &["other"]))]);
        let ctx = ResolveCtx::new(&s);
        assert_eq!(ask.resolve(&ctx, "sh", "{}").await, Grade::Ask(None));
        let deny = narrowing(Grade::Deny(None), &[(&s, agent("a", &["sh"]))]);
        assert_eq!(deny.resolve(&ctx, "sh", "{}").await, Grade::Deny(None));
    }

    /// A class key narrows by capability, the per-call capabilities
    /// (ADR-0249) included; an unknown session narrows nothing.
    #[tokio::test]
    async fn a_class_key_matches_the_calls_capabilities() {
        let s = SessionId::new("s");
        let r = narrowing(Grade::Allow, &[(&s, agent("a", &["write"]))]);
        let as_write = ResolveCtx {
            capabilities: Some(&[Capability::Write]),
            ..ResolveCtx::new(&s)
        };
        assert!(matches!(
            r.resolve(&as_write, "invoke", "{}").await,
            Grade::Deny(Some(_))
        ));
        assert_eq!(
            r.resolve(&ResolveCtx::new(&s), "invoke", "{}").await,
            Grade::Allow
        );
        let stranger = SessionId::new("x");
        assert_eq!(
            r.resolve(&ResolveCtx::new(&stranger), "sh", "{}").await,
            Grade::Allow
        );
    }
}
