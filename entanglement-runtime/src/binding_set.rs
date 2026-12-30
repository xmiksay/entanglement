//! Embedder script bindings (#1021, ADR-0272): the base set of global
//! functions a `script` run calls, supplied by the embedder as Rust — a
//! [`BindingSet`] is a module path (`kb`) and its [`BindingFn`]s, each with a
//! typed, language-neutral signature ([`BindingType`]), doc text, examples
//! and an async handler that may reach embedder state (a DB pool captured in
//! the closure). A script calls `kb::page_read("/x").await`.
//!
//! Every call of a non-[pure](BindingFn::pure) binding climbs the **same
//! dispatch seam** as a direct tool call: graded under its path
//! (`kb::page_read`) and its declared capabilities by the mode's rules and
//! the `PermissionResolver`, parked on an approval card when it asks,
//! reported as a `NestedCall`. The handler gets the calling session
//! ([`BindingCall::session`], whose prefix is the tenant). A pure binding
//! runs in the script directly: listed like the others, never graded, never
//! parked. Bad arguments and a handler's [`BindingError`] are a catchable
//! `Err(e)` with `e.code` (`invalid`, `denied`, `tool_error`).
//!
//! Which sets a session gets: the engine's [`BindingSets`] and its default
//! selection, narrowed or widened per session by the policy snapshot's
//! [`binding_sets`](crate::session_policy::SessionPolicy::binding_sets).
//! The advertised `script` spec never lists them — it stays one for every
//! session — `list_skills` does, with their docs ([`BindingSetDoc`]).
//!
//! No Rune type appears here: the API is data and Rust closures, so it is
//! stable across Rune upgrades.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;

use crate::capability::Capability;

mod docs;
mod inert;
mod sets;
pub(crate) mod tool;
mod types;

pub(crate) use docs::listing;
pub use docs::{BindingFnDoc, BindingSetDoc};
pub(crate) use inert::warn_inert_rules;
pub use sets::BindingSets;
pub use types::{
    BindingCall, BindingError, BindingErrorCode, BindingFuture, BindingParam, BindingResult,
    BindingType,
};

/// The most parameters a binding may declare: a script function has a
/// fixed arity (no overloading) and the engine binds at most five; take a
/// trailing [`BindingType::Map`] for optional ones.
pub const MAX_PARAMS: usize = 5;

type Handler = Arc<dyn Fn(BindingCall) -> BindingFuture + Send + Sync>;

/// One function of a set: its signature, docs, posture and handler.
#[derive(Clone)]
pub struct BindingFn {
    name: String,
    params: Vec<BindingParam>,
    returns: BindingType,
    doc: String,
    examples: Vec<String>,
    pure: bool,
    capabilities: &'static [Capability],
    // Set by `capabilities()`: grading posture declared on a pure binding
    // would silently never apply, so `check` refuses the combination.
    capabilities_declared: bool,
    scope_param: Option<String>,
    handler: Handler,
}

impl std::fmt::Debug for BindingFn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BindingFn")
            .field("name", &self.name)
            .field("params", &self.params)
            .field("returns", &self.returns)
            .field("pure", &self.pure)
            .finish_non_exhaustive()
    }
}

impl BindingFn {
    /// `name` (a lowercase identifier) served by `handler`. Defaults: no
    /// parameters, returns [`BindingType::Json`], graded as
    /// [`Capability::Write`] — the fail-closed answer a read-only mode
    /// refuses until it is declared [`Read`](Capability::Read).
    ///
    /// A binding call happens inside a `script` run, and the launch is
    /// graded first, as `read` + `write` + `exec`: the built-in `research`
    /// and `plan` modes refuse every launch (ADR-0228), and so does an
    /// agent whose `disallowed_tools` names `write` or `exec`. Declaring a
    /// binding `Read` matters only under a mode that allows the launch but
    /// not the `write` class (`build` and `auto` allow both) — e.g. a
    /// custom `ModeTable` mode `default: deny`, `allow: [read, script]`.
    pub fn new<F, Fut>(name: impl Into<String>, handler: F) -> Self
    where
        F: Fn(BindingCall) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = BindingResult> + Send + 'static,
    {
        Self {
            name: name.into(),
            params: Vec::new(),
            returns: BindingType::Json,
            doc: String::new(),
            examples: Vec::new(),
            pure: false,
            capabilities: &[Capability::Write],
            capabilities_declared: false,
            scope_param: None,
            handler: Arc::new(move |call| Box::pin(handler(call))),
        }
    }

    /// The next positional parameter.
    pub fn param(
        mut self,
        name: impl Into<String>,
        ty: BindingType,
        doc: impl Into<String>,
    ) -> Self {
        self.params.push(BindingParam {
            name: name.into(),
            ty,
            doc: doc.into(),
        });
        self
    }

    /// The return type; a handler value of another type is a `tool_error`.
    pub fn returns(mut self, ty: BindingType) -> Self {
        self.returns = ty;
        self
    }

    /// What it does, for the listing.
    pub fn doc(mut self, text: impl Into<String>) -> Self {
        self.doc = text.into();
        self
    }

