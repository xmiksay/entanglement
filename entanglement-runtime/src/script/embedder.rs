//! The session's embedder binding sets (#1021, ADR-0272) as async
//! functions at their paths: `kb::page_read(path).await` checks each
//! positional argument against its declared type (a mismatch is an
//! `invalid` `Err`, and the call never leaves the script), then — for a
//! graded binding — sends the typed argument object across the [`Bridge`]
//! to the dispatch seam, where the [`BindingTool`] laid over the run's
//! registry runs the handler. A pure binding runs its handler right here.
//! Either way the handler's value comes back as a script value, its
//! [`BindingError`] as an `Err` with the handler's code.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use entanglement_core::SessionId;
use rune::runtime::Value;
use rune::{ContextError, Module};

use super::bridge::{Bridge, Queued};
use super::claims::Claims;
use super::failure::{Code, Error};
use super::value::{from_json, to_json};
use crate::binding_set::tool::{decode_error, BindingTool};
use crate::binding_set::{BindingCall, BindingError, BindingErrorCode, BindingFn, BindingSet};
use crate::binding_set::{BindingType, MAX_PARAMS};
use crate::tool_runner::SuccessorProbe;
use crate::tools::ToolRegistry;

/// One binding a run binds: its path and its function.
#[derive(Clone)]
pub(crate) struct Bound {
    pub path: String,
    pub function: Arc<BindingFn>,
}

/// Who a pure binding's handler is told is calling: the run's session at
/// call time — a background run first follows its session's compaction
/// (ADR-0241), as its next graded call would, so both name the successor.
#[derive(Clone)]
pub(crate) struct Caller {
    pub session: Arc<Mutex<SessionId>>,
    /// A detached run's successor lookup; `None` for a blocking run.
    pub follow: Option<SuccessorProbe>,
    pub request_id: String,
}

impl Caller {
    pub(super) fn session(&self) -> SessionId {
        let mut current = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(next) = self.follow.as_ref().and_then(|follow| follow(&current)) {
            *current = next;
        }
        current.clone()
    }
}

/// The functions of `sets` a run over `tools` binds (logged once per
/// path it skips): less a path that clashes with one `claims` holds
/// ([`Claims::clash`]), and a graded one whose path a registered tool
/// already names — replacing that tool would reroute its calls.
pub(crate) fn bindable(
    tools: &ToolRegistry,
    sets: &[Arc<BindingSet>],
    claims: &Claims,
) -> Vec<Bound> {
    let mut out = Vec::new();
    for set in sets {
        for function in set.functions() {
            let path = set.path_of(function);
            let why = match claims.clash(&path) {
                Some(other) => Some(format!("it clashes with the script binding `{other}`")),
                None if !function.is_pure() && tools.contains(&path) => {
                    Some("a registered tool has its name".to_string())
                }
                None => None,
            };
            if let Some(why) = why {
                if crate::log_once::first(&format!("binding-path\0{path}\0{why}")) {
                    tracing::warn!(%path, "embedder binding skipped: {why}");
                }
                continue;
            }
            out.push(Bound {
                path,
                function: function.clone(),
            });
        }
    }
    out
}

/// [`bindable`], with every graded binding laid over `tools` as its
/// [`BindingTool`].
pub(crate) fn bind(
    tools: &mut ToolRegistry,
    sets: &[Arc<BindingSet>],
    claims: &Claims,
) -> Vec<Bound> {
    let bound = bindable(tools, sets, claims);
    for b in bound.iter().filter(|b| !b.function.is_pure()) {
        tools.register_arc(Arc::new(BindingTool::new(
            b.path.clone(),
            b.function.clone(),
        )));
    }
    bound
}

/// One module per distinct module path, holding its bindings.
pub(super) fn modules(
    bridge: &Bridge,
    caller: &Caller,
    bound: &[Bound],
) -> Result<Vec<Module>, ContextError> {
    let mut by_module: BTreeMap<&str, Vec<(&str, &Bound)>> = BTreeMap::new();
    for b in bound {
        if let Some((module, name)) = b.path.rsplit_once("::") {
            by_module.entry(module).or_default().push((name, b));
        }
    }
    let mut out = Vec::new();
    for (path, fns) in by_module {
        let mut segments = path.split("::");
        let krate = segments.next().unwrap_or(path);
        let mut module = Module::with_crate_item(krate, segments)?;
        for (name, b) in fns {
            register(&mut module, name, bridge, caller, b)?;
        }
        out.push(module);
    }
    Ok(out)
}

