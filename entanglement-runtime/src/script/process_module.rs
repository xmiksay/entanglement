//! The `process` module (#1019): `rune-modules`' `process::Command` shape,
//! backed by the tool that declares a [`ScriptCommand`] — every command
//! runs as one call of that tool, graded on its shell-quoted command line
//! exactly like the model's own call would be.
//!
//! `let c = process::Command::new("git"); c.arg("status"); c.output().await`
//! (or `c.spawn()?.wait_with_output().await`) resolves to `Ok(Output)` with
//! `status.code()`/`status.success()`, `stdout` and `stderr` — the
//! tool's [`crate::tools::ToolRun::streams`] (else its whole text is
//! `stdout`). Deviations from `rune-modules`: nothing runs until
//! `output`/`status`/`wait*` is awaited (`spawn` only snapshots the
//! command), `stdout`/`stderr` are strings (as the tool bounds them), stdio
//! piping and `kill` do not exist, and `current_dir` is added.

use rune::alloc::prelude::{TryClone, TryExtend};
use rune::alloc::{String as RuneString, Vec as RuneVec};
use rune::runtime::{Value, VmResult};
use rune::{vm_try, Any, ContextError, Module};

use super::bridge::Bridge;
use super::failure::Error;
use crate::tool_binding::ScriptCommand;
use crate::tools::Streams;

/// A command being built. Its words are Rune-allocated, under the run's
/// memory limit: copied out only when it runs, so a command kept (or
/// `spawn`ed many times) costs the host nothing.
#[derive(Any, Debug)]
#[rune(item = ::process)]
struct Command {
    program: RuneString,
    args: RuneVec<RuneString>,
    dir: Option<RuneString>,
    /// An `args` call had a non-string word: its `Err` is the script's to
    /// ignore, so the command must not run with the words it lacks.
    poisoned: bool,
}

