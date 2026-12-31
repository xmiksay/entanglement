//! The executor loop's side of [`SessionPolicies`]: the fold of lifecycle
//! events, the start resolution and a resume's replayed hints.

use std::sync::PoisonError;

use entanglement_core::session::log_root;
use entanglement_core::{AgentState, InMsg, OutEvent, SessionId};

use super::{lock, Entry, ResumeHint, SessionPolicies, HINT_TTL};
use crate::session_policy::PolicyContext;

impl SessionPolicies {
    /// Remember what a `Resume`'s replayed records say about `session`: its
    /// last `PolicyChanged` fingerprint and its last model binding. A `copy`
    /// (`Holly::resume_copy`) replays the log root's as its own (#1025); a
    /// log with no root never gets here unless empty (#1027).
    pub(crate) fn learn_resume(
        &self,
        session: &SessionId,
        records: &[(Option<InMsg>, OutEvent)],
        copy: bool,
    ) {
        let subject = match copy {
            true => log_root(records),
            false => Some(session),
        };
        let ours = |s: &SessionId| subject == Some(s);
        let mut hint = ResumeHint {
            fingerprint: None,
            provider_model: None,
            learned: std::time::Instant::now(),
        };
        for (_, ev) in records.iter().rev() {
            match ev {
                OutEvent::PolicyChanged {
                    session: s,
                    fingerprint,
                    ..
                } if ours(s) && hint.fingerprint.is_none() => {
                    hint.fingerprint = Some(fingerprint.clone());
                }
                OutEvent::ModelChanged {
                    session: s,
                    provider,
                    model,
                    ..
                } if ours(s) && hint.provider_model.is_none() => {
                    hint.provider_model = Some((provider.clone(), model.clone()));
                }
                _ => {}
            }
        }
        let mut hints = lock(&self.inner.resumed);
        hints.retain(|_, h| h.learned.elapsed() < HINT_TTL);
        hints.insert(session.clone(), hint);
    }

    /// The executor loop's fold: create the entry at `SessionStarted`;
    /// resolve a new or stale one when a round starts (`Status::Thinking`) —
    /// after the `ModelChanged` a pin or a spawn's model sends right after
    /// the start, so the first resolution sees the real binding; keep the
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
                    .is_some_and(|e| e.snapshot.is_none() || e.marked != e.resolved);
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
                lock(&self.inner.resumed).remove(session);
            }
            _ => {}
        }
    }

    /// A session's start: its entry, unresolved, with the start's context —
    /// no resolver call here. A start already folded is kept (a re-emitted
    /// start never asks twice); a provisional entry takes the start's
    /// context and is marked again, so a resolution in flight under the
    /// provisional one cannot land. A resumed session's first answer is
    /// compared with the last fingerprint its log recorded.
    fn start(
        &self,
        session: &SessionId,
        parent: Option<SessionId>,
        agent: &str,
        model: Option<String>,
    ) {
        // Taken on every path, so a hint never outlives its start.
        let hint = lock(&self.inner.resumed)
            .remove(session)
            .filter(|h| h.learned.elapsed() < HINT_TTL);
        let Some(bound) = self.inner.bound.get() else {
            return;
        };
        if !bound.holly.is_live(session) {
            return;
        }
        let (baseline, resumed_binding) = match hint {
            Some(h) => (h.fingerprint, h.provider_model),
            None => (None, None),
        };
        let pin = bound
            .agents
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(agent)
            .and_then(|a| a.provider.clone());
        let (provider, model) = match resumed_binding {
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
        let mut entries = self.entries();
        match entries.get_mut(session) {
            Some(e) if !e.provisional => {}
            Some(e) => {
                e.ctx = ctx;
                e.provisional = false;
                e.snapshot = None;
                e.baseline = baseline;
                e.marked += 1;
            }
            None => {
                entries.insert(session.clone(), Entry::unresolved(ctx, baseline, false));
            }
        }
    }

    fn note(&self, session: &SessionId, update: impl FnOnce(&mut PolicyContext)) {
        if let Some(entry) = self.entries().get_mut(session) {
            update(&mut entry.ctx);
        }
    }
}
