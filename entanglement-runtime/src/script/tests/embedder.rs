//! Embedder binding sets (#1021) inside a run: typed arguments, the pure
//! path, the seam path, and a library composing a binding.

use std::sync::Arc;

use serde_json::{json, Value};

use super::{binding, Harness};
use crate::binding_set::{BindingCall, BindingFn, BindingSet, BindingType};
use crate::script::embedder::Bound;
use crate::script_library::Library;
use crate::tool_binding::ScriptArg;

fn kb() -> BindingSet {
    BindingSet::new("kb", "pages")
        .function(
            BindingFn::new("page_read", |_| async { Ok(json!({"unused": true})) })
                .param("path", BindingType::String, "")
                .param("depth", BindingType::Float, "")
                .returns(BindingType::Map),
        )
        .function(
            BindingFn::new("tenant", |call: BindingCall| async move {
                Ok(json!([call.tenant(), call.request_id]))
            })
            .returns(BindingType::List)
            .pure(),
        )
}

fn with(set: BindingSet) -> Harness {
    let set = Arc::new(set);
    Harness {
        embedder: set
            .functions()
            .iter()
            .map(|f| Bound {
                path: set.path_of(f),
                function: f.clone(),
            })
            .collect(),
        ..Harness::default()
    }
}

#[tokio::test]
async fn a_graded_binding_sends_its_typed_args_to_the_seam_under_its_path() {
    let ran = with(kb())
        .run(r#"kb::page_read("/a", 2).await?.title"#, |_, _| {
            Ok(r#"{"title":"A"}"#.into())
        })
        .await;
    assert_eq!(ran.result.unwrap(), r#""A""#);
    let (tool, input, path) = ran.calls.into_iter().next().unwrap();
    assert_eq!(
        (tool.as_str(), path.as_deref()),
        ("kb::page_read", Some("kb::page_read"))
    );
    // An int given for a `float` goes as one.
    assert_eq!(input, json!({"path": "/a", "depth": 2.0}));
}

#[tokio::test]
async fn a_wrong_argument_type_is_a_catchable_invalid_that_never_reaches_the_seam() {
    let ran = with(kb())
        .run(
            r#"match kb::page_read(1, 2).await { Ok(_) => "ran", Err(e) => [e.code, e.message] }"#,
            |_, _| Ok("{}".into()),
        )
        .await;
    assert_eq!(
        ran.result.unwrap(),
        r#"["invalid","`kb::page_read`: `path` must be of type string, not int"]"#
    );
    assert!(ran.calls.is_empty());
}

/// A script's unsigned int past `i64` reaches an `int` parameter as no
/// int (Rune has `u64` values), named as such.
#[tokio::test]
async fn an_unsigned_int_past_i64_is_no_int() {
    let set = BindingSet::new("kb", "pages").function(
        BindingFn::new("page", |_| async { Ok(Value::Null) }).param("n", BindingType::Int, ""),
    );
    let ran = with(set)
        .run(
            r#"match kb::page(18446744073709551615u64).await { Ok(_) => "ran", Err(e) => e.message }"#,
            |_, _| Ok("null".into()),
        )
        .await;
    assert_eq!(
        ran.result.unwrap(),
        r#""`kb::page`: `n` must be of type int, not an int beyond the i64 range""#
    );
}

#[tokio::test]
async fn a_pure_binding_runs_in_the_script_with_the_caller_and_never_reaches_the_seam() {
    let ran = with(kb())
        .run("kb::tenant().await?", |_, _| Ok("{}".into()))
        .await;
    assert_eq!(ran.result.unwrap(), r#"["acme","call:script:kb::tenant"]"#);
    assert!(ran.calls.is_empty());
}

#[tokio::test]
async fn a_handler_s_failure_and_a_malformed_reply_are_errs() {
    let set = BindingSet::new("kb", "").function(
        BindingFn::new("boom", |_| async {
            Err(crate::binding_set::BindingError::denied(
                "tenant has no access",
            ))
        })
        .pure(),
    );
    let ran = with(set)
        .run(
            r#"match kb::boom().await { Ok(_) => "ran", Err(e) => [e.code, e.message] }"#,
            |_, _| Ok(String::new()),
        )
        .await;
    assert_eq!(ran.result.unwrap(), r#"["denied","tenant has no access"]"#);
    let ran = with(kb())
        .run(
            r#"match kb::page_read("/a", 1.5).await { Ok(_) => "ran", Err(e) => e.code }"#,
            |_, _| Ok("not json".into()),
        )
        .await;
    assert_eq!(ran.result.unwrap(), r#""tool_error""#);
}

#[tokio::test]
async fn a_library_composes_a_binding_and_a_tool_binding_shares_its_root() {
    let mut h = with(kb());
    h.tool_bindings = vec![(
        "fetch".into(),
        binding("kb::fetch", &[("path", ScriptArg::Str)]),
    )];
    h.libraries = vec![Library::for_test(
        "pages",
        r#"pub async fn title(path) { kb::page_read(path, 0).await?.title }"#,
    )];
    let ran = h
        .run(
            r#"[pages::title("/x").await, kb::fetch("/y").await?]"#,
            |tool, _: &Value| {
                Ok(match tool {
                    "fetch" => "fetched".into(),
                    _ => r#"{"title":"X"}"#.into(),
                })
            },
        )
        .await;
    assert_eq!(ran.result.unwrap(), r#"["X","fetched"]"#);
}

/// A path a tool binding or a registered tool already holds is skipped
/// — same path or module prefix, per run — instead of failing the launch;
/// the rest bind, and only the graded ones join the registry.
#[test]
fn a_claimed_or_registered_path_is_skipped_not_fatal() {
    use crate::script::Claims;
    use crate::tool_binding::ScriptBinding;
    use crate::tools::ToolRegistry;

    struct Named;
    #[async_trait::async_trait]
    impl crate::tools::Tool for Named {
        fn name(&self) -> std::borrow::Cow<'static, str> {
            "kb::page_read".into()
        }
        fn description(&self) -> &str {
            "the registered tool"
        }
        async fn run(&self, _: &str) -> anyhow::Result<String> {
            Ok("the registered tool".into())
        }
    }
    // A tool binding claiming `kb::tenant` ahead of the set's function.
    struct Tenant;
    #[async_trait::async_trait]
    impl crate::tools::Tool for Tenant {
        fn name(&self) -> std::borrow::Cow<'static, str> {
            "tenant".into()
        }
        async fn run(&self, _: &str) -> anyhow::Result<String> {
            Ok(String::new())
        }
        fn script_bindings(&self) -> &'static [ScriptBinding] {
            const TENANT: &[ScriptBinding] = &[binding("kb::tenant", &[])];
            TENANT
        }
    }
    let set = kb().function(BindingFn::new("edit", |_| async { Ok(Value::Null) }));
    let mut tools = ToolRegistry::new();
    tools.register(Named);
    tools.register(Tenant);
    let claims = Claims::new(&tools);
    let bound = crate::script::bind(&mut tools, &[Arc::new(set)], &claims);
    let paths: Vec<&str> = bound.iter().map(|b| b.path.as_str()).collect();
    assert_eq!(paths, ["kb::edit"]);
    // The registered tool is kept, not replaced; the graded binding joined.
    assert_eq!(
        tools
            .get("kb::page_read")
            .map(|t| t.description().to_string()),
        Some("the registered tool".into())
    );
    assert!(tools.contains("kb::edit"));
}

/// A pure call names the run's session at call time: a detached run's
/// successor once its session compacted, and from then on.
#[test]
fn a_pure_caller_follows_a_successor_at_call_time() {
    use entanglement_core::SessionId;
    use std::sync::Mutex;

    let caller = super::super::embedder::Caller {
        session: Arc::new(Mutex::new(SessionId::new("acme:1"))),
        follow: Some(Arc::new(|s: &SessionId| {
            (*s == SessionId::new("acme:1")).then(|| SessionId::new("acme:2"))
        })),
        request_id: "r".into(),
    };
    assert_eq!(caller.session(), SessionId::new("acme:2"));
    assert_eq!(caller.session(), SessionId::new("acme:2"));
    let blocking = super::super::embedder::Caller {
        follow: None,
        ..caller
    };
    *blocking.session.lock().unwrap() = SessionId::new("acme:1");
    assert_eq!(blocking.session(), SessionId::new("acme:1"));
}
