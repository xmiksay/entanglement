//! Runs a model-authored Rune script (the `script` tool's language, #1019)
//! against stub async `mcp::<server>::<tool>` functions, recording every
//! call it makes — the most faithful check that a script would actually
//! reach the tool (syntax, namespace, map literal, `.await`).

use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll, Waker};

use rune::termcolor::Buffer;
use rune::{Context, Diagnostics, Module, Options, Source, Sources, Value, Vm};
use serde_json::Value as Json;

use super::tasks::{stub, Observed, SERVERS};

type Shared = Arc<Mutex<Vec<Observed>>>;

/// `Ok(result text)` as the tool result the model would read, or the script
/// error text. `observed` receives every stub call in order either way.
pub fn run_script(script: &str, observed: &mut Vec<Observed>) -> Result<String, String> {
    let calls: Shared = Arc::new(Mutex::new(Vec::new()));
    let prints = Arc::new(Mutex::new(String::new()));
    let result = eval(script, &calls, &prints);
    observed.extend(calls.lock().map(|c| c.clone()).unwrap_or_default());
    let printed = prints.lock().map(|p| p.clone()).unwrap_or_default();
    match result {
        Ok(value) => Ok(format!("{printed}{value}").trim().to_string()),
        Err(e) => Err(format!("{printed}script error: {e}").trim().to_string()),
    }
}

fn eval(script: &str, calls: &Shared, prints: &Arc<Mutex<String>>) -> Result<String, String> {
    let mut ctx = Context::with_config(false).map_err(|e| e.to_string())?;
    let mut io = Module::with_crate_item("std", ["io"]).map_err(|e| e.to_string())?;
    let (p1, p2) = (prints.clone(), prints.clone());
    io.function("print", move |s: &str| p1.lock().unwrap().push_str(s))
        .build()
        .map_err(|e| e.to_string())?;
    io.function("println", move |s: &str| {
        let mut p = p2.lock().unwrap();
        p.push_str(s);
        p.push('\n');
    })
    .build()
    .map_err(|e| e.to_string())?;
    ctx.install(io).map_err(|e| e.to_string())?;
    ctx.install(rune_modules_json()?)
        .map_err(|e| e.to_string())?;
    for server in SERVERS {
        let mut module =
            Module::with_crate_item("mcp", [server.name]).map_err(|e| e.to_string())?;
        for tool in server.tools {
            let (srv, name, c) = (server.name, tool.name, calls.clone());
            module
                .function(name, move |args: Value| {
                    // A script may pass the arguments as a JSON string instead of a map.
                    let args = match serde_json::to_value(&args) {
                        Ok(Json::String(s)) => serde_json::from_str(&s).unwrap_or(Json::String(s)),
                        Ok(v) => v,
                        Err(_) => Json::Null,
                    };
                    let out = call(&c, srv, name, args);
                    async move { Ok::<_, String>(out) }
                })
                .build()
                .map_err(|e| e.to_string())?;
        }
        ctx.install(module).map_err(|e| e.to_string())?;
    }
    let mut sources = Sources::new();
    sources
        .insert(Source::new("script", script).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let mut diagnostics = Diagnostics::without_warnings();
    let mut options = Options::default();
    options.script(true);
    let unit = rune::prepare(&mut sources)
        .with_context(&ctx)
        .with_diagnostics(&mut diagnostics)
        .with_options(&options)
        .build();
    let unit = match unit {
        Ok(unit) if !diagnostics.has_error() => Arc::new(unit),
        _ => {
            let mut out = Buffer::no_color();
            let _ = diagnostics.emit(&mut out, &sources);
            return Err(String::from_utf8_lossy(out.as_slice()).trim().to_string());
        }
    };
    let runtime = Arc::new(ctx.runtime().map_err(|e| e.to_string())?);
    let mut vm = Vm::new(runtime, unit);
    let value = {
        let mut execution = vm
            .execute(rune::Hash::EMPTY, ())
            .map_err(|e| e.to_string())?;
        run_ready(execution.async_complete())?
    };
    Ok(match serde_json::to_value(&value) {
        Ok(Json::Null) => String::new(),
        Ok(v) => format!("=> {v}"),
        Err(_) => vm.with(|| format!("=> {value:?}")),
    })
}

/// The `json` module the real script tool has.
fn rune_modules_json() -> Result<Module, String> {
    let mut module = Module::with_crate("json").map_err(|e| e.to_string())?;
    module
        .function("from_string", |s: &str| {
            serde_json::from_str::<Value>(s).map_err(|e| e.to_string())
        })
        .build()
        .map_err(|e| e.to_string())?;
    module
        .function("to_string", |v: Value| {
            serde_json::to_string(&v).map_err(|e| e.to_string())
        })
        .build()
        .map_err(|e| e.to_string())?;
    Ok(module)
}

/// Drive a future whose every await is ready at once — the stubs never
/// pend, so one poll per step suffices.
fn run_ready<T>(fut: impl Future<Output = rune::runtime::VmResult<T>>) -> Result<T, String> {
    let mut fut = pin!(fut);
    let mut cx = TaskContext::from_waker(Waker::noop());
    for _ in 0..1_000_000 {
        if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
            return out.into_result().map_err(|e| e.to_string());
        }
    }
    Err("the script never finished".to_string())
}

fn call(calls: &Shared, server: &'static str, tool: &'static str, args: Json) -> String {
    let out = stub(server, tool, &args);
    if let Ok(mut c) = calls.lock() {
        c.push(Observed {
            server: server.into(),
            tool: tool.into(),
            args,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stub runs offline: a model-shaped script reaches the stub tool,
    /// and a broken one reports a compile error, not a panic.
    #[test]
    fn a_script_reaches_the_stub_and_records_the_call() {
        let mut observed = Vec::new();
        let out = run_script(
            r#"let w = mcp::weather::get_weather(#{city: "Prague"}).await?; println(w); 1"#,
            &mut observed,
        )
        .unwrap();
        assert!(out.ends_with("=> 1"), "{out}");
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].tool, "get_weather");
        assert_eq!(observed[0].args["city"], "Prague");
        assert!(run_script("let x = ;", &mut Vec::new()).is_err());
    }
}
