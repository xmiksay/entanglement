use entanglement_core::SessionId;
use serde_json::{json, Value};

use super::*;

fn f(name: &str) -> BindingFn {
    BindingFn::new(name, |_| async { Ok(Value::Null) })
}

fn set(name: &str, fns: Vec<BindingFn>) -> BindingSet {
    fns.into_iter()
        .fold(BindingSet::new(name, ""), BindingSet::function)
}

fn refused(sets: Vec<BindingSet>) -> String {
    BindingSets::new(sets).unwrap_err().to_string()
}

#[test]
fn types_accept_their_json_values() {
    assert!(BindingType::Int.accepts(&json!(3)));
    assert!(BindingType::Int.accepts(&json!(i64::MAX)));
    // A script int is an i64: a larger u64 is no `int`.
    assert!(!BindingType::Int.accepts(&json!(u64::MAX)));
    assert!(!BindingType::Int.accepts(&json!(i64::MAX as u64 + 1)));
    assert!(!BindingType::Int.accepts(&json!(3.5)));
    assert!(BindingType::Float.accepts(&json!(3)));
    assert!(BindingType::Map.accepts(&json!({})));
    assert!(!BindingType::List.accepts(&json!({})));
    assert!(BindingType::Json.accepts(&json!(null)));
    assert!(BindingType::Null.accepts(&json!(null)));
    assert_eq!(serde_json::to_value(BindingType::Float).unwrap(), "float");
}

#[test]
fn only_a_float_coerces_an_integer() {
    assert!(BindingType::Float.coerce(json!(2)).is_f64());
    assert!(BindingType::Float.coerce(json!(u64::MAX)).is_f64());
    assert_eq!(BindingType::Float.coerce(json!(2.5)), json!(2.5));
    assert_eq!(BindingType::Int.coerce(json!(2)), json!(2));
    assert_eq!(BindingType::Json.coerce(json!(2)), json!(2));
    assert_eq!(BindingType::Float.coerce(json!("2")), json!("2"));
}

#[test]
fn bad_names_and_signatures_are_refused() {
    assert!(refused(vec![set("KB", vec![])]).contains("lowercase identifiers"));
    assert!(refused(vec![set("json", vec![])]).contains("built-in"));
    assert!(refused(vec![set("http::x", vec![])]).contains("built-in"));
    assert!(refused(vec![set("kb::", vec![])]).contains("lowercase"));
    assert!(refused(vec![set("kb", vec![f("match")])]).contains("lowercase identifier"));
    assert!(refused(vec![set("kb", vec![f("a"), f("a")])]).contains("twice"));
    let many = (0..=MAX_PARAMS).fold(f("a"), |f, i| {
        f.param(format!("p{i}"), BindingType::Int, "")
    });
    assert!(refused(vec![set("kb", vec![many])]).contains("parameters"));
    let dup = f("a")
        .param("x", BindingType::Int, "")
        .param("x", BindingType::Int, "");
    assert!(refused(vec![set("kb", vec![dup])]).contains("`x`"));
    let null = f("a").param("x", BindingType::Null, "");
    assert!(refused(vec![set("kb", vec![null])]).contains("return type only"));
    let scope = f("a").param("n", BindingType::Int, "").scope_param("n");
    assert!(refused(vec![set("kb", vec![scope])]).contains("scope parameter"));
    let control = f("a").capabilities(&[Capability::Control]);
    assert!(refused(vec![set("kb", vec![control])]).contains("capabilities"));
    let pure_write = f("a").capabilities(&[Capability::Write]).pure();
    assert!(refused(vec![set("kb", vec![pure_write])]).contains("never graded"));
    let pure_scoped = f("a")
        .param("p", BindingType::String, "")
        .scope_param("p")
        .pure();
    assert!(refused(vec![set("kb", vec![pure_scoped])]).contains("never graded"));
    assert!(refused(vec![set("kb", vec![]), set("kb", vec![])]).contains("twice"));
    let clash = vec![set("kb", vec![f("admin")]), set("kb::admin", vec![f("x")])];
    assert!(refused(clash).contains("at or under the function `kb::admin`"));
    let under = vec![
        set("kb", vec![f("admin")]),
        set("kb::admin::deep", vec![f("x")]),
    ];
    assert!(refused(under).contains("at or under the function `kb::admin`"));
    // A sibling module whose name merely starts the same is no clash.
    let sibling = vec![
        set("kb", vec![f("admin")]),
        set("kb::administer", vec![f("x")]),
    ];
    assert!(BindingSets::new(sibling).is_ok());
}

#[test]
fn selection_is_the_policy_s_else_the_defaults_and_skips_unknown_names() {
    let sets = BindingSets::new(vec![set("kb", vec![f("a")]), set("crm", vec![f("b")])]).unwrap();
    let names = |picked: Vec<Arc<BindingSet>>| {
        picked
            .iter()
            .map(|s| s.name().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(sets.select(None)), ["crm", "kb"]);
    let chosen = vec!["kb".to_string(), "nope".to_string(), "kb".to_string()];
    assert_eq!(names(sets.select(Some(&chosen))), ["kb"]);
    assert!(sets.select(Some(&[])).is_empty());
    let narrowed = sets.clone().with_defaults(&["crm"]).unwrap();
    assert_eq!(names(narrowed.select(None)), ["crm"]);
    assert!(sets.with_defaults(&["nope"]).is_err());
}

#[test]
fn every_set_s_root_is_taken() {
    let sets = BindingSets::new(vec![set("kb::admin", vec![f("a")]), set("crm", vec![])]).unwrap();
    let mut roots: Vec<String> = sets.roots().collect();
    roots.sort();
    assert_eq!(roots, ["crm", "kb"]);
}

#[test]
fn a_call_knows_its_tenant() {
    let call = |id: &str| BindingCall {
        session: SessionId::new(id),
        request_id: "r".into(),
        args: serde_json::Map::new(),
    };
    assert_eq!(call("acme:s-1").tenant(), Some("acme"));
    assert_eq!(call("s-1").tenant(), None);
}

#[test]
fn an_anyhow_error_is_a_tool_error_with_its_context() {
    let e: BindingError = anyhow::anyhow!("refused")
        .context("reading the page")
        .into();
    assert_eq!(e.code.as_str(), "tool_error");
    assert_eq!(e.message, "reading the page: refused");
}
