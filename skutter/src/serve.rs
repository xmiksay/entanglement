//! WebSocket `serve` head (#153, [ADR-0048]) — the browser twin of the TUI.
//!
//! A **local, single-user, loopback-bound** axum HTTP server exposing the
//! `InMsg`/`OutEvent` wire protocol — plus `skutter`'s coding extension (#939)
//! — over `GET /ws`. Each socket is a thin, equal adapter over the ABI
//! (ADR-0001): one [`Holly::subscribe`] fan-out (and one [`CodingBus`] one) per
//! connection relayed out as JSON text frames, each inbound frame parsed by
//! [`Frame::parse`]; an engine frame is routed through the **untrusted**
//! [`Holly::send_from_wire`] path (#155) so a forged `ToolResult`/`Spawn`/
//! `Resume` is refused, not executed, and a coding frame must be
//! [`wire_allowed`][crate::protocol::CodingMsg::wire_allowed].
//!
//! The WS is a **general protocol interface**, not SPA-coupled: the Vue SPA is
//! the primary but not exclusive client, so a raw local script/CLI/plugin can
//! drive it just as well. Consequences, all per [ADR-0048]:
//! - **Loopback bind is the one required control.** The head is reached via a
//!   `--port` only and always binds `127.0.0.1`, so it cannot be made public by
//!   construction.
//! - **Any `Origin` check is opt-in, never mandatory.** A browser handshake would
//!   break non-browser clients (which send no `Origin`); the browser-page attack
//!   surface is out of scope by decision. When `--allow-origin` is unset, every
//!   origin is accepted ([`origin_allowed`]).
//! - **A `broadcast` lag is a dropped-events gap, not end-of-stream** (#158): the
//!   relay logs and keeps going rather than silently dying mid-conversation.
//! - **Per-connection approval ownership** (#402, [ADR-0107]): the first
//!   connection to send a frame for a session claims that session's
//!   `Approve`/`Reject`/`AnswerQuestion` decisions; a later connection's
//!   decision frame for the same session is refused (logged, dropped), so two
//!   cooperating local clients (e.g. the TUI and a browser tab) don't race to
//!   resolve the same parked approval.
//! - **A connection attends the sessions it owns** ([ADR-0247]): owning a
//!   session registers it — and so every sub-agent it spawns — with the
//!   engine's [`Attendance`], so its approval cards and questions wait for
//!   an answer instead of collapsing or timing out. The watch ends when the
//!   connection closes; a card already waiting keeps waiting, and a
//!   reconnecting client finds it with `ListPending`/`ListQuestions`.
//!
//! [ADR-0048]: ../../docs/adr/archive/0048-serve-head-local-trust-model.md
//! [ADR-0107]: ../../docs/adr/archive/0107-ws-per-connection-approval-ownership.md
//! [ADR-0247]: ../../docs/adr/archive/0247-attended-sessions-wait-for-their-approver.md

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
    Router,
};
use entanglement_core::{mint_id, Holly, IdKind, InMsg, SessionId};
use futures::{SinkExt, StreamExt};

use crate::attendance::{Attendance, Watcher};
use crate::protocol::{CodingBus, CodingMsg, Frame};

mod owners;
mod rejoin;
mod sleepers;
use owners::{ConnId, SessionOwners};
pub use rejoin::Rejoin;
use tokio::sync::broadcast::error::RecvError;

/// Keep an idle socket (and any NAT/proxy in front of a raw client) alive.
const PING_INTERVAL: Duration = Duration::from_secs(30);

/// Shared handler state: the engine handle every socket subscribes to and sends
/// into, plus the opt-in `Origin` allowlist and per-session approval ownership.
struct ServeState {
    holly: Holly,
    /// `skutter`'s own frames and replies (#939).
    coding: CodingBus,
    /// `Some` → only browsers presenting this exact `Origin` may connect; `None`
    /// → accept every origin (raw clients send none). Opt-in per ADR-0048.
    allowed_origin: Option<String>,
    next_conn_id: AtomicU64,
    session_owners: SessionOwners,
    /// The engine's attendance registry: each connection watches the
    /// sessions it owns (ADR-0247).
    attendance: Attendance,
    /// Resumes a hibernated session a reconnecting client lists (ADR-0247);
    /// `None` lists it as it is.
    rejoin: Option<Rejoin>,
}

