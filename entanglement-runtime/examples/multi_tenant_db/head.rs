//! The head's side of the engine: what it lets in from a user's socket, what
//! it relays back to them, and how it parks the engine at shutdown.

use std::fmt::Display;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context};
use entanglement_core::{ApprovalScope, Holly, InMsg, OutEvent, SessionId, UserId};
use tokio::sync::broadcast::{error::RecvError, Receiver};

use super::db::{tenant_of, Db};
use super::grants::Grants;

pub const WAIT: Duration = Duration::from_secs(10);

/// An authenticated user of the head — the principal every frame from their
/// socket is checked against. The tenant alone is not enough: grants
/// (`Always` rows per `{tenant}:{user}`) and MCP scopes are per user, so a
/// colleague of the same tenant answering a card or prompting the session
/// would act under the owner's approvals and credentials.
#[derive(Clone, Copy)]
pub struct Caller<'a> {
    pub tenant: &'a str,
    pub user: &'a str,
}

impl Caller<'_> {
    /// `{tenant}:{user}` — the key of their grants and MCP scope.
    pub fn principal(&self) -> String {
        format!("{}:{}", self.tenant, self.user)
    }
}

/// Relay one frame from `caller` — the one door a user's frames enter by.
/// `send_from_wire` enforces the engine's `WirePolicy` (which frame *kinds*
/// a wire may send); which *sessions* this user may address is the head's
/// to check, before the frame reaches the engine
/// (`docs/embedding/persistence.md`: a frame naming someone else's evicted
/// id would otherwise resume it). That covers every kind, not only the
/// trusted-only ones this policy admits (`hibernate_session`): a `Prompt`
/// or an `Approve` on another user's session is as much a breach.
pub async fn relay(holly: &Holly, db: &Db, caller: Caller<'_>, msg: InMsg) -> anyhow::Result<()> {
    // A frame naming no session is not one a user of this head sends:
    // refuse rather than guess whose it is.
    let session = msg
        .session()
        .with_context(|| format!("refused `{}`: it names no session", msg.variant_name()))?;
    let refuse = || {
        format!(
            "refused `{}` from {}: {session} is not theirs",
            msg.variant_name(),
            caller.principal()
        )
    };
    // A real head closes a logged-out user's socket; this one has none.
    ensure!(!db.is_logged_out(&caller.principal()), refuse());
    ensure!(tenant_of(session) == Some(caller.tenant), refuse());
    let owner = owner_of(holly, db, session);
    ensure!(owner.is_some_and(|owner| owner.0 == caller.user), refuse());
    holly
        .send_from_wire(msg)
        .await
        .context("the engine refused the frame")
}

/// The user who owns `session`: a live one's from the engine's directory (a
/// sub-agent inherits its root's user), an evicted one's from its persisted
/// `SessionStarted` row. `None` — refused — for an id nobody owns.
fn owner_of(holly: &Holly, db: &Db, session: &SessionId) -> Option<UserId> {
    match holly.session_info(session) {
        Some(info) => info.user,
        None => db.owner_of(session),
    }
}

/// A root conversation the head creates itself, for an authenticated user.
/// The user rides the `Spawn`: every sub-agent inherits it and a resume
/// restores it, so `Holly::session_info` is the session→user map.
pub fn start_root(session: &SessionId, user: &str, prompt: &str) -> InMsg {
    InMsg::Spawn {
        session: session.clone(),
        parent: None,
        predecessor: None,
        agent: "general".into(),
        prompt: prompt.into(),
        user: Some(UserId::new(user)),
        model: None,
        mode: None,
        workdir: None,
    }
}

/// What one turn of `session` showed its owner, up to its `Done` or to an
/// approval card it parked on.
pub struct Turn {
    pub text: String,
    /// The `Done`'s seq; 0 when the turn stopped on a card.
    pub seq: u64,
    /// A sub-agent it started, if any.
    pub child: Option<SessionId>,
    /// The `request_id` of the card it parked on, if it did.
    pub card: Option<String>,
    /// Sessions of the same tenant that hibernated meanwhile.
    pub hibernated: Vec<SessionId>,
}

/// Follow `session`'s own events until its `Done` or its approval card. This
/// example watches one session at a time; a real head forwards **every**
/// event to the sockets of the session's owning user, so a sub-agent's text
/// and cards reach the user who must answer them too. Keep your own
/// session → user map, filled from each `SessionStarted.user` (a child
/// without one takes its parent's): `Holly::session_info` is `None` for a
/// session's trailing events such as `SessionEnded`, and routing by tenant
/// prefix alone would cross users of one tenant.
pub async fn next_stop(
    events: &mut Receiver<OutEvent>,
    session: &SessionId,
) -> anyhow::Result<Turn> {
    let mut turn = Turn {
        text: String::new(),
        seq: 0,
        child: None,
        card: None,
        hibernated: Vec::new(),
    };
    loop {
        match recv(events, session).await? {
            OutEvent::SessionStarted {
                session: started,
                parent: Some(parent),
                ..
            } if &parent == session => turn.child = Some(started),
            OutEvent::SessionHibernated { session: s, .. }
                if tenant_of(&s).is_some() && tenant_of(&s) == tenant_of(session) =>
            {
                turn.hibernated.push(s)
            }
            OutEvent::TextDelta {
                session: s, text, ..
            } if &s == session => turn.text += &text,
            OutEvent::ToolRequest {
                session: s,
                request_id,
                ..
            } if &s == session => {
                turn.card = Some(request_id);
                return Ok(turn);
            }
            OutEvent::Error {
                session: s,
                message,
                ..
            } if &s == session => anyhow::bail!("{session}: {message}"),
            OutEvent::Done { session: s, seq } if &s == session => {
                turn.seq = seq;
                return Ok(turn);
            }
            _ => {}
        }
    }
}

