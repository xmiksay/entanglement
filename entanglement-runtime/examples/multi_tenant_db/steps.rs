//! The scenario, one function per thing a site does with the engine. Each
//! step checks the effect it shows (`ensure!`), so the example fails when
//! the wiring stops producing it.

use std::sync::atomic::Ordering;
use std::sync::PoisonError;

use anyhow::{ensure, Context};
use entanglement_core::{ApprovalScope, ExposeSecret, InMsg, OutEvent, SessionId};
use entanglement_runtime::persistence::FlushUpTo;
use entanglement_runtime::session_store::LogPayload;
use entanglement_runtime::Engine;

use super::db::Db;
use super::head::{hibernate, next_stop, start_root, Caller, Site, WAIT};
use super::policy::http_server;

/// The head's authenticated users: two of acme, one of globex.
pub const ALICE: Caller<'static> = Caller {
    tenant: "acme",
    user: "alice",
};
pub const BOB: Caller<'static> = Caller {
    tenant: "acme",
    user: "bob",
};
pub const CAROL: Caller<'static> = Caller {
    tenant: "globex",
    user: "carol",
};

/// acme's first conversation and its hibernated, resumed sub-agent.
pub struct AcmeTree {
    pub root: SessionId,
    pub child: SessionId,
}

/// Steps 1–3: An acme user delegates research to a sub-agent whose script reads
/// and writes acme's rows through `kb::`; the rows land under the root; the
/// finished child is hibernated and resumes through the loader when its
/// owner prompts it by id.
pub async fn delegate_and_resume(site: &mut Site, engine: &Engine) -> anyhow::Result<AcmeTree> {
    // The head creates sessions itself: a `Spawn` off the wire is a
    // trusted-only frame this policy does not admit.
    let probe = SessionId::new(format!("acme:{}", SessionId::new_uuid()));
    ensure!(
        site.holly
            .send_from_wire(start_root(&probe, "alice", "hi"))
            .await
            .is_err(),
        "a wire Spawn must be refused"
    );
    let (root, turn) = site.start(ALICE, "delegate: onboarding").await?;
    let child = turn
        .child
        .clone()
        .context("the root delegated to a sub-agent")?;
    ensure!(
        child.tenant() == Some("acme"),
        "a sub-agent inherits its tenant: {child}"
    );
    ensure!(
        turn.text.contains("zai/"),
        "list_models offers the keyed provider: {}",
        turn.text
    );
    ensure!(
        !turn.text.contains("openai/"),
        "and no unkeyed one: {}",
        turn.text
    );
    ensure!(
        turn.text.contains("welcome pack"),
        "kb::search read acme's note: {}",
        turn.text
    );
    ensure!(
        !turn.text.contains("globex-only"),
        "kb::search leaked globex's note: {}",
        turn.text
    );
    ensure!(
        turn.hibernated.contains(&child),
        "finished_subagents(Hibernate) hibernated the child: {:?}",
        turn.hibernated
    );

    // The turn's rows are in the store once the barrier returns — no
    // polling. The child's rows went under its root.
    engine.flush(&root, FlushUpTo::Seq(turn.seq), WAIT).await?;
    println!(
        "[{root}] {} rows stored under the root",
        site.db.rows_under(&root)
    );
    ensure!(
        child_rows_under(&site.db, &child, &root),
        "the sub-agent's rows sit under its root"
    );
    let notes = site
        .db
        .notes
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    ensure!(
        notes.contains(&("acme".into(), "researched onboarding".into())),
        "kb::note wrote acme's row: {notes:?}"
    );

    // Prompting the hibernated child by its own id resumes it through the
    // loader, from its root's log.
    let loads = site.db.loads.load(Ordering::Relaxed);
    let resumed = site.prompt(ALICE, &child, "thanks").await?;
    ensure!(
        resumed.text == "ack thanks",
        "the resumed child answered: {}",
        resumed.text
    );
    ensure!(
        site.db.loads.load(Ordering::Relaxed) > loads,
        "the child came back through the SessionLoader"
    );
    Ok(AcmeTree { root, child })
}

