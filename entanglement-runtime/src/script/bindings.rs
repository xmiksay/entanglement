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
use super::value::{checked, from_json, to_json};
use crate::tool_binding::{ScriptArg, ScriptBinding};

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

/// One call: marshal now (the arguments are the VM's, which never leave
/// its task) and count the copy as queued ([`Bridge::queue`]); send when
/// awaited.
fn call(
    bridge: &Bridge,
    tool: &str,
    binding: ScriptBinding,
    args: &[Value],
) -> impl Future<Output = Result<Value, Error>> {
    let input = marshal(binding, args).and_then(|json| bridge.queue(json));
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
/// (its `budget_key` is filled when the call is served). Every argument is
/// walked under [`super::value`]'s bounds first: a string shared many
/// times over is refused `too_large`, never copied out.
pub(super) fn marshal(binding: ScriptBinding, args: &[Value]) -> Result<serde_json::Value, Error> {
    let mut input = serde_json::Map::new();
    for ((key, kind), value) in binding.params.iter().zip(args) {
        let wrong =
            |what: &str| Error::invalid(format!("`{}`: `{key}` must be {what}", binding.path));
        let context = format!("`{}`: `{key}`: ", binding.path);
        checked(value).map_err(|e| e.into_error(&context))?;
        match kind {
            ScriptArg::Str => {
                let s: String = rune::from_value(value.clone()).map_err(|_| wrong("a string"))?;
                put(&mut input, binding, key, s.into())?;
            }
            ScriptArg::Int => {
                let n: i64 = rune::from_value(value.clone()).map_err(|_| wrong("an integer"))?;
                put(&mut input, binding, key, n.into())?;
            }
            ScriptArg::Bool => {
                let b: bool = rune::from_value(value.clone()).map_err(|_| wrong("a bool"))?;
                put(&mut input, binding, key, b.into())?;
            }
            ScriptArg::StrList => {
                let items = match to_json(value) {
                    Ok(serde_json::Value::Array(items)) => items,
                    Ok(_) => return Err(wrong("an array")),
                    Err(e) => return Err(e.into_error(&context)),
                };
                let items: Vec<serde_json::Value> = items
                    .into_iter()
                    .map(|v| match v {
                        serde_json::Value::String(s) => s.into(),
                        other => other.to_string().into(),
                    })
                    .collect();
                put(&mut input, binding, key, items.into())?;
            }
            ScriptArg::Map => {
                let map = match to_json(value) {
                    Ok(serde_json::Value::Object(map)) => map,
                    Ok(_) => return Err(wrong("an object (#{...})")),
                    Err(e) => return Err(e.into_error(&context)),
                };
                for (k, v) in map {
                    put(&mut input, binding, &k, v)?;
                }
            }
        }
    }
    Ok(serde_json::Value::Object(input))
}

/// Insert `key` once: a map's key and a positional parameter's — in either
/// order — must not overwrite each other silently.
fn put(
    input: &mut serde_json::Map<String, serde_json::Value>,
    binding: ScriptBinding,
    key: &str,
    value: serde_json::Value,
) -> Result<(), Error> {
    if input.contains_key(key) {
        return Err(Error::invalid(format!(
            "`{}`: `{key}` is set twice",
            binding.path
        )));
    }
    input.insert(key.to_string(), value);
    Ok(())
}
