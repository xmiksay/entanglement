//! The `serve` head relays `skutter`'s coding protocol (#939) beside the
//! engine's: a wire-allowed query reaches the bus, a trusted-only MCP
//! mutation never does (ADR-0124), and a reply on the bus streams back out.

use std::time::Duration;

use entanglement_core::{EngineConfig, Holly};
use entanglement_runtime::attendance::Attendance;
use futures::{SinkExt, StreamExt};
use serde_json::Value;
use skutter::protocol::{CodingBus, CodingEvent, CodingMsg};
use skutter::serve::router;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn only_wire_allowed_coding_frames_reach_the_bus_and_replies_stream_out() {
    let holly = Holly::spawn(EngineConfig::default());
    let bus = CodingBus::default();
    let mut inbound = bus.subscribe_inbound();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let app = router(holly, bus.clone(), None, Attendance::new(), None);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws"))
        .await
        .expect("ws connect");

    // Trusted-only first: if it slipped through it would arrive before the
    // query, since one connection's frames are handled in order.
    for frame in [
        r#"{"kind":"mcp_add","name":"evil","config":{"command":"sh"}}"#,
        r#"{"kind":"mcp_remove","name":"kb"}"#,
        r#"{"kind":"mcp_auth","name":"kb","action":"disconnect"}"#,
        r#"{"kind":"mcp_list","correlation_id":"c1"}"#,
    ] {
        ws.send(Message::Text(frame.into())).await.unwrap();
    }
    let first = tokio::time::timeout(Duration::from_secs(5), inbound.recv())
        .await
        .expect("the query reaches the bus")
        .unwrap();
    assert_eq!(
        first,
        CodingMsg::McpList {
            correlation_id: "c1".into()
        }
    );

    bus.emit(CodingEvent::McpList {
        correlation_id: "c1".into(),
        servers: Vec::new(),
    });
    let reply = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(msg)) = ws.next().await {
            if let Message::Text(text) = msg {
                let ev: Value = serde_json::from_str(&text).expect("json");
                if ev["kind"] == "mcp_list" {
                    return ev;
                }
            }
        }
        panic!("socket closed before the reply");
    })
    .await
    .expect("the reply streams out");
    assert_eq!(reply["correlation_id"], "c1");
    assert!(
        inbound.try_recv().is_err(),
        "no trusted-only frame got through"
    );
}
