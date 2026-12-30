//! Each registered tool's [`ScriptBinding`]s (#933, module paths since
//! #1019) as async functions at their module paths: `fs::write(p, c).await`
//! marshals its positional args into the tool's JSON input and sends it
//! across the [`Bridge`]. It resolves to `Ok(text)` (or the parsed JSON of a
//! [`ScriptBinding::json`] binding) and to `Err(why)` when the call was
//! refused or the tool failed.

use std::collections::BTreeMap;
use std::future::Future;

use rune::runtime::Value;
use rune::{ContextError, Module};

use super::bridge::Bridge;
use super::failure::{Code, Error};
use super::value::{from_json, to_json};
use crate::host_ns::{ScriptArg, ScriptBinding};

/// The most parameters a binding may declare.
pub(crate) const MAX_PARAMS: usize = 4;

/// One module per distinct module path, holding its bindings' functions.
/// `bindings` are pre-checked ([`super::spec::tool_bindings`]): valid paths,
/// at most [`MAX_PARAMS`] parameters, no duplicate path.
pub(super) fn modules(
    bridge: &Bridge,
    bindings: &[(String, ScriptBinding)],
) -> Result<Vec<Module>, ContextError> {
    let mut by_module: BTreeMap<&str, Vec<(&str, &String, ScriptBinding)>> = BTreeMap::new();
    for (tool, binding) in bindings {
        if let Some((module, name)) = binding.path.rsplit_once("::") {
            by_module
                .entry(module)
                .or_default()
                .push((name, tool, *binding));
        }
    }
    let mut out = Vec::new();
    for (path, fns) in by_module {
        let mut segments = path.split("::");
        let krate = segments.next().unwrap_or(path);
        let mut module = Module::with_crate_item(krate, segments)?;
        for (name, tool, binding) in fns {
            register(&mut module, name, bridge, tool, binding)?;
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
    tool: &str,
    binding: ScriptBinding,
) -> Result<(), ContextError> {
    let (b, t) = (bridge.clone(), tool.to_string());
    match binding.params.len() {
        0 => module
            .function(name, move || call(&b, &t, binding, &[]))
            .build()?,
        1 => module
            .function(name, move |a: Value| call(&b, &t, binding, &[a]))
            .build()?,
        2 => module
            .function(name, move |a: Value, c: Value| {
                call(&b, &t, binding, &[a, c])
            })
            .build()?,
        3 => module
            .function(name, move |a: Value, c: Value, d: Value| {
                call(&b, &t, binding, &[a, c, d])
            })
            .build()?,
        _ => module
            .function(name, move |a: Value, c: Value, d: Value, e: Value| {
                call(&b, &t, binding, &[a, c, d, e])
            })
            .build()?,
    };
    Ok(())
}

/// One call: marshal now (the arguments are the VM's), send when awaited.
fn call(
    bridge: &Bridge,
    tool: &str,
    binding: ScriptBinding,
    args: &[Value],
) -> impl Future<Output = Result<Value, Error>> {
    let input = marshal(binding, args).map_err(Error::invalid);
    let (bridge, tool) = (bridge.clone(), tool.to_string());
    async move {
        let text = bridge.call(&tool, None, input?, binding.budget_key).await?;
        if binding.json {
            let json: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
                Error::new(
                    Code::ToolError,
                    format!("`{}` returned malformed JSON: {e}", binding.path),
                )
            })?;
            from_json(&json).map_err(|e| Error::new(Code::ToolError, e))
        } else {
            rune::to_value(text).map_err(|e| Error::new(Code::ToolError, e.to_string()))
        }
    }
}

/// The tool's JSON input for `args`, keyed by the binding's parameters
/// (its `budget_key` is filled when the call is served).
pub(super) fn marshal(binding: ScriptBinding, args: &[Value]) -> Result<serde_json::Value, String> {
    let mut input = serde_json::Map::new();
    for ((key, kind), value) in binding.params.iter().zip(args) {
        let wrong = |what: &str| format!("`{}`: `{key}` must be {what}", binding.path);
        match kind {
            ScriptArg::Str => {
                let s: String = rune::from_value(value.clone()).map_err(|_| wrong("a string"))?;
                input.insert(key.to_string(), s.into());
            }
            ScriptArg::Int => {
                let n: i64 = rune::from_value(value.clone()).map_err(|_| wrong("an integer"))?;
                input.insert(key.to_string(), n.into());
            }
            ScriptArg::Bool => {
                let b: bool = rune::from_value(value.clone()).map_err(|_| wrong("a bool"))?;
                input.insert(key.to_string(), b.into());
            }
            ScriptArg::StrList => {
                let items = match to_json(value) {
                    Ok(serde_json::Value::Array(items)) => items,
                    Ok(_) => return Err(wrong("an array")),
                    Err(e) => return Err(format!("`{}`: `{key}`: {e}", binding.path)),
                };
                let items: Vec<serde_json::Value> = items
                    .into_iter()
                    .map(|v| match v {
                        serde_json::Value::String(s) => s.into(),
                        other => other.to_string().into(),
                    })
                    .collect();
                input.insert(key.to_string(), items.into());
            }
            ScriptArg::Map => {
                let map = match to_json(value) {
                    Ok(serde_json::Value::Object(map)) => map,
                    Ok(_) => return Err(wrong("an object (#{...})")),
                    Err(e) => return Err(format!("`{}`: `{key}`: {e}", binding.path)),
                };
                for (k, v) in map {
                    if input.contains_key(&k) {
                        return Err(format!("`{}`: `{k}` is set twice", binding.path));
                    }
                    input.insert(k, v);
                }
            }
        }
    }
    Ok(serde_json::Value::Object(input))
}
