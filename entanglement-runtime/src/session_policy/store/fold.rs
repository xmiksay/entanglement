//! The executor loop's side of [`SessionPolicies`]: the fold of lifecycle
//! events, the start resolution and a resume's replayed hints.

use std::sync::PoisonError;

use entanglement_core::{AgentState, InMsg, OutEvent, SessionId};

use super::{emit, lock, Entry, PolicySnapshot, ResumeHint, SessionPolicies};
use crate::session_policy::PolicyContext;

impl SessionPolicies {
    /// Remember what a `Resume`'s replayed records say about `session`: its
    /// last `PolicyChanged` fingerprint and its last model binding.
    pub(crate) fn learn_resume(&self, session: &SessionId, records: &[(Option<InMsg>, OutEvent)]) {
        let mut hint = ResumeHint::default();
        for (_, ev) in records.iter().rev() {
            match ev {
                OutEvent::PolicyChanged {
                    session: s,
                    fingerprint,
                    ..
                } if s == session && hint.fingerprint.is_none() => {
                    hint.fingerprint = Some(fingerprint.clone());
                }
                OutEvent::ModelChanged {
                    session: s,
                    provider,
                    model,
                    ..
                } if s == session && hint.provider_model.is_none() => {
                    hint.provider_model = Some((provider.clone(), model.clone()));
                }
                _ => {}
            }
        }
        lock(&self.inner.resumed).insert(session.clone(), hint);
    }

    /// The executor loop's fold: resolve at `SessionStarted`; re-resolve a
    /// stale snapshot when a round starts (`Status::Thinking`); keep the
    /// context current on `AgentChanged`/`ModelChanged`/`ParentChanged`
    /// (never a re-resolve by itself); drop the snapshot when the session
    /// ends or hibernates.
    pub(crate) fn fold(&self, event: &OutEvent) {
        match event {
            OutEvent::SessionStarted {
                session,
                parent,
                agent,
                model,
                ..
            } => self.start(session, parent.clone(), agent, model.clone()),
            OutEvent::Status {
                session,
                state: AgentState::Thinking,
            } => {
                let stale = self
                    .entries()
                    .get(session)
                    .is_some_and(|e| e.marked != e.resolved);
                if stale {
                    self.snapshot(session);
                }
            }
            OutEvent::AgentChanged { session, agent } => {
                self.note(session, |ctx| ctx.agent = agent.clone())
            }
            OutEvent::ModelChanged {
                session,
                provider,
                model,
                ..
            } => self.note(session, |ctx| {
                ctx.provider = Some(provider.clone());
                ctx.model = Some(model.clone());
            }),
            OutEvent::ParentChanged { session, parent } => {
                self.note(session, |ctx| ctx.parent = Some(parent.clone()))
            }
            OutEvent::SessionEnded { session, .. }
            | OutEvent::SessionHibernated { session, .. } => {
                self.entries().remove(session);
            }
            _ => {}
        }
    }

    /// The one resolution point. A snapshot already resolved at a start is
    /// kept (a re-emitted start never asks twice); a provisional one is
    /// replaced. A resumed session whose fingerprint differs from the last
    /// one its log recorded reports the change.
    fn start(
        &self,
        session: &SessionId,
        parent: Option<SessionId>,
        agent: &str,
        model: Option<String>,
    ) {
        let Some(bound) = self.inner.bound.get() else {
            return;
        };
        if !bound.holly.is_live(session)
            || self.entries().get(session).is_some_and(|e| !e.provisional)
        {
            return;
        }
        let hint = lock(&self.inner.resumed)
            .remove(session)
            .unwrap_or_default();
        let pin = bound
            .agents
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(agent)
            .and_then(|a| a.provider.clone());
        let (provider, model) = match hint.provider_model {
            Some((p, m)) => (Some(p), Some(m)),
            None => (
                pin.or_else(|| bound.default_provider.clone()),
                model.or_else(|| bound.default_model.clone()),
            ),
        };
        let ctx = PolicyContext {
            session: session.clone(),
            parent,
            agent: agent.to_string(),
            provider,
            model,
        };
        let snapshot = PolicySnapshot::new((bound.resolver)(&ctx), bound.key.clone());
        let mut entries = self.entries();
        if entries.get(session).is_some_and(|e| !e.provisional) {
            return;
        }
        let changed = hint
            .fingerprint
            .as_deref()
            .is_some_and(|last| last != snapshot.fingerprint());
        if changed && bound.holly.is_live(session) {
            emit(bound, session, &snapshot);
        }
        entries.insert(session.clone(), Entry::new(ctx, snapshot, false));
    }

    fn note(&self, session: &SessionId, update: impl FnOnce(&mut PolicyContext)) {
        if let Some(entry) = self.entries().get_mut(session) {
            update(&mut entry.ctx);
        }
    }
}