impl Command {
    fn try_clone(&self) -> VmResult<Self> {
        VmResult::Ok(Self {
            program: vm_try!(self.program.try_clone()),
            args: vm_try!(self.args.try_clone()),
            dir: match &self.dir {
                Some(d) => Some(vm_try!(d.try_clone())),
                None => None,
            },
            poisoned: self.poisoned,
        })
    }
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

/// This module's types: they hold no script value, so a debug walk of one
/// never recurses (`super::value`).
pub(super) fn leaf_types() -> [rune::Hash; 4] {
    use rune::runtime::TypeHash;
    [Command::HASH, Child::HASH, ExitStatus::HASH, Output::HASH]
}

const NOT_A_STRING: &str = "process: every argument must be a string";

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
        .function("new", |program: &str| {
            VmResult::Ok(Command {
                program: vm_try!(RuneString::try_from(program)),
                args: RuneVec::new(),
                dir: None,
                poisoned: false,
            })
        })
        .build_associated::<Command>()?;
    module
        .function("arg", |c: &mut Command, arg: &str| {
            let arg = vm_try!(RuneString::try_from(arg));
            vm_try!(c.args.try_push(arg));
            VmResult::Ok(())
        })
        .build_associated::<Command>()?;
    module
        .function("args", |c: &mut Command, args: Vec<Value>| {
            // A bad word poisons the command: run without it, `git clean -n
            // <dir>` would be a bare `git`.
            let mut words = RuneVec::new();
            for arg in args {
                let Ok(word) = arg.borrow_ref::<RuneString>() else {
                    c.poisoned = true;
                    return VmResult::Ok(Err(Error::invalid(NOT_A_STRING)));
                };
                vm_try!(words.try_push(vm_try!(word.try_clone())));
            }
            vm_try!(c.args.try_extend(words));
            VmResult::Ok(Ok::<(), Error>(()))
        })
        .build_associated::<Command>()?;
    module
        .function("current_dir", |c: &mut Command, dir: &str| {
            c.dir = Some(vm_try!(RuneString::try_from(dir)));
            VmResult::Ok(())
        })
        .build_associated::<Command>()?;
    module
        .function("spawn", |c: &Command| {
            VmResult::Ok(Ok::<_, Error>(Child {
                command: vm_try!(c.try_clone()),
            }))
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
    fn output(self, command: Command) -> impl std::future::Future<Output = Result<Output, Error>> {
        if command.poisoned {
            return futures_ready(Err(Error::invalid(format!(
                "{NOT_A_STRING} — this command had a bad `args` call and does not run"
            ))));
        }
        let mut input = serde_json::Map::new();
        input.insert(self.shape.command_key.into(), command_line(&command).into());
        if let Some(dir) = &command.dir {
            match self.shape.workdir_key {
                Some(key) => {
                    input.insert(key.into(), dir.as_str().into());
                }
                None => {
                    let err = Err(Error::invalid(
                        "process: this host's command tool takes no current_dir",
                    ));
                    return futures_ready(err);
                }
            }
        }
        let input = self.bridge.queue(serde_json::Value::Object(input));
        futures_boxed(async move {
            let ran = self
                .bridge
                .run(&self.tool, None, input?, self.shape.budget_key)
                .await?;
            // The streams apart when the tool reports them; else its one
            // text is all `stdout`.
            let streams = ran.streams.unwrap_or(Streams {
                stdout: ran.text,
                stderr: String::new(),
            });
            let code = ran.exit_code.map(i64::from);
            Ok(Output {
                status: ExitStatus {
                    code,
                    success: success(ran.is_error, code),
                },
                stdout: streams.stdout,
                stderr: streams.stderr,
            })
        })
    }
}

/// Exit 0 and no tool error. No code — killed at its timeout or by a
/// signal — is no success, whatever the tool's error flag says.
fn success(is_error: bool, code: Option<i64>) -> bool {
    !is_error && code == Some(0)
}

type OutputFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Output, Error>> + Send>>;

fn futures_ready(out: Result<Output, Error>) -> OutputFuture {
    Box::pin(std::future::ready(out))
}

fn futures_boxed(
    fut: impl std::future::Future<Output = Result<Output, Error>> + Send + 'static,
) -> OutputFuture {
    Box::pin(fut)
}

/// `command` as one POSIX shell line: each word quoted when it needs it.
/// A program word with `=` is always quoted — bare, `FOO=x rm` is an
/// environment assignment that runs `rm`, not a program named `FOO=x`.
fn command_line(command: &Command) -> String {
    let program = if command.program.contains('=') {
        quote_always(&command.program)
    } else {
        quote(&command.program)
    };
    std::iter::once(program)
        .chain(command.args.iter().map(|w| quote(w.as_str())))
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
        quote_always(word)
    }
}

fn quote_always(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_killed_command_is_no_success() {
        assert!(success(false, Some(0)));
        assert!(!success(false, None), "killed at its timeout");
        assert!(!success(false, Some(1)));
        assert!(!success(true, Some(0)));
    }

    fn command(program: &str, args: &[&str]) -> Command {
        let mut words = RuneVec::new();
        for a in args {
            words.try_push(RuneString::try_from(*a).unwrap()).unwrap();
        }
        Command {
            program: RuneString::try_from(program).unwrap(),
            args: words,
            dir: None,
            poisoned: false,
        }
    }

    #[test]
    fn words_are_quoted_only_when_they_need_it() {
        let c = command("git", &["log", "--format=%h %s", "it's", ""]);
        assert_eq!(command_line(&c), r#"git log '--format=%h %s' 'it'\''s' ''"#);
    }

    /// A program word with `=` would be an environment assignment in front
    /// of the next word: quoted, it stays the program (an argument with
    /// `=` needs no quote).
    #[test]
    fn a_program_word_with_an_equals_sign_is_quoted() {
        let c = command("FOO=x", &["rm", "--opt=1"]);
        assert_eq!(command_line(&c), "'FOO=x' rm --opt=1");
    }
}
