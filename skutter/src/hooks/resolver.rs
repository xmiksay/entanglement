//! `pre_tool_use` as a [`PermissionResolver`] wrapper (#964): the library's
//! pluggable grade is the one check every call — a script's nested calls
//! included — passes before it runs, so a veto there needs no hook seam in
//! the executor.

use std::sync::Arc;

use async_trait::async_trait;
use entanglement_runtime::policy::{Grade, PermissionResolver, ResolveCtx};

use super::Hooks;

/// Grades a call `Deny` when a `pre_tool_use` hook vetoes it — carrying the
/// hook's reason, which the model receives as the call's result — else as
/// `inner` does. The executor asks a resolver once per session in a call's
/// ancestor chain; the hooks run once per call, on the calling session's
/// ask, with `ENTANGLEMENT_SESSION_ID` naming that session (#936).
pub struct HookResolver {
    inner: Arc<dyn PermissionResolver>,
    hooks: Arc<Hooks>,
}

impl HookResolver {
    pub fn new(inner: Arc<dyn PermissionResolver>, hooks: Arc<Hooks>) -> Self {
        Self { inner, hooks }
    }
}

#[async_trait]
impl PermissionResolver for HookResolver {
    async fn resolve(&self, ctx: &ResolveCtx<'_>, tool: &str, input: &str) -> Grade {
        if ctx.is_origin() {
            let session = ctx.origin;
            if let Some(reason) = self.hooks.run_pre_tool_use(session, tool, input).await {
                tracing::warn!(%session, %tool, %reason, "pre_tool_use hook denied the call");
                return Grade::deny(reason);
            }
        }
        self.inner.resolve(ctx, tool, input).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::HookSpec;
    use entanglement_core::SessionId;

    struct Fixed(Grade);

    #[async_trait]
    impl PermissionResolver for Fixed {
        async fn resolve(&self, _: &ResolveCtx<'_>, _: &str, _: &str) -> Grade {
            self.0.clone()
        }
    }

    fn resolver(command: &str, tools: &[&str], inner: Grade) -> HookResolver {
        let hooks = Hooks {
            pre_tool_use: vec![HookSpec {
                command: command.into(),
                tools: tools.iter().map(|t| t.to_string()).collect(),
                timeout_secs: 30,
            }],
            ..Default::default()
        };
        HookResolver::new(Arc::new(Fixed(inner)), Arc::new(hooks))
    }

    #[tokio::test]
    async fn a_veto_denies_with_the_hooks_reason_whatever_the_inner_grade() {
        let r = resolver("echo no-rm >&2; exit 1", &[], Grade::Allow);
        let s = SessionId::new("s");
        let reason = |g: Grade| match g {
            Grade::Deny(Some(reason)) => reason,
            other => panic!("expected a reasoned deny, got {other:?}"),
        };
        let plain = reason(r.resolve(&ResolveCtx::new(&s), "bash", "{}").await);
        assert!(
            plain.starts_with("tool `bash` blocked by pre_tool_use hook"),
            "{plain}"
        );
        assert!(plain.contains("no-rm"), "{plain}");
        let caps = ResolveCtx {
            capabilities: Some(&[]),
            ..ResolveCtx::new(&s)
        };
        assert_eq!(reason(r.resolve(&caps, "bash", "{}").await), plain);
    }

    #[tokio::test]
    async fn a_cleared_or_unmatched_hook_keeps_the_inner_grade() {
        let s = SessionId::new("s");
        let ctx = ResolveCtx::new(&s);
        let cleared = resolver("exit 0", &[], Grade::Ask(None));
        assert_eq!(cleared.resolve(&ctx, "bash", "{}").await, Grade::Ask(None));
        let scoped = resolver("exit 1", &["edit"], Grade::Allow);
        assert_eq!(scoped.resolve(&ctx, "bash", "{}").await, Grade::Allow);
        assert!(matches!(
            scoped.resolve(&ctx, "edit", "{}").await,
            Grade::Deny(Some(_))
        ));
    }

    /// #936: an ancestor's ask runs no hook — the call's own ask already did.
    #[tokio::test]
    async fn the_hooks_run_only_on_the_calling_sessions_ask() {
        let r = resolver("exit 1", &[], Grade::Ask(None));
        let (child, parent) = (SessionId::new("child"), SessionId::new("parent"));
        let ancestor = ResolveCtx {
            session: &parent,
            origin: &child,
            capabilities: None,
            tools: None,
        };
        assert_eq!(r.resolve(&ancestor, "bash", "{}").await, Grade::Ask(None));
        let own = ResolveCtx::new(&child);
        assert!(matches!(
            r.resolve(&own, "bash", "{}").await,
            Grade::Deny(Some(_))
        ));
    }
}
