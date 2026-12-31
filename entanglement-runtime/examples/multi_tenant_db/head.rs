//! The head's side of the engine: what it lets in from a user's socket, what
//! it relays back to them, and how it parks the engine at shutdown.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context};
use entanglement_core::{ApprovalScope, Holly, InMsg, OutEvent, SessionId, UserId};
use tokio::sync::broadcast::{error::RecvError, Receiver};

use super::db::{tenant_of, Db};
use super::grants::Grants;

pub const WAIT: Duration = Duration::from_secs(10);

/// Relay one frame from an authenticated user of `caller_tenant` — the one
/// door a user's frames enter by. `send_from_wire` enforces the engine's
/// `WirePolicy` (which frame *kinds* a wire may send); which *sessions* this
/// user may address is the head's to check, before the frame reaches the
/// engine (`docs/embedding/persistence.md`: a frame naming another tenant's
/// evicted id would otherwise resume it). That covers every kind, not only
/// the trusted-only ones this policy admits (`hibernate_session`): a
/// `Prompt` to another tenant's id is as much a breach.
pub async fn relay(holly: &Holly, caller_tenant: &str, msg: InMsg) -> anyhow::Result<()> {
    // A frame naming no session is not one a user of this head sends:
    // refuse rather than guess whose it is.
    let session = msg
        .session()
        .with_context(|| format!("refused `{}`: it names no session", msg.variant_name()))?;
    anyhow::ensure!(
        tenant_of(session) == Some(caller_tenant),
        "refused `{}` from a `{caller_tenant}` user: {session} is not theirs",
        msg.variant_name()
    );
    holly
        .send_from_wire(msg)
        .await
        .context("the engine refused the frame")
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

/// Relay `session`'s own events until its `Done` or its approval card — the
/// ownership filter a multi-tenant head applies before forwarding to that
/// user's socket.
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
    /// A new root conversation of `user` in `tenant`, run to its first stop.
    pub async fn start(
        &mut self,
        tenant: &str,
        user: &str,
        prompt: &str,
    ) -> anyhow::Result<(SessionId, Turn)> {
        let session = SessionId::new(format!("{tenant}:{}", SessionId::new_uuid()));
        self.holly.send(start_root(&session, user, prompt)).await?;
        self.holly.await_live(&session, WAIT).await?;
        let turn = next_stop(&mut self.events, &session).await?;
        println!("[{session}] {}", brief(&turn.text));
        Ok((session, turn))
    }

    /// A user of `tenant` prompts `session`, run to its next stop.
    pub async fn prompt(
        &mut self,
        tenant: &str,
        session: &SessionId,
        text: &str,
    ) -> anyhow::Result<Turn> {
        relay(&self.holly, tenant, InMsg::prompt(session.clone(), text)).await?;
        let turn = next_stop(&mut self.events, session).await?;
        println!("[{session}] {}", brief(&turn.text));
        Ok(turn)
    }

    /// A user of `tenant` answers `session`'s card, run to its `Done`.
    pub async fn approve(
        &mut self,
        tenant: &str,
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
        relay(&self.holly, tenant, approve).await?;
        let done = next_stop(&mut self.events, session).await?;
        ensure!(done.card.is_none(), "{session}: one approval, one card");
        println!("[{session}] approved ({scope:?}): {}", brief(&done.text));
        Ok(done)
    }
}

/// Shutdown's park: hibernate `session` over the **privileged** handle (the
/// server's own decision, not a user's frame) and wait for its
/// `SessionHibernated` — `Engine::shutdown` stops the supervisor ahead of
/// its inbox, so a hibernate merely queued there would be dropped.
pub async fn hibernate(
    holly: &Holly,
    events: &mut Receiver<OutEvent>,
    session: &SessionId,
) -> anyhow::Result<()> {
    holly
        .hibernate(session.clone())
        .await
        .context("the engine closed")?;
    loop {
        if let OutEvent::SessionHibernated { session: s, .. } = recv(events, session).await? {
            if &s == session {
                return Ok(());
            }
        }
    }
}

/// The next event, failing past [`WAIT`]. A lagged receiver is an error:
/// the events it skipped are gone from this subscription, and this example
/// cannot tell what it missed. A real head resyncs instead — re-reads the
/// session from its store (or `ReplayFrom`-style history) and resubscribes.
async fn recv(events: &mut Receiver<OutEvent>, session: &SessionId) -> anyhow::Result<OutEvent> {
    match tokio::time::timeout(WAIT, events.recv()).await {
        Err(_) => anyhow::bail!("{session}: nothing within {WAIT:?}"),
        Ok(Err(RecvError::Lagged(n))) => anyhow::bail!("{session}: lagged by {n} events"),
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