/// Register one binding as `name`, typed by its parameter count.
fn register(
    module: &mut Module,
    name: &str,
    bridge: &Bridge,
    caller: &Caller,
    bound: &Bound,
) -> Result<(), ContextError> {
    let (b, c, d) = (bridge.clone(), caller.clone(), bound.clone());
    debug_assert!(bound.function.params().len() <= MAX_PARAMS);
    match bound.function.params().len() {
        0 => module
            .function(name, move || call(&b, &c, &d, &[]))
            .build()?,
        1 => module
            .function(name, move |v1: Value| call(&b, &c, &d, &[v1]))
            .build()?,
        2 => module
            .function(name, move |v1: Value, v2: Value| {
                call(&b, &c, &d, &[v1, v2])
            })
            .build()?,
        3 => module
            .function(name, move |v1: Value, v2: Value, v3: Value| {
                call(&b, &c, &d, &[v1, v2, v3])
            })
            .build()?,
        4 => module
            .function(name, move |v1: Value, v2: Value, v3: Value, v4: Value| {
                call(&b, &c, &d, &[v1, v2, v3, v4])
            })
            .build()?,
        _ => module
            .function(
                name,
                move |v1: Value, v2: Value, v3: Value, v4: Value, v5: Value| {
                    call(&b, &c, &d, &[v1, v2, v3, v4, v5])
                },
            )
            .build()?,
    };
    Ok(())
}

/// A call's typed arguments, ready for where it runs.
enum Prepared {
    Pure(serde_json::Map<String, serde_json::Value>),
    Seam(Queued),
}

/// One call: check and copy the arguments now (they are the VM's, which
/// never leave its task), run when awaited.
fn call(
    bridge: &Bridge,
    caller: &Caller,
    bound: &Bound,
    args: &[Value],
) -> impl Future<Output = Result<Value, Error>> {
    let pure = bound.function.is_pure();
    let prepared = marshal(bound, args).and_then(|map| {
        if pure {
            Ok(Prepared::Pure(map))
        } else {
            bridge
                .queue(serde_json::Value::Object(map))
                .map(Prepared::Seam)
        }
    });
    let (bridge, caller, bound) = (bridge.clone(), caller.clone(), bound.clone());
    async move {
        let path = &bound.path;
        let value = match prepared? {
            Prepared::Pure(args) => {
                let call = BindingCall {
                    session: caller.session(),
                    request_id: format!("{}:script:{path}", caller.request_id),
                    args,
                };
                bound.function.invoke(path, call).await.map_err(failed)?
            }
            Prepared::Seam(input) => {
                let ran = bridge.run(path, Some(path.clone()), input, None).await?;
                if ran.is_error {
                    return Err(match decode_error(&ran.text) {
                        Some(e) => failed(e),
                        None => Error::new(Code::ToolError, ran.text),
                    });
                }
                serde_json::from_str(&ran.text).map_err(|e| {
                    Error::new(
                        Code::ToolError,
                        format!("`{path}` returned malformed JSON: {e}"),
                    )
                })?
            }
        };
        from_json(&value).map_err(|e| Error::new(Code::ToolError, e))
    }
}

/// The handler's error as the script's.
fn failed(e: BindingError) -> Error {
    let code = match e.code {
        BindingErrorCode::Invalid => Code::Invalid,
        BindingErrorCode::Denied => Code::Denied,
        BindingErrorCode::Failed => Code::ToolError,
    };
    Error::new(code, e.message)
}

/// The argument object, keyed by parameter name, each value of its
/// declared type (an `int` given for a `float` becomes one).
fn marshal(
    bound: &Bound,
    args: &[Value],
) -> Result<serde_json::Map<String, serde_json::Value>, Error> {
    let mut out = serde_json::Map::new();
    for (param, value) in bound.function.params().iter().zip(args) {
        let context = format!("`{}`: `{}`: ", bound.path, param.name);
        let mut json = to_json(value).map_err(|e| e.into_error(&context))?;
        if param.ty == BindingType::Float {
            if let Some(n) = json.as_i64() {
                json = serde_json::Value::from(n as f64);
            }
        }
        if !param.ty.accepts(&json) {
            return Err(Error::invalid(format!(
                "`{}`: `{}` must be of type {}, not {}",
                bound.path,
                param.name,
                param.ty.as_str(),
                kind(&json)
            )));
        }
        out.insert(param.name.clone(), json);
    }
    Ok(out)
}

/// A JSON value's binding type name.
fn kind(json: &serde_json::Value) -> &'static str {
    match json {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "bool",
        serde_json::Value::Number(n) if n.is_i64() => "int",
        serde_json::Value::Number(n) if n.is_u64() => "an int beyond the i64 range",
        serde_json::Value::Number(_) => "float",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "list",
        serde_json::Value::Object(_) => "map",
    }
}
