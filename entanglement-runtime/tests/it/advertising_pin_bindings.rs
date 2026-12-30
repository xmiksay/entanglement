//! ADR-0272 on ADR-0226's pin: embedder binding sets never reach the
//! advertised surface — sessions on different `binding_sets` selections,
//! and an engine with none installed, advertise the `script` spec and the
//! whole tools array byte for byte.

use std::sync::Arc;

use entanglement_core::{Permission, SessionId};
use entanglement_runtime::binding_set::{BindingFn, BindingSet, BindingSets};
use entanglement_runtime::session_policy::{PolicyContext, SessionPolicy};

use entanglement_core::OutEvent;

use crate::advertising_pin::{call, harness, harness_built, text};

fn sets() -> BindingSets {
    let set = |name: &str| {
        BindingSet::new(name, format!("the {name} set"))
            .function(BindingFn::new("ping", |_| async {
                Ok(serde_json::Value::Null)
            }))
    };
    BindingSets::new(vec![set("kb"), set("crm")]).unwrap()
}

#[tokio::test]
async fn binding_set_selections_leave_the_script_spec_byte_identical() {
    let mut h = harness_built(
        "zai",
        "glm-5.3",
        // Popped from the end: each turn lists its sets, then answers.
        vec![
            text(),
            call("list_skills", "{}"),
            text(),
            call("list_skills", "{}"),
        ],
        Permission::Allow,
        None,
        |b| {
            b.binding_sets(sets())
                // `s1` gets `kb` only, every other session `crm` only.
                .session_policy(Arc::new(|ctx: &PolicyContext| SessionPolicy {
                    binding_sets: Some(vec![if ctx.session == SessionId::new("s1") {
                        "kb".into()
                    } else {
                        "crm".into()
                    }]),
                    ..SessionPolicy::default()
                }))
        },
    );
    let listed = |events: Vec<OutEvent>| {
        events
            .into_iter()
            .find_map(|e| match e {
                OutEvent::ToolOutput { tool, output, .. } if tool == "list_skills" => Some(output),
                _ => None,
            })
            .expect("list_skills answered")
    };
    // The selections are live: each session lists its own set.
    let one = listed(h.turn("one").await);
    assert!(
        one.contains("kb::ping") && !one.contains("crm::ping"),
        "{one}"
    );
    h.sid = SessionId::new("s2");
    let two = listed(h.turn("two").await);
    assert!(
        two.contains("crm::ping") && !two.contains("kb::ping"),
        "{two}"
    );
    let bare = harness("zai", "glm-5.3", vec![text()]);
    bare.turn("one").await;

    let rec = h.requests();
    assert_eq!(rec.len(), 4, "{rec:#?}");
    let none = &bare.requests()[0];
    assert!(
        rec[0].script.starts_with("Some("),
        "no script spec: {rec:#?}"
    );
    for req in &rec {
        assert_eq!(req.script, none.script);
        assert_eq!(req.tools, none.tools);
        assert!(!req.tools.contains("kb::ping") && !req.tools.contains("crm::ping"));
    }
}
