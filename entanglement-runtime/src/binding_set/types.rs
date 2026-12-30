//! The data a binding is declared and called with: its types, a call, a
//! handler's error.

use std::future::Future;
use std::pin::Pin;

use entanglement_core::SessionId;
use serde_json::Value;

/// A parameter's or a return value's type, as the model reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BindingType {
    String,
    /// A 64-bit integer.
    Int,
    /// A number; an integer argument is accepted.
    Float,
    Bool,
    /// An array of any values.
    List,
    /// An object (`#{key: value}`).
    Map,
    /// Any JSON value.
    Json,
    /// Nothing (`()`): a return type only.
    Null,
}

impl BindingType {
    /// Its name in a signature: `string`, `int`, `float`, `bool`, `list`,
    /// `map`, `json`, `null`.
    pub fn as_str(self) -> &'static str {
        match self {
            BindingType::String => "string",
            BindingType::Int => "int",
            BindingType::Float => "float",
            BindingType::Bool => "bool",
            BindingType::List => "list",
            BindingType::Map => "map",
            BindingType::Json => "json",
            BindingType::Null => "null",
        }
    }

    /// `value` as this type reads it: an integer for a `float` becomes
    /// one (`2` → `2.0`); anything else unchanged.
    pub(crate) fn coerce(self, value: Value) -> Value {
        match value.as_f64() {
            Some(n) if self == BindingType::Float && !value.is_f64() => Value::from(n),
            _ => value,
        }
    }

    /// Whether `value` is of this type.
    pub fn accepts(self, value: &Value) -> bool {
        match self {
            BindingType::String => value.is_string(),
            BindingType::Int => value.is_i64(),
            BindingType::Float => value.is_number(),
            BindingType::Bool => value.is_boolean(),
            BindingType::List => value.is_array(),
            BindingType::Map => value.is_object(),
            BindingType::Json => true,
            BindingType::Null => value.is_null(),
        }
    }
}

/// One declared parameter.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BindingParam {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: BindingType,
    /// One line on what it is; may be empty.
    pub doc: String,
}

/// One call as the handler receives it.
#[derive(Debug, Clone)]
pub struct BindingCall {
    /// The calling session, as of this call: a background run that
    /// followed its session's compaction (ADR-0241) names the successor —
    /// pure and graded calls alike; a blocking run never switches. Its
    /// prefix up to the first `:` is the tenant (ADR-0211).
    pub session: SessionId,
    /// The nested call's id, `<script call id>:script:<path>`: not unique
    /// per call — it names the script call and the binding, the same for
    /// every call of that binding in one run.
    pub request_id: String,
    /// The arguments by parameter name, each already of its declared type.
    pub args: serde_json::Map<String, Value>,
}

impl BindingCall {
    /// The session's tenant ([`SessionId::tenant`]).
    pub fn tenant(&self) -> Option<&str> {
        self.session.tenant()
    }

    /// One argument by name.
    pub fn arg(&self, name: &str) -> Option<&Value> {
        self.args.get(name)
    }
}

/// Why a handler failed — the script's `e.code`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingErrorCode {
    /// The arguments are wrong for what the handler does (`invalid`).
    Invalid,
    /// The embedder refuses this caller (`denied`).
    Denied,
    /// Anything else (`tool_error`).
    Failed,
}

impl BindingErrorCode {
    /// The script's `e.code` for it.
    pub fn as_str(self) -> &'static str {
        match self {
            BindingErrorCode::Invalid => "invalid",
            BindingErrorCode::Denied => "denied",
            BindingErrorCode::Failed => "tool_error",
        }
    }
}

/// A handler's failure: a catchable `Err(e)` in the script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingError {
    pub code: BindingErrorCode,
    pub message: String,
}

impl BindingError {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(BindingErrorCode::Invalid, message)
    }
    pub fn denied(message: impl Into<String>) -> Self {
        Self::new(BindingErrorCode::Denied, message)
    }
    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(BindingErrorCode::Failed, message)
    }
    fn new(code: BindingErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for BindingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for BindingError {}

impl From<anyhow::Error> for BindingError {
    /// An I/O failure with its context chain, as `tool_error`.
    fn from(e: anyhow::Error) -> Self {
        Self::failed(format!("{e:#}"))
    }
}

/// What a handler resolves to.
pub type BindingResult = Result<Value, BindingError>;

/// A boxed handler future.
pub type BindingFuture = Pin<Box<dyn Future<Output = BindingResult> + Send>>;
