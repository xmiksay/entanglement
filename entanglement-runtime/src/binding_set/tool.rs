//! A non-pure binding as a [`Tool`]: laid over a script run's registry
//! snapshot under its path (`kb::page_read`), so each call climbs the
//! dispatch seam like any binding — graded under the path and the declared
//! capabilities, validated against the schema its typed parameters make,
//! parked on a card, reported as a `NestedCall`. It is in no shared
//! registry, so no model call and no other session reaches it.
//!
//! The handler's answer rides the tool text: the JSON value, or — with
//! `is_error` — `{"code", "message"}`, which [`decode_error`] reads back
//! so the script's `Err` keeps the handler's code.

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use entanglement_core::SessionId;
use serde_json::{json, Value};

use super::{BindingCall, BindingError, BindingErrorCode, BindingFn, BindingType};
use crate::capability::Capability;
use crate::tools::{text_parts, ArgKind, PermissionScope, Tool, ToolRun};

pub(crate) struct BindingTool {
    path: String,
    function: Arc<BindingFn>,
}

impl BindingTool {
    pub(crate) fn new(path: String, function: Arc<BindingFn>) -> Self {
        Self { path, function }
    }
}

#[async_trait]
impl Tool for BindingTool {
    fn name(&self) -> Cow<'static, str> {
        Cow::Owned(self.path.clone())
    }

    fn description(&self) -> &str {
        &self.function.doc
    }

    fn schema(&self) -> Value {
        schema(self.function.params())
    }

    fn capabilities(&self) -> &'static [Capability] {
        self.function.capabilities
    }

    fn permission_scope(&self) -> PermissionScope {
        match self.function.scope_param {
            Some(_) => PermissionScope::arg(ArgKind::Text),
            None => PermissionScope::default(),
        }
    }

    fn permission_arg(&self, input: &str) -> Option<String> {
        let key = self.function.scope_param.as_deref()?;
        crate::path_grading::str_arg(input, key)
    }

    async fn run(&self, _input: &str) -> anyhow::Result<String> {
        anyhow::bail!("`{}` runs only with its calling session", self.path)
    }

    async fn run_with_meta(
        &self,
        session: &SessionId,
        request_id: &str,
        input: &str,
    ) -> anyhow::Result<ToolRun> {
        let result = match serde_json::from_str::<Value>(input) {
            Ok(Value::Object(args)) => {
                let call = BindingCall {
                    session: session.clone(),
                    request_id: request_id.to_string(),
                    args,
                };
                self.function.invoke(&self.path, call).await
            }
            _ => Err(BindingError::invalid(format!(
                "`{}`: the arguments are no object",
                self.path
            ))),
        };
        Ok(match result {
            Ok(value) => ToolRun::new(text_parts(value.to_string())),
            Err(e) => ToolRun {
                is_error: true,
                ..ToolRun::new(text_parts(encode_error(&e)))
            },
        })
    }
}