    /// One example call, as script source.
    pub fn example(mut self, source: impl Into<String>) -> Self {
        self.examples.push(source.into());
        self
    }

    /// A pure helper: no I/O, so it is run in the script directly — never
    /// graded, never parked, no `NestedCall`. It cannot also declare
    /// [`capabilities`](Self::capabilities) or a
    /// [`scope_param`](Self::scope_param) — declaring the set refuses that.
    pub fn pure(mut self) -> Self {
        self.pure = true;
        self
    }

    /// What the mode's class rules (`read`/`write`/`exec`) grade it as.
    pub fn capabilities(mut self, capabilities: &'static [Capability]) -> Self {
        self.capabilities = capabilities;
        self.capabilities_declared = true;
        self
    }

    /// The `string` parameter a `<path>(pattern)` rule and an `Always`
    /// grant key on (`kb::page_edit(private/*)`). Default: none — only the
    /// path's bare rules apply.
    pub fn scope_param(mut self, name: impl Into<String>) -> Self {
        self.scope_param = Some(name.into());
        self
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn is_pure(&self) -> bool {
        self.pure
    }

    pub(crate) fn params(&self) -> &[BindingParam] {
        &self.params
    }

    /// Run the handler on `call` and check its value's declared type — an
    /// integer returned for a `float` becomes one, as an argument does.
    pub(crate) async fn invoke(&self, path: &str, call: BindingCall) -> BindingResult {
        let value = self.returns.coerce((self.handler)(call).await?);
        if !self.returns.accepts(&value) {
            return Err(BindingError::failed(format!(
                "`{path}` returned a value that is no {}",
                self.returns.as_str()
            )));
        }
        Ok(value)
    }

    /// Why it cannot be declared, if it cannot.
    fn check(&self) -> Result<(), String> {
        if !is_lower_ident(&self.name) {
            return Err("a function name is a lowercase identifier".into());
        }
        if self.params.len() > MAX_PARAMS {
            return Err(format!("more than {MAX_PARAMS} parameters"));
        }
        let mut seen = BTreeSet::new();
        for p in &self.params {
            if !is_lower_ident(&p.name) || !seen.insert(p.name.as_str()) {
                return Err(format!(
                    "parameter `{}`: a distinct lowercase identifier",
                    p.name
                ));
            }
            if p.ty == BindingType::Null {
                return Err(format!(
                    "parameter `{}`: `null` is a return type only",
                    p.name
                ));
            }
        }
        if let Some(scope) = &self.scope_param {
            let string = self
                .params
                .iter()
                .any(|p| &p.name == scope && p.ty == BindingType::String);
            if !string {
                return Err(format!(
                    "scope parameter `{scope}` is no `string` parameter"
                ));
            }
        }
        if self.pure && (self.capabilities_declared || self.scope_param.is_some()) {
            return Err("a pure binding is never graded: no capabilities or scope_param".into());
        }
        let gradable = [Capability::Read, Capability::Write, Capability::Exec];
        if self.capabilities.is_empty() || !self.capabilities.iter().all(|c| gradable.contains(c)) {
            return Err("capabilities: one or more of read, write, exec".into());
        }
        Ok(())
    }
}

/// One embedder module of bindings, called `<name>::<fn>(…)`.
#[derive(Debug, Clone)]
pub struct BindingSet {
    name: String,
    description: String,
    functions: Vec<Arc<BindingFn>>,
}

impl BindingSet {
    /// `name` is its module path — `kb`, or `kb::admin` — of lowercase
    /// identifiers, its root no built-in script module (`http`, `mcp`,
    /// `json`, `fs`, `process`, …).
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            functions: Vec::new(),
        }
    }

    pub fn function(mut self, function: BindingFn) -> Self {
        self.functions.push(Arc::new(function));
        self
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn functions(&self) -> &[Arc<BindingFn>] {
        &self.functions
    }

    /// The set as plain data — what `list_skills` renders and a guide
    /// skill (#1022) can be generated from.
    pub fn describe(&self) -> BindingSetDoc {
        docs::describe(self)
    }

    /// A function's script path.
    pub(crate) fn path_of(&self, function: &BindingFn) -> String {
        format!("{}::{}", self.name, function.name)
    }

    fn check(&self) -> anyhow::Result<()> {
        let segments: Vec<&str> = self.name.split("::").collect();
        let root = segments[0];
        if !segments.iter().all(|s| is_lower_ident(s)) || crate::script_library::is_reserved(root) {
            anyhow::bail!(
                "binding set `{}`: a module path of lowercase identifiers whose root is no \
                 built-in script module",
                self.name
            );
        }
        let mut seen = BTreeSet::new();
        for f in &self.functions {
            if let Err(why) = f.check() {
                anyhow::bail!("binding `{}`: {why}", self.path_of(f));
            }
            if !seen.insert(f.name.as_str()) {
                anyhow::bail!("binding `{}` is declared twice", self.path_of(f));
            }
        }
        Ok(())
    }
}

/// `a-z`, `0-9`, `_`, a letter first, and no Rune keyword.
fn is_lower_ident(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && crate::script_ident::is_ident(s)
}

#[cfg(test)]
mod tests;