/// Bind `127.0.0.1:port` (loopback-only, ADR-0048) and serve the WS head until
/// Ctrl-C or SIGTERM. Live connections close when the engine shuts down (#699).
/// The bind is the required non-public control, so no non-loopback bind
/// is offered.
pub async fn serve(
    holly: Holly,
    coding: CodingBus,
    port: u16,
    allowed_origin: Option<String>,
    attendance: Attendance,
    rejoin: Option<Rejoin>,
) -> Result<()> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding serve head to {addr}"))?;
    let local = listener.local_addr().unwrap_or(addr);
    tracing::info!(%local, "serve head listening (ws: /ws)");
    eprintln!("skutter serve: http://{local}  (WebSocket: ws://{local}/ws)");

    axum::serve(
        listener,
        router(holly, coding, allowed_origin, attendance, rejoin),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("serve head")
}

/// Build the axum router. Split from [`serve`] so tests can drive the handlers
/// over their own ephemeral listener. `attendance` is the registry the
/// engine's tool executor was built with (ADR-0247); `rejoin`, when set,
/// lets a filtered listing wake a session this process hibernated.
pub fn router(
    holly: Holly,
    coding: CodingBus,
    allowed_origin: Option<String>,
    attendance: Attendance,
    rejoin: Option<Rejoin>,
) -> Router {
    if let Some(rejoin) = &rejoin {
        rejoin.track(&holly);
    }
    let state = Arc::new(ServeState {
        holly,
        coding,
        allowed_origin,
        next_conn_id: AtomicU64::new(0),
        session_owners: SessionOwners::default(),
        attendance,
        rejoin,
    });
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/ws", get(ws_upgrade))
        .with_state(state)
}

async fn shutdown_signal() {
    // `systemctl stop` / a bare `kill` send SIGTERM, not SIGINT (#699).
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                tracing::warn!("serve: no SIGTERM handler ({e}); Ctrl-C only");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate => {}
    }
    tracing::info!("serve head shutting down");
}

/// The opt-in `Origin` gate (ADR-0048). `None` allowlist → every origin passes,
/// including a raw client that sends no `Origin` header at all.
fn origin_allowed(allowed: Option<&str>, got: Option<&str>) -> bool {
    match allowed {
        None => true,
        Some(expected) => got == Some(expected),
    }
}

