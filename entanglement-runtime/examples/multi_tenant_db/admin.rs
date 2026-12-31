//! The steps where the site changes under live sessions: an admin edits a
//! tenant's row or the provider catalog, and a user logs out.

use std::sync::{PoisonError, RwLock};

use anyhow::ensure;
use entanglement_core::{Catalog, InMsg, SessionId};
use entanglement_runtime::mcp::McpScopes;
use entanglement_runtime::Engine;

use super::head::{next_stop, Site};
use super::steps::{ALICE, BOB};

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
    // Binding sets are read at re-resolution, so marking the tenant stale is
    // enough. Editing the tenant's MCP URL or token is not: the connection
    // cache keys per user, so that edit also needs `evict_scope` for every
    // `acme:{user}` key (or `evict_server` per key for one server).
    let stale = engine.policies().refresh_tenant("acme")?;
    ensure!(stale > 0, "acme's live sessions are marked stale");
    let turn = site.prompt(ALICE, alice, "publish: after the edit").await?;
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
    let turn = site.prompt(ALICE, alice, "models").await?;
    ensure!(
        turn.text.contains("acme_gateway/"),
        "the new keyed provider is offered: {}",
        turn.text
    );
    Ok(())
}

/// Step 9: alice logs out. The DB marks her logged out — her frames are
/// refused and her sessions resolve no MCP scope and no bindings — each of
/// her live sessions (sub-agents included) is marked stale so it re-resolves
/// at its next round instead of keeping the old snapshot, and her MCP
/// connections are dropped. bob, same tenant, keeps his.
pub async fn logout(
    site: &mut Site,
    engine: &Engine,
    mcp: &McpScopes,
    alice: &SessionId,
    bob: &SessionId,
) -> anyhow::Result<()> {
    site.db
        .logged_out
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(ALICE.principal());
    let hers = site.sessions_of(ALICE).await?;
    ensure!(hers.contains(alice), "alice's live sessions: {hers:?}");
    for session in &hers {
        engine.policies().refresh(session);
    }
    // Drops her open MCP connections. Offline this example never opens
    // one, so no step can observe the eviction itself — only the refresh.
    mcp.evict_scope(&ALICE.principal());

    ensure!(
        site.relay(ALICE, InMsg::prompt(alice.clone(), "servers"))
            .await
            .is_err(),
        "a logged-out user's frames are refused"
    );
    // A turn still running for her after logout (a scheduled or background
    // one — the head drives it over the privileged handle here) sees no
    // server any more.
    site.holly
        .send(InMsg::prompt(alice.clone(), "servers"))
        .await?;
    let turn = next_stop(&mut site.events, alice).await?;
    ensure!(
        turn.text.contains("No MCP servers"),
        "alice's scope is gone after logout: {}",
        turn.text
    );
    let turn = site.prompt(BOB, bob, "servers").await?;
    ensure!(
        turn.text.contains("docs — "),
        "bob keeps his scope: {}",
        turn.text
    );
    Ok(())
}