/// The JSON Schema `params` make: every one required, nothing else.
pub(crate) fn schema(params: &[super::BindingParam]) -> Value {
    let mut properties = serde_json::Map::new();
    for p in params {
        let mut prop = serde_json::Map::new();
        let ty = match p.ty {
            BindingType::String => Some("string"),
            BindingType::Int => Some("integer"),
            BindingType::Float => Some("number"),
            BindingType::Bool => Some("boolean"),
            BindingType::List => Some("array"),
            BindingType::Map => Some("object"),
            BindingType::Null => Some("null"),
            BindingType::Json => None,
        };
        if let Some(ty) = ty {
            prop.insert("type".into(), ty.into());
        }
        if !p.doc.is_empty() {
            prop.insert("description".into(), p.doc.clone().into());
        }
        properties.insert(p.name.clone(), Value::Object(prop));
    }
    let required: Vec<&str> = params.iter().map(|p| p.name.as_str()).collect();
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn encode_error(e: &BindingError) -> String {
    json!({ "code": e.code.as_str(), "message": e.message }).to_string()
}

/// A failed binding call's text back as the handler's error; `None` for
/// any other failure text (the seam's own, a registry error).
pub(crate) fn decode_error(text: &str) -> Option<BindingError> {
    let v: Value = serde_json::from_str(text).ok()?;
    let message = v.get("message")?.as_str()?.to_string();
    let code = match v.get("code")?.as_str()? {
        "invalid" => BindingErrorCode::Invalid,
        "denied" => BindingErrorCode::Denied,
        "tool_error" => BindingErrorCode::Failed,
        _ => return None,
    };
    Some(BindingError { code, message })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binding_set::BindingFn;

    fn tool(f: BindingFn) -> BindingTool {
        BindingTool::new(format!("kb::{}", f.name()), Arc::new(f))
    }

    #[test]
    fn the_schema_requires_every_typed_param_and_nothing_else() {
        let f = BindingFn::new("edit", |_| async { Ok(Value::Null) })
            .param("path", BindingType::String, "where")
            .param("n", BindingType::Int, "")
            .param("meta", BindingType::Json, "");
        assert_eq!(
            tool(f).schema(),
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "where"},
                    "n": {"type": "integer"},
                    "meta": {},
                },
                "required": ["path", "n", "meta"],
                "additionalProperties": false,
            })
        );
    }

    #[tokio::test]
    async fn a_handler_error_keeps_its_code_and_a_value_its_type() {
        let s = SessionId::new("acme:1");
        let f = BindingFn::new("who", |call: BindingCall| async move {
            match call.arg("deny").and_then(Value::as_bool) {
                Some(true) => Err(BindingError::denied("not for you")),
                _ => Ok(json!({ "tenant": call.tenant() })),
            }
        })
        .param("deny", BindingType::Bool, "")
        .returns(BindingType::Map);
        let t = tool(f);
        let ok = t.run_with_meta(&s, "r", r#"{"deny":false}"#).await.unwrap();
        assert!(!ok.is_error);
        assert_eq!(
            entanglement_core::content_text(&ok.content),
            r#"{"tenant":"acme"}"#
        );
        let err = t.run_with_meta(&s, "r", r#"{"deny":true}"#).await.unwrap();
        assert!(err.is_error);
        let back = decode_error(&entanglement_core::content_text(&err.content)).unwrap();
        assert_eq!(back, BindingError::denied("not for you"));
        assert!(decode_error("tool `x` failed: boom").is_none());
    }

    #[tokio::test]
    async fn a_value_of_another_type_than_declared_is_a_tool_error() {
        let f = BindingFn::new("n", |_| async { Ok(json!("text")) }).returns(BindingType::Int);
        let run = tool(f)
            .run_with_meta(&SessionId::new("s"), "r", "{}")
            .await
            .unwrap();
        let e = decode_error(&entanglement_core::content_text(&run.content)).unwrap();
        assert_eq!(e.code, BindingErrorCode::Failed);
        assert!(e.message.contains("no int"), "{}", e.message);
    }

    /// An integer returned for a `float` is one, as an argument is: the
    /// script reads `1.0`, never an int.
    #[tokio::test]
    async fn an_int_returned_for_a_float_becomes_one() {
        for n in [json!(3), json!(u64::MAX)] {
            let f = BindingFn::new("n", move |_| {
                let n = n.clone();
                async move { Ok(n) }
            })
            .returns(BindingType::Float);
            let run = tool(f)
                .run_with_meta(&SessionId::new("s"), "r", "{}")
                .await
                .unwrap();
            let text = entanglement_core::content_text(&run.content);
            let back: Value = serde_json::from_str(&text).unwrap();
            assert!(back.is_f64(), "{text}");
        }
    }

    #[test]
    fn a_scope_param_is_the_rule_argument() {
        let f = BindingFn::new("edit", |_| async { Ok(Value::Null) })
            .param("path", BindingType::String, "")
            .scope_param("path");
        let t = tool(f);
        assert_eq!(t.permission_scope().arg, ArgKind::Text);
        assert_eq!(
            t.permission_arg(r#"{"path":"a/b"}"#).as_deref(),
            Some("a/b")
        );
    }
}