async fn ws_upgrade(
    State(state): State<Arc<ServeState>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    let got = headers.get("origin").and_then(|v| v.to_str().ok());
    if !origin_allowed(state.allowed_origin.as_deref(), got) {
        tracing::warn!(
            origin = got,
            "serve: refused WS connect (origin not allowed)"
        );
        return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
    }
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

/// One connection: relay every `OutEvent` out, route every inbound frame in.
async fn handle_socket(socket: WebSocket, state: Arc<ServeState>) {
    let (mut sink, mut stream) = socket.split();
    let mut sub = state.holly.subscribe();
    let mut coding_sub = state.coding.subscribe();
    // A per-connection default session lets a bare-text frame become a `Prompt`,
    // matching the stdio `pipe` head's scripting affordance.
    let default_session = SessionId::new(mint_id(IdKind::Session, None));
    // Identifies this connection for approval ownership (#402, ADR-0107).
    let conn_id = state.next_conn_id.fetch_add(1, Ordering::Relaxed);
    // Watches the sessions this connection owns until it closes (ADR-0247).
    let watcher = state.attendance.watcher();
    let mut relays = rejoin::Relays::default();

    // Outbound pump: fan-out events as JSON text frames; a periodic ping keeps an
    // otherwise-silent socket alive.
    let mut out = tokio::spawn(async move {
        let mut ping = tokio::time::interval(PING_INTERVAL);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                ev = sub.recv() => match ev {
                    Ok(ev) => {
                        if !relay(&mut sink, &ev).await {
                            break; // client hung up
                        }
                    }
                    // A lag is a dropped-events gap, not end-of-stream (#158): keep
                    // relaying so the socket self-heals instead of dying silently.
                    Err(RecvError::Lagged(n)) => {
                        tracing::warn!("serve: ws relay lagged, skipped {n} events");
                    }
                    // Engine shut down (#699): close the socket so the client
                    // knows, and so this connection releases its `Holly`.
                    Err(RecvError::Closed) => {
                        let _ = sink.send(Message::Close(None)).await;
                        break;
                    }
                },
                ev = coding_sub.recv() => match ev {
                    Ok(ev) => {
                        if !relay(&mut sink, &ev).await {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(n)) => {
                        tracing::warn!("serve: ws relay lagged, skipped {n} coding replies");
                    }
                    // `ServeState` holds a sender for as long as the router
                    // runs; the engine's close ends the connection instead.
                    Err(RecvError::Closed) => {}
                },
                _ = ping.tick() => {
                    if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    // Inbound pump: parse each text frame as either protocol and route it
    // through the untrusted wire path (#155). A non-JSON line falls back to a `Prompt` on this
    // connection's default session (pipe parity). Ping/pong/binary are ignored
    // (axum answers pings itself). The loop also ends when the outbound pump
    // does — the client hung up, or the engine shut down (#699).
    loop {
        let msg = tokio::select! {
            m = stream.next() => match m {
                Some(Ok(m)) => m,
                _ => break,
            },
            _ = &mut out => break,
        };
        match msg {
            Message::Text(text) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match Frame::parse(trimmed) {
                    // The coding extension's split (ADR-0124): only its
                    // read-only queries cross the wire.
                    Ok(Frame::Coding(m)) if !m.wire_allowed() => {
                        tracing::warn!("serve: wire frame `{}` is trusted-only; refused", m.kind());
                    }
                    Ok(mut frame) => {
                        // Claim/verify ownership on every session-bearing frame so a
                        // session gets an owner as early as possible (typically the
                        // initiating `Prompt`); only the decision variants are
                        // actually gated on it (#402, ADR-0107).
                        if let Some(session) = claimed(&frame) {
                            let owner_ok = claim(&state, &watcher, session, conn_id);
                            if !owner_ok && decides(&frame) {
                                tracing::warn!(
                                    %session,
                                    conn_id,
                                    "serve: refused approval decision from a non-owning connection"
                                );
                                continue;
                            }
                            // A listing wakes a session this process
                            // hibernated; frames behind it queue (ADR-0247).
                            let (rejoin, wakes) =
                                (state.rejoin.as_ref(), owner_ok && lists(&frame));
                            let (holly, coding) = (&state.holly, &state.coding);
                            let session = session.clone();
                            match relays
                                .route(rejoin, holly, coding, &session, wakes, frame)
                                .await
                            {
                                Some(direct) => frame = direct,
                                None => continue,
                            }
                        }
                        if !rejoin::forward(&state.holly, &state.coding, frame).await {
                            break; // engine gone
                        }
                    }
                    Err(e) => {
                        tracing::debug!("serve: unparseable frame treated as prompt ({e})");
                        claim(&state, &watcher, &default_session, conn_id);
                        if state
                            .holly
                            .send(InMsg::prompt(default_session.clone(), trimmed.to_string()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    // Release this connection's session ownership so a still-parked approval
    // doesn't deadlock behind a client that just disconnected (#402, ADR-0107).
    state.session_owners.release(conn_id);
    drop(watcher);
    out.abort();
}

/// Relay one event as a JSON text frame; `false` once the client hung up.
async fn relay(
    sink: &mut futures::stream::SplitSink<WebSocket, Message>,
    ev: &impl serde::Serialize,
) -> bool {
    match serde_json::to_string(ev) {
        Ok(json) => sink.send(Message::Text(json.into())).await.is_ok(),
        Err(e) => {
            tracing::warn!("serve: unserializable event dropped: {e}");
            true
        }
    }
}

/// The session a frame claims for its connection: its routing session, or
/// the filter of a `ListPending{root}`/`ListQuestions{session}` — the
/// frames a reconnecting client sends to find what still waits for it, so
/// listing alone attends the session again (ADR-0247). A `ReplayFrom`
/// claims its session like an engine frame.
fn claimed(frame: &Frame) -> Option<&SessionId> {
    match frame {
        Frame::Engine(InMsg::ListPending { root, .. }) => root.as_ref(),
        Frame::Engine(InMsg::ListQuestions { session, .. }) => session.as_ref(),
        Frame::Engine(other) => other.session(),
        Frame::Coding(CodingMsg::ReplayFrom { session, .. }) => Some(session),
        Frame::Coding(_) => None,
    }
}

/// An approval decision — the frames session ownership gates (ADR-0107).
fn decides(frame: &Frame) -> bool {
    matches!(
        frame,
        Frame::Engine(InMsg::Approve { .. } | InMsg::Reject { .. } | InMsg::AnswerQuestion { .. })
    )
}

/// A filtered listing — the frames that may wake a hibernated session.
fn lists(frame: &Frame) -> bool {
    matches!(
        frame,
        Frame::Engine(InMsg::ListPending { .. } | InMsg::ListQuestions { .. })
    )
}

/// Claim `session` for `conn` (ADR-0107) and, when it is this connection's,
/// attend it (ADR-0247). Returns whether `conn` owns it.
fn claim(state: &ServeState, watcher: &Watcher, session: &SessionId, conn: ConnId) -> bool {
    let owner_ok = state.session_owners.touch(session, conn);
    if owner_ok {
        watcher.attend(session);
    }
    owner_ok
}

#[cfg(test)]
mod tests {
    use super::{claimed, origin_allowed, Frame};
    use crate::protocol::CodingMsg;
    use entanglement_core::SessionId;

    /// ADR-0247: a reconnecting client's listing claims (so attends) the
    /// session it filters on; an unfiltered listing claims nothing.
    #[test]
    fn a_filtered_listing_claims_its_session() {
        use entanglement_core::InMsg;
        let s = SessionId::new("s");
        let pending = InMsg::ListPending {
            correlation_id: "c".into(),
            root: Some(s.clone()),
        };
        let questions = InMsg::ListQuestions {
            correlation_id: "c".into(),
            session: Some(s.clone()),
        };
        let engine = |m| Frame::Engine(m);
        assert_eq!(claimed(&engine(pending)), Some(&s));
        assert_eq!(claimed(&engine(questions)), Some(&s));
        let all = InMsg::ListPending {
            correlation_id: "c".into(),
            root: None,
        };
        assert_eq!(claimed(&engine(all)), None);
        assert_eq!(claimed(&engine(InMsg::prompt(s.clone(), "hi"))), Some(&s));
        // The history query claims its session; an MCP query names none.
        let replay = Frame::Coding(CodingMsg::ReplayFrom {
            session: s.clone(),
            correlation_id: "c".into(),
            after_seq: 0,
        });
        assert_eq!(claimed(&replay), Some(&s));
        let mcp = Frame::Coding(CodingMsg::McpList {
            correlation_id: "c".into(),
        });
        assert_eq!(claimed(&mcp), None);
    }

    #[test]
    fn no_allowlist_accepts_any_origin_including_none() {
        // Opt-in per ADR-0048: an unset allowlist must not break raw clients
        // (which send no `Origin`) nor browsers.
        assert!(origin_allowed(None, None));
        assert!(origin_allowed(None, Some("http://localhost:5173")));
        assert!(origin_allowed(None, Some("http://evil.example")));
    }

    #[test]
    fn allowlist_requires_exact_origin() {
        let allowed = Some("http://localhost:5173");
        assert!(origin_allowed(allowed, Some("http://localhost:5173")));
        assert!(!origin_allowed(allowed, Some("http://localhost:5174")));
        // A configured allowlist rejects a client that presents no origin.
        assert!(!origin_allowed(allowed, None));
    }
}
