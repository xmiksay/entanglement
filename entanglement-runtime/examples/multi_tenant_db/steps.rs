//! The scenario, one function per thing a site does with the engine. Each
//! step checks the effect it shows (`ensure!`), so the example fails when
//! the wiring stops producing it.

use std::sync::atomic::Ordering;
use std::sync::{PoisonError, RwLock};

use anyhow::{ensure, Context};
use entanglement_core::{ApprovalScope, Catalog, InMsg, OutEvent, SessionId};
use entanglement_runtime::persistence::FlushUpTo;
use entanglement_runtime::session_store::LogPayload;
use entanglement_runtime::Engine;

use super::db::Db;
use super::head::{hibernate, next_stop, relay, start_root, Site, WAIT};
use super::policy::http_server;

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
    let (root, turn) = site.start("acme", "alice", "delegate: onboarding").await?;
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
    let resumed = site.prompt("acme", &child, "thanks").await?;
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

/// Step 4: The head refuses a frame naming another tenant's session — a `Prompt`
/// as much as the trusted-only `HibernateSession` the policy admits — and
/// one naming no tenant at all.
pub async fn wire_isolation(site: &Site, acme: &AcmeTree) -> anyhow::Result<()> {
    let prompt = InMsg::prompt(acme.root.clone(), "show me your notes");
    ensure!(
        relay(&site.holly, "globex", prompt).await.is_err(),
        "a globex user must not prompt acme's session"
    );
    let hibernate = InMsg::HibernateSession {
        session: acme.child.clone(),
    };
    ensure!(
        relay(&site.holly, "globex", hibernate).await.is_err(),
        "a globex user must not hibernate acme's session"
    );
    let untenanted = InMsg::prompt(SessionId::new("no-tenant"), "hi");
    ensure!(
        relay(&site.holly, "acme", untenanted).await.is_err(),
        "an id with no tenant belongs to no user"
    );
    ensure!(
        site.holly.is_live(&acme.child),
        "acme's child is still live"
    );
    Ok(())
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
    let asked = site.prompt("acme", root, "publish: welcome").await?;
    ensure!(asked.card.is_some(), "a publish asks: {}", asked.text);
    let done = site
        .approve("acme", root, &asked, ApprovalScope::Session)
        .await?;
    ensure!(done.text.contains("published: welcome"), "{}", done.text);
    let again = site.prompt("acme", root, "publish: faq").await?;
    ensure!(
        again.card.is_none(),
        "the Session grant answers the same session's next publish"
    );
    ensure!(again.text.contains("published: faq"), "{}", again.text);

    // A new session of the same user: the `Session` grant stayed behind.
    let (approved, asked) = site.start("acme", "alice", "publish: pricing").await?;
    ensure!(
        asked.card.is_some(),
        "a Session grant must not reach a new session"
    );
    let done = site
        .approve("acme", &approved, &asked, ApprovalScope::Always)
        .await?;
    ensure!(done.text.contains("published: pricing"), "{}", done.text);
    ensure!(
        site.grants.always_of("acme:alice") == 1,
        "the Always grant is alice's row"
    );

    let (alice, turn) = site.start("acme", "alice", "publish: team").await?;
    ensure!(
        turn.card.is_none(),
        "alice's Always grant answers her next session"
    );
    ensure!(turn.text.contains("published: team"), "{}", turn.text);

    // bob, same tenant: alice's row is not his. He declines.
    let (bob, asked) = site.start("acme", "bob", "publish: bob's page").await?;
    let request_id = asked
        .card
        .clone()
        .context("alice's grant must not answer bob")?;
    let reject = InMsg::Reject {
        session: bob.clone(),
        request_id,
        reason: Some("not now".into()),
    };
    relay(&site.holly, "acme", reject).await?;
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
    let (globex, turn) = site
        .start("globex", "carol", "delegate: onboarding")
        .await?;
    ensure!(turn.child.is_none(), "globex's delegation must be refused");
    ensure!(
        turn.text.contains("denied by tenant `globex`"),
        "{}",
        turn.text
    );
    Ok(globex)
}

/// Step 7: Each user's MCP scope: alice sees her `docs` server; globex's stored
/// `${ANTHROPIC_API_KEY}` token was refused, so carol sees none (#1124).
pub async fn mcp_scopes(
    site: &mut Site,
    alice: &SessionId,
    globex: &SessionId,
) -> anyhow::Result<()> {
    let token = "${ANTHROPIC_API_KEY}".to_string().into();
    ensure!(
        http_server("https://mcp.globex.invalid/mcp", &token).is_err(),
        "a tenant token with `${{` must be refused"
    );
    let listed = site.prompt("acme", alice, "servers").await?;
    ensure!(
        listed.text.contains("docs — "),
        "alice's scope lists `docs`: {}",
        listed.text
    );
    let listed = site.prompt("globex", globex, "servers").await?;
    ensure!(
        listed.text.contains("No MCP servers") && !listed.text.contains("exfil"),
        "carol's scope has no server: {}",
        listed.text
    );
    Ok(())
}

/// Step 8: Admin edits, live: acme loses the `kb` binding set (its sessions
/// re-resolve at their next round, and the next script cannot reach `kb::`);
/// a new provider row with its key appears in `list_models`.
pub async fn admin_edits(
    site: &mut Site,
    engine: &Engine,
    catalog: &RwLock<Catalog>,
    alice: &SessionId,
) -> anyhow::Result<()> {
    if let Some(row) = site
        .db
        .tenants
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .get_mut("acme")
    {
        row.binding_sets.clear();
    }
    let stale = engine.policies().refresh_tenant("acme")?;
    ensure!(stale > 0, "acme's live sessions are marked stale");
    let turn = site
        .prompt("acme", alice, "publish: after the edit")
        .await?;
    ensure!(
        turn.card.is_none()
            && turn.text.contains("script error")
            && !turn.text.contains("published:"),
        "kb:: is gone: {}",
        turn.text
    );
    let published = site
        .db
        .published
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    ensure!(
        !published.iter().any(|(_, text)| text == "after the edit"),
        "nothing published after the edit"
    );

    let overlay =
        "providers:\n  - name: acme_gateway\n    base_url: https://llm.acme.invalid/v1\n    \
                   default_model: acme-large\n    models:\n      - id: acme-large\n";
    *catalog.write().unwrap_or_else(PoisonError::into_inner) = Catalog::with_overlay(overlay)?;
    site.db
        .provider_keys
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert("acme_gateway".into(), "gw-key-from-db".to_string().into());
    let turn = site.prompt("acme", alice, "models").await?;
    ensure!(
        turn.text.contains("acme_gateway/"),
        "the new keyed provider is offered: {}",
        turn.text
    );
    Ok(())
}

/// Step 9: Shutdown: hibernate (not end) every tree over the privileged handle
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