/// What the steps share: the engine handle, one subscription standing in
/// for the users' sockets, and the DB.
pub struct Site {
    pub holly: Holly,
    pub events: Receiver<OutEvent>,
    pub db: Arc<Db>,
    pub grants: Arc<Grants>,
}

impl Site {
    /// A new root conversation of `caller`, run to its first stop.
    pub async fn start(
        &mut self,
        caller: Caller<'_>,
        prompt: &str,
    ) -> anyhow::Result<(SessionId, Turn)> {
        let session = SessionId::new(format!("{}:{}", caller.tenant, SessionId::new_uuid()));
        self.holly
            .send(start_root(&session, caller.user, prompt))
            .await?;
        self.holly.await_live(&session, WAIT).await?;
        let turn = next_stop(&mut self.events, &session).await?;
        println!("[{session}] {}", brief(&turn.text));
        Ok((session, turn))
    }

    /// [`relay`] a frame from `caller`.
    pub async fn relay(&self, caller: Caller<'_>, msg: InMsg) -> anyhow::Result<()> {
        relay(&self.holly, &self.db, caller, msg).await
    }

    /// `caller` prompts `session`, run to its next stop.
    pub async fn prompt(
        &mut self,
        caller: Caller<'_>,
        session: &SessionId,
        text: &str,
    ) -> anyhow::Result<Turn> {
        self.relay(caller, InMsg::prompt(session.clone(), text))
            .await?;
        let turn = next_stop(&mut self.events, session).await?;
        println!("[{session}] {}", brief(&turn.text));
        Ok(turn)
    }

    /// `caller` answers `session`'s card, run to its `Done`.
    pub async fn approve(
        &mut self,
        caller: Caller<'_>,
        session: &SessionId,
        turn: &Turn,
        scope: ApprovalScope,
    ) -> anyhow::Result<Turn> {
        let request_id = turn.card.clone().context("no card to approve")?;
        let approve = InMsg::Approve {
            session: session.clone(),
            request_id,
            scope,
            mode: None,
            run_all: false,
        };
        self.relay(caller, approve).await?;
        let done = next_stop(&mut self.events, session).await?;
        ensure!(done.card.is_none(), "{session}: one approval, one card");
        println!("[{session}] approved ({scope:?}): {}", brief(&done.text));
        Ok(done)
    }

    /// The live sessions of `caller` — sub-agents included, since they
    /// inherit their root's user — from the engine's own directory
    /// (`ListSessions` over the privileged handle).
    pub async fn sessions_of(&mut self, caller: Caller<'_>) -> anyhow::Result<Vec<SessionId>> {
        let correlation_id = SessionId::new_uuid().to_string();
        self.holly
            .send(InMsg::ListSessions {
                correlation_id: correlation_id.clone(),
            })
            .await?;
        loop {
            if let OutEvent::SessionList {
                correlation_id: id,
                sessions,
            } = recv(&mut self.events, "ListSessions").await?
            {
                if id == correlation_id {
                    return Ok(sessions
                        .into_iter()
                        .filter(|info| {
                            tenant_of(&info.session) == Some(caller.tenant)
                                && info.user.as_ref().is_some_and(|u| u.0 == caller.user)
                        })
                        .map(|info| info.session)
                        .collect());
                }
            }
        }
    }
}

/// Shutdown's park: hibernate `session` over the **privileged** handle (the
/// server's own decision, not a user's frame) and wait for its
/// `SessionHibernated` — `Engine::shutdown` stops the supervisor ahead of
/// its inbox, so a hibernate merely queued there would be dropped. `false`
/// for a session already gone (hibernated or ended): no event would come.
pub async fn hibernate(
    holly: &Holly,
    events: &mut Receiver<OutEvent>,
    session: &SessionId,
) -> anyhow::Result<bool> {
    if holly.session_info(session).is_none() {
        return Ok(false);
    }
    holly
        .hibernate(session.clone())
        .await
        .context("the engine closed")?;
    loop {
        if let OutEvent::SessionHibernated { session: s, .. } = recv(events, session).await? {
            if &s == session {
                return Ok(true);
            }
        }
    }
}

/// The next event, failing past [`WAIT`]. A lagged receiver is an error:
/// the events it skipped are gone from this subscription, and this example
/// cannot tell what it missed. A real head resyncs instead — re-reads the
/// session from its store (or `ReplayFrom`-style history) and resubscribes.
async fn recv(events: &mut Receiver<OutEvent>, what: impl Display) -> anyhow::Result<OutEvent> {
    match tokio::time::timeout(WAIT, events.recv()).await {
        Err(_) => anyhow::bail!("{what}: nothing within {WAIT:?}"),
        Ok(Err(RecvError::Lagged(n))) => anyhow::bail!("{what}: lagged by {n} events"),
        Ok(Err(RecvError::Closed)) => anyhow::bail!("the engine closed"),
        Ok(Ok(event)) => Ok(event),
    }
}

/// One line of at most 160 characters, for the console.
pub fn brief(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(160) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line,
    }
}
