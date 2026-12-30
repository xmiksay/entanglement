//! Agent narrowing (#936): an agent's `disallowed_tools` deny the calls they
//! match on top of whatever the resolver grades — the mode is the base tool
//! posture, the agent only ever narrows it. The executor wraps every
//! resolver, the default one and an embedder's own, in [`AgentNarrowing`],
//! so the guarantee holds whoever grades; asked once per session of a call's
//! ancestor chain, an ancestor agent's list binds every sub-agent below it.
//!
//! A session's agent comes from the executor's lifecycle fold, else — for a
//! sub-agent whose `SessionStarted`/`AgentChanged` the lossy broadcast
//! dropped — from the agent it was spawned or resumed under
//! ([`AgentRegistry::agent_of`]). A session found in neither (a root this
//! process never saw start or call a tool) narrows nothing: unlike the mode
//! there is no strictest agent to fail closed to. A live root is always
//! known, since its own `ToolExec` self-heals the fold before any of its
//! calls, a spawn included.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use async_trait::async_trait;
use entanglement_core::{Agent, AgentCatalog, Permission, SessionId};

use super::{with_registry, Grade, PermissionResolver, ResolveCtx};
use crate::agent_registry::AgentRegistry;
use crate::capability::capability_of;
use crate::mode::{rules, Rules};
use crate::permission::{permission_scope, permission_workdir};
use crate::permission_path::grading_arg;
use crate::tools::SharedRegistry;

pub(crate) struct AgentNarrowing {
    inner: Arc<dyn PermissionResolver>,
    /// Each session's agent, as the executor folds it.
    active: Arc<Mutex<HashMap<SessionId, Agent>>>,
    /// The fallback for a sub-agent missing from `active`: the agent it was
    /// spawned under, resolved through `catalog`.
    spawned: AgentRegistry,
    catalog: Arc<RwLock<AgentCatalog>>,
    registry: SharedRegistry,
    root: Option<PathBuf>,
}

/// Where [`AgentNarrowing`] learns each session's agent.
pub(crate) struct AgentSources {
    pub(crate) active: Arc<Mutex<HashMap<SessionId, Agent>>>,
    pub(crate) spawned: AgentRegistry,
    pub(crate) catalog: Arc<RwLock<AgentCatalog>>,
}

impl AgentNarrowing {
    pub(crate) fn new(
        inner: Arc<dyn PermissionResolver>,
        agents: AgentSources,
        registry: SharedRegistry,
        root: Option<PathBuf>,
    ) -> Self {
        let AgentSources {
            active,
            spawned,
            catalog,
        } = agents;
        Self {
            inner,
            active,
            spawned,
            catalog,
            registry,
            root,
        }
    }

    /// `session`'s agent name and `disallowed_tools`, `None` when it has
    /// none to apply.
    fn disallowed_of(&self, session: &SessionId) -> Option<(String, Vec<String>)> {
        let folded = {
            let active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
            active
                .get(session)
                .map(|a| (a.name.clone(), a.disallowed_tools.clone()))
        };
        let (name, keys) = match folded {
            Some(found) => found,
            None => {
                let name = self.spawned.agent_of(session)?;
                let catalog = self.catalog.read().unwrap_or_else(PoisonError::into_inner);
                let keys = catalog.get(&name)?.disallowed_tools.clone();
                (name, keys)
            }
        };
        (!keys.is_empty()).then_some((name, keys))
    }

    /// The name of `ctx.session`'s agent when its `disallowed_tools` deny
    /// this call, graded like a mode rule (classes, scopes, compound
    /// commands per segment).
    fn disallowed_by(&self, ctx: &ResolveCtx<'_>, tool: &str, input: &str) -> Option<String> {
        let (name, keys) = self.disallowed_of(ctx.session)?;
        let rules = Rules::from_lists(&keys, &[], &[]);
        // The call's own registry snapshot, as the mode grades it: a tool
        // only it holds (a run's embedder binding) is narrowed too.
        let (caps, arg, kind, workdir) = with_registry(ctx, &self.registry, |registry| {
            (
                ctx.capabilities
                    .or_else(|| capability_of(tool, registry))
                    .unwrap_or(&[]),
                grading_arg(registry, tool, input, self.root.as_deref()),
                permission_scope(registry, tool).arg,
                permission_workdir(registry, tool, input),
            )
        });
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
        narrowing_from(inner, active, AgentRegistry::default(), AgentCatalog::new())
    }

    fn narrowing_from(
        inner: Grade,
        active: HashMap<SessionId, Agent>,
        spawned: AgentRegistry,
        catalog: AgentCatalog,
    ) -> AgentNarrowing {
        AgentNarrowing::new(
            Arc::new(Fixed(inner)),
            AgentSources {
                active: Arc::new(Mutex::new(active)),
                spawned,
                catalog: Arc::new(RwLock::new(catalog)),
            },
            crate::test_tools::stub_tools().shared(),
            None,
        )
    }

    /// #936 review: a sub-agent ancestor whose `SessionStarted` the lossy
    /// broadcast dropped (absent from the fold) still binds its sub-agents,
    /// through the agent it was spawned under; an unknown root narrows
    /// nothing.
    #[tokio::test]
    async fn an_unfolded_ancestor_narrows_through_its_spawn_record() {
        let (root, parent) = (SessionId::new("root"), SessionId::new("parent"));
        let spawned = AgentRegistry::default();
        let _ = spawned.register(parent.clone(), root.clone(), "reviewer".into());
        let mut catalog = AgentCatalog::new();
        catalog.insert(agent("reviewer", &["sh(rm *)"]));
        let r = narrowing_from(Grade::Allow, HashMap::new(), spawned, catalog);
        let child = SessionId::new("child");
        // The parent graded as the child's ancestor.
        let ctx = ResolveCtx {
            origin: &child,
            ..ResolveCtx::new(&parent)
        };
        let denied = r.resolve(&ctx, "sh", r#"{"command":"rm x"}"#).await;
        assert!(
            matches!(&denied, Grade::Deny(Some(why)) if why.contains("agent `reviewer`")),
            "{denied:?}"
        );
        let root_ctx = ResolveCtx::new(&root);
        let unseen_root = r.resolve(&root_ctx, "sh", r#"{"command":"rm x"}"#).await;
        assert_eq!(unseen_root, Grade::Allow);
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