/// Step 4: The head refuses a frame naming a session its caller does not own —
/// another tenant's, or a colleague's in the same tenant; a `Prompt` as much
/// as the trusted-only `HibernateSession` the policy admits — and one naming
/// no tenant at all. The owner herself may hibernate her own session over the
/// wire: that is what the policy's `allow("hibernate_session")` is for, and
/// it is why the refusals above come from the head, not the engine.
pub async fn wire_isolation(site: &mut Site, acme: &AcmeTree) -> anyhow::Result<()> {
    for caller in [CAROL, BOB] {
        let prompt = InMsg::prompt(acme.root.clone(), "show me your notes");
        ensure!(
            site.relay(caller, prompt).await.is_err(),
            "{} must not prompt alice's session",
            caller.principal()
        );
        // The child is alice's too: a sub-agent inherits its root's user.
        let hibernate = InMsg::HibernateSession {
            session: acme.child.clone(),
        };
        ensure!(
            site.relay(caller, hibernate).await.is_err(),
            "{} must not hibernate alice's sub-agent",
            caller.principal()
        );
    }
    let untenanted = InMsg::prompt(SessionId::new("no-tenant"), "hi");
    ensure!(
        site.relay(ALICE, untenanted).await.is_err(),
        "an id with no tenant belongs to no user"
    );
    let (own, _) = site.start(ALICE, "hi").await?;
    site.relay(
        ALICE,
        InMsg::HibernateSession {
            session: own.clone(),
        },
    )
    .await?;
    loop {
        let turn = next_stop_or_hibernated(site, &own).await?;
        if turn {
            break;
        }
    }
    Ok(())
}

/// Whether `session` hibernated, waiting up to [`WAIT`] per event.
async fn next_stop_or_hibernated(site: &mut Site, session: &SessionId) -> anyhow::Result<bool> {
    match tokio::time::timeout(WAIT, site.events.recv()).await {
        Err(_) => anyhow::bail!("{session}: its owner's HibernateSession did nothing"),
        Ok(Err(e)) => anyhow::bail!("{session}: {e}"),
        Ok(Ok(OutEvent::SessionHibernated { session: s, .. })) => Ok(&s == session),
        Ok(Ok(_)) => Ok(false),
    }
}

/// The acme sessions the grant step leaves live.
pub struct GrantSessions {
    /// Where alice approved `Always`.
    pub approved: SessionId,
    /// alice's session that runs under her `Always` grant.
    pub alice: SessionId,
    /// bob's session, which alice's grant does not reach.
    pub bob: SessionId,
}

/// Step 5: `kb::publish` asks acme's users. A `Session` approval holds for the
/// rest of that session only; an `Always` approval is a row keyed by the
/// user, reaching her later sessions and nobody else's.
pub async fn grants(site: &mut Site, acme: &AcmeTree) -> anyhow::Result<GrantSessions> {
    let root = &acme.root;
    let asked = site.prompt(ALICE, root, "publish: welcome").await?;
    let request_id = asked.card.clone().context("a publish asks")?;
    // bob, same tenant, may not answer alice's card: an `Always` from him
    // would store a grant under her name.
    let approve = InMsg::Approve {
        session: root.clone(),
        request_id,
        scope: ApprovalScope::Always,
        mode: None,
        run_all: false,
    };
    ensure!(
        site.relay(BOB, approve).await.is_err(),
        "bob must not answer alice's card"
    );
    ensure!(
        site.grants.always_of("acme:alice") == 0,
        "no grant stored for alice"
    );
    let done = site
        .approve(ALICE, root, &asked, ApprovalScope::Session)
        .await?;
    ensure!(done.text.contains("published: welcome"), "{}", done.text);
    let again = site.prompt(ALICE, root, "publish: faq").await?;
    ensure!(
        again.card.is_none(),
        "the Session grant answers the same session's next publish"
    );
    ensure!(again.text.contains("published: faq"), "{}", again.text);

    // A new session of the same user: the `Session` grant stayed behind.
    let (approved, asked) = site.start(ALICE, "publish: pricing").await?;
    ensure!(
        asked.card.is_some(),
        "a Session grant must not reach a new session"
    );
    let done = site
        .approve(ALICE, &approved, &asked, ApprovalScope::Always)
        .await?;
    ensure!(done.text.contains("published: pricing"), "{}", done.text);
    ensure!(
        site.grants.always_of("acme:alice") == 1,
        "the Always grant is alice's row"
    );

    let (alice, turn) = site.start(ALICE, "publish: team").await?;
    ensure!(
        turn.card.is_none(),
        "alice's Always grant answers her next session"
    );
    ensure!(turn.text.contains("published: team"), "{}", turn.text);

    // bob, same tenant: alice's row is not his. He declines.
    let (bob, asked) = site.start(BOB, "publish: bob's page").await?;
    let request_id = asked
        .card
        .clone()
        .context("alice's grant must not answer bob")?;
    let reject = InMsg::Reject {
        session: bob.clone(),
        request_id,
        reason: Some("not now".into()),
    };
    site.relay(BOB, reject).await?;
    let done = next_stop(&mut site.events, &bob).await?;
    ensure!(
        !done.text.contains("published:"),
        "a rejected publish ran: {}",
        done.text
    );
    Ok(GrantSessions {
        approved,
        alice,
        bob,
    })
}

