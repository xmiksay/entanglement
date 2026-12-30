//! A binding call's failure as the script sees it (#1019): every binding
//! (`fs::…`, `process`, `http`, `mcp::…`, `skill`-reached tools, host
//! namespaces) resolves to `Err(script::Error)` — a value the script can
//! `match` on or `?` up, with `e.code` (one of [`Code`]'s names) and
//! `e.message`. A run limit (instruction budget, memory, wall clock) or a
//! `Stop` is no such value: it ends the run, and no script code runs after
//! it.

use rune::alloc::fmt::TryWrite;
use rune::runtime::{Formatter, VmResult};
use rune::{vm_write, Any, ContextError, Module};

/// Why a binding call failed — `e.code`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Code {
    /// The mode or a rule denied it, or nobody answered its card in time.
    Denied,
    /// A human rejected its card.
    Rejected,
    /// Bad arguments: a wrong type, input the tool's schema refuses, a
    /// tool this run cannot reach.
    Invalid,
    /// Cut off at the script's time budget mid-call — it may or may not
    /// have taken effect.
    Timeout,
    /// The tool ran and reported an error (an `http` non-2xx status
    /// among them).
    ToolError,
    /// The arguments are too big to hand to the host: a value over the
    /// copy cap, or too much input held by calls not yet awaited.
    TooLarge,
}

impl Code {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Code::Denied => "denied",
            Code::Rejected => "rejected",
            Code::Invalid => "invalid",
            Code::Timeout => "timeout",
            Code::ToolError => "tool_error",
            Code::TooLarge => "too_large",
        }
    }
}

/// `script::Error`: `code` and `message`; it displays as its message.
#[derive(Any, Debug, Clone, PartialEq, Eq)]
#[rune(item = ::script)]
pub(crate) struct Error {
    #[rune(get)]
    code: String,
    #[rune(get)]
    message: String,
}

impl Error {
    pub(crate) fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code: code.as_str().to_string(),
            message: message.into(),
        }
    }

    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::new(Code::Invalid, message)
    }

    pub(crate) fn message(&self) -> &str {
        &self.message
    }

    /// `e.code`, one of [`Code`]'s names.
    pub(crate) fn code_str(&self) -> &str {
        &self.code
    }

    #[cfg(test)]
    pub(crate) fn code(&self) -> Code {
        [
            Code::Denied,
            Code::Rejected,
            Code::Invalid,
            Code::Timeout,
            Code::ToolError,
            Code::TooLarge,
        ]
        .into_iter()
        .find(|c| c.as_str() == self.code)
        .expect("a known code")
    }

    #[rune::function(protocol = DISPLAY_FMT)]
    fn display(&self, f: &mut Formatter) -> VmResult<()> {
        vm_write!(f, "{}", self.message)
    }

    #[rune::function(protocol = DEBUG_FMT)]
    fn debug(&self, f: &mut Formatter) -> VmResult<()> {
        vm_write!(
            f,
            "Error {{ code: {:?}, message: {:?} }}",
            self.code,
            self.message
        )
    }
}

/// The `script` module: the [`Error`] type.
pub(super) fn module() -> Result<Module, ContextError> {
    let mut module = Module::with_crate("script")?;
    module.ty::<Error>()?;
    module.function_meta(Error::display)?;
    module.function_meta(Error::debug)?;
    Ok(module)
}
