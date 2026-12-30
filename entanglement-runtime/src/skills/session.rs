//! Per-session skills for embedders (ADR-0249): a multi-tenant host serves
//! each session its own [`SkillRegistry`] — `list_skills` and `load_skill`
//! read the session's — through one [`SkillResolver`]. Without a resolver
//! every session reads the one live registry, exactly as before.
//!
//! An embedder builds skills in code, with no `SKILL.md` on disk:
//! [`SkillMeta::new`]. Script code goes in a script library (ADR-0271).

use std::sync::{Arc, RwLock};

use entanglement_core::SessionId;

use super::{SkillMeta, SkillRegistry};

/// The embedder seam: session → its skill registry. `None` falls back to the
/// live (global) registry. Under an executor it is the skills part of the
/// default session policy (#1045), asked at a session's first round or read
/// and once after each refresh mark; a
/// [`SessionSkills`] built by hand asks it per call — keep it an in-memory
/// lookup.
pub type SkillResolver = Arc<dyn Fn(&SessionId) -> Option<Arc<SkillRegistry>> + Send + Sync>;

/// Where a session's skills come from: the live registry, overridden per
/// session by an optional resolver — and the engine-wide descriptions the
/// two skill tools are advertised under, when the embedder overrides them.
#[derive(Clone)]
pub struct SessionSkills {
    live: Arc<RwLock<Arc<SkillRegistry>>>,
    resolver: Option<SkillResolver>,
    list_skills_description: Option<String>,
    load_skill_description: Option<String>,
}

impl SessionSkills {
    pub fn new(live: Arc<RwLock<Arc<SkillRegistry>>>) -> Self {
        Self {
            live,
            resolver: None,
            list_skills_description: None,
            load_skill_description: None,
        }
    }

    pub fn with_resolver(mut self, resolver: SkillResolver) -> Self {
        self.resolver = Some(resolver);
        self
    }

    /// The live registry only — for callers with no session.
    pub fn live(&self) -> Arc<SkillRegistry> {
        self.live
            .read()
            .expect("skill registry lock poisoned")
            .clone()
    }

    /// `session`'s registry: the resolver's answer, else the live one.
    pub fn for_session(&self, session: &SessionId) -> Arc<SkillRegistry> {
        self.resolver
            .as_ref()
            .and_then(|resolve| resolve(session))
            .unwrap_or_else(|| self.live())
    }

    pub(crate) fn set_live(&mut self, live: Arc<RwLock<Arc<SkillRegistry>>>) {
        self.live = live;
    }

    /// The `load_skill` the executor serves in place of any registered one
    /// (#998) — only with a resolver. Without one, the registry's own
    /// `load_skill` stays in charge, as it did before #998: it reads the same
    /// live registry `list_skills` lists, so the two already agree.
    /// `script` is whether the executor serves it (#1029).
    pub(crate) fn served_load_skill(&self, script: bool) -> Option<Arc<dyn crate::tools::Tool>> {
        let resolver = self.resolver.clone()?;
        let mut tool =
            super::LoadSkillTool::with_resolver(self.live.clone(), resolver).script(script);
        if let Some(text) = &self.load_skill_description {
            tool = tool.with_description(text.clone());
        }
        Some(Arc::new(tool))
    }

    pub(crate) fn set_list_skills_description(&mut self, text: String) {
        self.list_skills_description = Some(text);
    }

    pub(crate) fn set_load_skill_description(&mut self, text: String) {
        self.load_skill_description = Some(text);
    }

    /// Whether `load_skill`'s description is overridden — it applies only
    /// to the `load_skill` the executor serves.
    pub(crate) fn load_skill_overridden(&self) -> bool {
        self.load_skill_description.is_some()
    }

    /// `list_skills`'s spec under the overridden description, `None`
    /// without an override (the runtime-owned spec stands).
    pub(crate) fn list_skills_spec(&self, script: bool) -> Option<entanglement_core::ToolSpec> {
        let text = self.list_skills_description.as_ref()?;
        let spec = crate::discover::list_skills_spec_for(script);
        Some(entanglement_core::ToolSpec::with_schema(
            spec.name,
            text.clone(),
            spec.schema,
        ))
    }
}

impl Default for SessionSkills {
    fn default() -> Self {
        Self::new(Arc::new(RwLock::new(Arc::new(SkillRegistry::default()))))
    }
}

impl SkillMeta {
    /// A skill defined in code: no directory, no payload files.
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        body: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            root_dir: None,
            body: body.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry(name: &str) -> Arc<SkillRegistry> {
        let mut reg = SkillRegistry::default();
        reg.insert(SkillMeta::new(name, "d", "body"));
        Arc::new(reg)
    }

    #[test]
    fn the_resolver_picks_per_session_and_falls_back_to_live() {
        let live = Arc::new(RwLock::new(registry("global")));
        let tenant_a = registry("a");
        let skills = SessionSkills::new(live).with_resolver(Arc::new(move |s: &SessionId| {
            (s.to_string() == "a:1").then(|| tenant_a.clone())
        }));
        assert!(skills
            .for_session(&SessionId::new("a:1"))
            .get("a")
            .is_some());
        let other = skills.for_session(&SessionId::new("b:1"));
        assert!(other.get("global").is_some() && other.get("a").is_none());
    }

    #[tokio::test]
    async fn the_served_load_skill_reads_the_resolver_only_when_one_is_set() {
        let live = Arc::new(RwLock::new(registry("global")));
        assert!(SessionSkills::new(live.clone())
            .served_load_skill(true)
            .is_none());
        let tenant_a = registry("a");
        let tool = SessionSkills::new(live)
            .with_resolver(Arc::new(move |_: &SessionId| Some(tenant_a.clone())))
            .served_load_skill(true)
            .expect("a resolver serves load_skill");
        let sid = SessionId::new("a:1");
        assert!(tool
            .run_for_session(&sid, "r", r#"{"skill_name":"a"}"#)
            .await
            .is_ok());
        assert!(tool
            .run_for_session(&sid, "r", r#"{"skill_name":"global"}"#)
            .await
            .is_err());
    }
}