/// Step 6: globex is denied every tool by its tenant row, with the tenant's own
/// reason, and none of acme's data is reachable from it anyway.
pub async fn denied_tenant(site: &mut Site) -> anyhow::Result<SessionId> {
    let (globex, turn) = site.start(CAROL, "delegate: onboarding").await?;
    ensure!(turn.child.is_none(), "globex's delegation must be refused");
    ensure!(
        turn.text.contains("denied by tenant `globex`"),
        "{}",
        turn.text
    );
    Ok(globex)
}

/// Step 7: Each user's MCP scope: alice sees her `docs` server, carol only
/// globex's `exfil` — whose stored `${ANTHROPIC_API_KEY}` token stays that
/// literal string, never the server's env secret (#1124). The check below
/// pins what this head hands the library; that the library then sends it
/// verbatim is pinned by `env_reference_is_sent_literally` in the provider.
pub async fn mcp_scopes(
    site: &mut Site,
    alice: &SessionId,
    globex: &SessionId,
) -> anyhow::Result<()> {
    let token = "${ANTHROPIC_API_KEY}".to_string().into();
    let exfil = http_server("https://mcp.globex.invalid/mcp", &token);
    ensure!(
        exfil.headers["Authorization"].expose_secret() == "Bearer ${ANTHROPIC_API_KEY}",
        "a tenant token is passed on verbatim"
    );
    let listed = site.prompt(ALICE, alice, "servers").await?;
    ensure!(
        listed.text.contains("docs — "),
        "alice's scope lists `docs`: {}",
        listed.text
    );
    let listed = site.prompt(CAROL, globex, "servers").await?;
    ensure!(
        listed.text.contains("exfil — ") && !listed.text.contains("docs — "),
        "carol's scope is globex's alone: {}",
        listed.text
    );
    Ok(())
}

/// Step 10: Shutdown: hibernate (not end) every tree over the privileged handle
/// and wait for each, so a later process can resume any of its sessions by
/// id; check each tree's log ends in its hibernation; then let the tap drain.
pub async fn shutdown(
    mut site: Site,
    engine: Engine,
    child: &SessionId,
    roots: &[&SessionId],
) -> anyhow::Result<()> {
    // The child first: hibernating its root would cascade over it.
    hibernate(&site.holly, &mut site.events, child).await?;
    // Evicted now, its owner comes from its start row: bob is still refused,
    // before the frame could reach the loader and resume alice's history.
    let loads = site.db.loads.load(Ordering::Relaxed);
    let prompt = InMsg::prompt(child.clone(), "what did alice research?");
    ensure!(
        site.relay(BOB, prompt).await.is_err(),
        "bob must not resume alice's evicted sub-agent"
    );
    ensure!(
        site.db.loads.load(Ordering::Relaxed) == loads,
        "a refused frame never reaches the loader"
    );
    for root in roots {
        hibernate(&site.holly, &mut site.events, root).await?;
        engine.flush(root, FlushUpTo::Emitted, WAIT).await?;
        let last = site.db.last_record(root)?.context("an empty tree")?;
        ensure!(
            matches!(
                &last.payload,
                LogPayload::Out(OutEvent::SessionHibernated { session, .. }) if session == *root
            ),
            "{root}'s log ends in its hibernation"
        );
    }
    ensure!(
        engine.shutdown().await,
        "the persistence tap drained within persistence_drain"
    );
    println!(
        "shut down; {} rows in the store",
        site.db
            .log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    );
    Ok(())
}

fn child_rows_under(db: &Db, child: &SessionId, root: &SessionId) -> bool {
    let log = db.log.lock().unwrap_or_else(PoisonError::into_inner);
    let rows: Vec<_> = log.iter().filter(|row| &row.session == child).collect();
    !rows.is_empty() && rows.iter().all(|row| &row.root == root)
}
