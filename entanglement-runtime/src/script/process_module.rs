//! The `process` module (#1019): `rune-modules`' `process::Command` shape,
//! backed by the tool that declares a [`ScriptCommand`] — every command
//! runs as one call of that tool, graded on its shell-quoted command line
//! exactly like the model's own call would be.
//!
//! `let c = process::Command::new("git"); c.arg("status"); c.output().await`
//! (or `c.spawn()?.wait_with_output().await`) resolves to `Ok(Output)` with
//! `status.code()`/`status.success()` and the tool's text as `stdout`.
//! Deviations from `rune-modules`: nothing runs until `output`/`status`/
//! `wait*` is awaited (`spawn` only snapshots the command), `stdout` is the
//! tool's combined output as a string and `stderr` is empty, stdio piping and
//! `kill` do not exist, and `current_dir` is added.

use rune::runtime::Value;
use rune::{Any, ContextError, Module};

use super::bridge::Bridge;
use crate::host_ns::ScriptCommand;

#[derive(Any, Debug, Clone)]
#[rune(item = ::process)]
struct Command {
    program: String,
    args: Vec<String>,
    dir: Option<String>,
}

/// A spawned command — it runs when waited on.
#[derive(Any, Debug)]
#[rune(item = ::process)]
struct Child {
    command: Command,
}

#[derive(Any, Debug, Clone, Copy)]
#[rune(item = ::process)]
struct ExitStatus {
    code: Option<i64>,
    success: bool,
}

#[derive(Any, Debug)]
#[rune(item = ::process)]
struct Output {
    #[rune(get, copy)]
    status: ExitStatus,
    #[rune(get)]
    stdout: String,
    #[rune(get)]
    stderr: String,
}

/// The `process` module over `tool`.
pub(super) fn module(
    bridge: Bridge,
    tool: String,
    shape: ScriptCommand,
) -> Result<Module, ContextError> {
    let mut module = Module::with_crate("process")?;
    module.ty::<Command>()?;
    module.ty::<Child>()?;
    module.ty::<ExitStatus>()?;
    module.ty::<Output>()?;
    module
        .function("new", |program: &str| Command {
            program: program.to_string(),
            args: Vec::new(),
            dir: None,
        })
        .build_associated::<Command>()?;
    module
        .function("arg", |c: &mut Command, arg: &str| {
            c.args.push(arg.to_string())
        })
        .build_associated::<Command>()?;
    module
        .function("args", |c: &mut Command, args: Vec<Value>| {
            for arg in args {
                let arg: String = rune::from_value(arg)
                    .map_err(|_| "process: every argument must be a string".to_string())?;
                c.args.push(arg);
            }
            Ok::<(), String>(())
        })
        .build_associated::<Command>()?;
    module
        .function("current_dir", |c: &mut Command, dir: &str| {
            c.dir = Some(dir.to_string())
        })
        .build_associated::<Command>()?;
    module
        .function("spawn", |c: &Command| {
            Ok::<_, String>(Child { command: c.clone() })
        })
        .build_associated::<Command>()?;
    let run = Runner {
        bridge,
        tool,
        shape,
    };
    let r = run.clone();
    module
        .function("output", move |c: Command| r.clone().output(c))
        .build_associated::<Command>()?;
    let r = run.clone();
    module
        .function("status", move |c: Command| {
            let out = r.clone().output(c);
            async move { out.await.map(|o| o.status) }
        })
        .build_associated::<Command>()?;
    let r = run.clone();
    module
        .function("wait_with_output", move |child: Child| {
            r.clone().output(child.command)
        })
        .build_associated::<Child>()?;
    module
        .function("wait", move |child: Child| {
            let out = run.clone().output(child.command);
            async move { out.await.map(|o| o.status) }
        })
        .build_associated::<Child>()?;
    module
        .function("code", |s: &ExitStatus| s.code)
        .build_associated::<ExitStatus>()?;
    module
        .function("success", |s: &ExitStatus| s.success)
        .build_associated::<ExitStatus>()?;
    Ok(module)
}

#[derive(Clone)]
struct Runner {
    bridge: Bridge,
    tool: String,
    shape: ScriptCommand,
}

impl Runner {
    fn output(self, command: Command) -> impl std::future::Future<Output = Result<Output, String>> {
        let mut input = serde_json::Map::new();
        input.insert(self.shape.command_key.into(), command_line(&command).into());
        if let Some(dir) = command.dir {
            match self.shape.workdir_key {
                Some(key) => {
                    input.insert(key.into(), dir.into());
                }
                None => {
                    let err = Err("process: this host's command tool takes no current_dir".into());
                    return futures_ready(err);
                }
            }
        }
        if let Some(key) = self.shape.budget_key {
            input.insert(key.into(), self.bridge.remaining_secs().into());
        }
        futures_boxed(async move {
            let ran = self
                .bridge
                .run(&self.tool, None, serde_json::Value::Object(input))
                .await?;
            let code = ran.exit_code.map(i64::from);
            Ok(Output {
                status: ExitStatus {
                    code,
                    success: !ran.is_error && code.is_none_or(|c| c == 0),
                },
                stdout: ran.text,
                stderr: String::new(),
            })
        })
    }
}

type OutputFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Output, String>> + Send>>;

fn futures_ready(out: Result<Output, String>) -> OutputFuture {
    Box::pin(std::future::ready(out))
}

fn futures_boxed(
    fut: impl std::future::Future<Output = Result<Output, String>> + Send + 'static,
) -> OutputFuture {
    Box::pin(fut)
}

/// `command` as one POSIX shell line: each word quoted when it needs it.
fn command_line(command: &Command) -> String {
    std::iter::once(&command.program)
        .chain(&command.args)
        .map(|w| quote(w))
        .collect::<Vec<_>>()
        .join(" ")
}

fn quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./:=@%+,-".contains(c));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_quoted_only_when_they_need_it() {
        let c = Command {
            program: "git".into(),
            args: vec![
                "log".into(),
                "--format=%h %s".into(),
                "it's".into(),
                String::new(),
            ],
            dir: None,
        };
        assert_eq!(command_line(&c), r#"git log '--format=%h %s' 'it'\''s' ''"#);
    }
}
