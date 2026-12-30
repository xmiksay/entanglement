//! Script libraries (#1020, ADR-0271): named Rune source an embedder hands
//! the engine as data — a [`ScriptLibrary`] is a name, source text and an
//! optional description, never a compiled Rune type. A library's `pub fn`s
//! are called under its name, `pages::page_length("/x").await`, so two
//! libraries' same-named functions never meet. A library composes the
//! bindings (`mcp::…`, a host namespace, a tool binding) and other
//! libraries; only those binding calls are graded, at the dispatch seam
//! like a script's own — calling a library function is not.
//!
//! Where a session's libraries come from: the engine's **prelude**
//! ([`ScriptLibraries`], live — swap it and the next launch sees it) plus
//! the session's policy snapshot ([`crate::session_policy::SessionPolicy::
//! script_libraries`], re-read after a refresh); a session library
//! replaces a prelude one of the same name. Skills are descriptions only:
//! a file-based head supplies a skill's `lib.rn` as a library named after
//! the skill.
//!
//! A source must be fn-only ([`parse`]); one that is refused, or does not
//! compile in a run, is left out alone — logged with its name — never the
//! run or another library. A name must be a lowercase identifier and no
//! built-in module ([`check_name`]); a name a run's binding or host
//! namespace claims is left out of that run.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

use crate::session_policy::{PolicyContext, SessionPolicyResolver};

mod cache;
mod docs;
pub(crate) mod parse;

/// One named library as data.
#[derive(Clone, PartialEq, Eq)]
pub struct ScriptLibrary {
    /// What a script calls it by: `<name>::<fn>(…)`. See [`check_name`].
    pub name: String,
    /// Rune source holding only `fn` items.
    source: Arc<str>,
    /// The SHA-256 of `source`, taken once here: the parse cache's key, so
    /// no launch or listing hashes a source again.
    key: cache::Key,
    /// What `list_skills` says about it.
    pub description: Option<String>,
}

impl std::fmt::Debug for ScriptLibrary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptLibrary")
            .field("name", &self.name)
            .field("source", &self.source)
            .field("description", &self.description)
            .finish()
    }
}

impl ScriptLibrary {
    pub fn new(name: impl Into<String>, source: impl Into<Arc<str>>) -> Self {
        let source: Arc<str> = source.into();
        Self {
            name: name.into(),
            key: cache::key(&source),
            source,
            description: None,
        }
    }

    /// Its Rune source.
    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Check the name and the source as a launch would; `Ok` lists the
    /// public functions. For a head that wants to warn at load.
    pub fn check(&self) -> Result<Vec<LibraryFn>, String> {
        check_name(&self.name)?;
        let parsed = parse::parse(&self.source)?;
        Ok(listing(&self.name, &parsed))
    }
}

/// One public library function, as `list_skills` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryFn {
    /// `<library>::<fn>(<params>)`, `.await` appended for an `async fn`.
    pub signature: String,
    /// Its doc comment, comment leaders stripped; empty when none.
    pub doc: String,
}

fn listing(name: &str, parsed: &parse::Parsed) -> Vec<LibraryFn> {
    parsed
        .signatures(name)
        .into_iter()
        .map(|(signature, doc)| LibraryFn {
            signature,
            doc: doc.to_string(),
        })
        .collect()
}

/// Lowercase names a library may not take: the built-in script modules,
/// the conventional binding modules, and Rune's lowercase prelude names (a
/// module there would shadow `print`, `dbg`, …). `skill` is the 0.8
/// namespace (#1020): refused, so it never comes back as something else.
const RESERVED: &[&str] = &[
    "fs",
    "host",
    "args",
    "assert",
    "assert_eq",
    "assert_ne",
    "bool",
    "char",
    "clone",
    "dbg",
    "drop",
    "f64",
    "file",
    "format",
    "i64",
    "is_readable",
    "is_writable",
    "line",
    "panic",
    "print",
    "println",
    "stringify",
    "u64",
    "u8",
];

/// Whether `name` may name a library: a lowercase identifier (`a-z`,
/// `0-9`, `_`, starting with a letter) that is no Rune keyword and no
/// built-in module (`http`, `mcp`, `json`, `fs`, `process`, `skill`, …).
pub fn check_name(name: &str) -> Result<(), String> {
    let shaped = name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !shaped {
        return Err(format!(
            "script library `{name}`: a library name is a lowercase identifier \
             (a-z, 0-9, _; starting with a letter)"
        ));
    }
    if !crate::script_ident::is_ident(name) {
        return Err(format!(
            "script library `{name}`: the name is a Rune keyword"
        ));
    }
    if is_reserved(name) {
        return Err(format!(
            "script library `{name}`: the name is a built-in script module"
        ));
    }
    Ok(())
}

/// Whether `name` is a built-in script module or a name reserved beside
/// them — no library and no embedder binding set may take it.
pub(crate) fn is_reserved(name: &str) -> bool {
    crate::script::LIBRARY_MODULES.contains(&name) || RESERVED.contains(&name)
}

/// The engine's prelude: libraries every session gets, live — a
/// [`replace`][Self::replace] is seen by the next script launch and
/// listing. Cheap to clone; every clone is the same set.
#[derive(Clone, Default)]
pub struct ScriptLibraries {
    set: Arc<RwLock<Arc<[ScriptLibrary]>>>,
}

impl ScriptLibraries {
    /// `Err` on a bad name ([`check_name`]) or a name given twice. A
    /// source is checked at its first launch instead: a refused one drops
    /// only itself.
    pub fn new(libraries: Vec<ScriptLibrary>) -> anyhow::Result<Self> {
        let this = Self::default();
        this.replace(libraries)?;
        Ok(this)
    }

    /// Swap the whole set; on `Err` the old one stays.
    pub fn replace(&self, libraries: Vec<ScriptLibrary>) -> anyhow::Result<()> {
        let mut seen = BTreeSet::new();
        for lib in &libraries {
            check_name(&lib.name).map_err(anyhow::Error::msg)?;
            if !seen.insert(lib.name.as_str()) {
                anyhow::bail!("script library `{}` is given twice", lib.name);
            }
        }
        let mut set = self
            .set
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *set = libraries.into();
        Ok(())
    }

    pub fn get(&self) -> Arc<[ScriptLibrary]> {
        self.set
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// One library a run may compile in: checked, named.
#[derive(Clone)]
pub(crate) struct Library {
    pub name: String,
    pub description: Option<String>,
    pub parsed: Arc<parse::Parsed>,
}

impl Library {
    pub(crate) fn functions(&self) -> Vec<LibraryFn> {
        listing(&self.name, &self.parsed)
    }

    pub(crate) fn source(&self) -> &str {
        &self.parsed.source
    }

    /// A checked library, for tests: panics on a refused source.
    #[cfg(test)]
    pub(crate) fn for_test(name: &str, source: &str) -> Self {
        Self {
            name: name.into(),
            description: None,
            parsed: Arc::new(parse::parse(source).expect("a valid test library")),
        }
    }
}

/// The executor's view: the prelude and the parse cache.
#[derive(Clone, Default)]
pub(crate) struct Libraries {
    prelude: ScriptLibraries,
    cache: Arc<cache::Cache>,
}

impl Libraries {
    pub(crate) fn new(prelude: ScriptLibraries) -> Self {
        Self {
            prelude,
            cache: Arc::default(),
        }
    }

    /// A session's libraries now, name-sorted: the prelude, `session`'s
    /// replacing a same-named one, less any whose name `taken` holds (a
    /// binding or host namespace root) or whose source is refused.
    pub(crate) fn resolve(
        &self,
        session: &[ScriptLibrary],
        taken: &BTreeSet<String>,
    ) -> Vec<Library> {
        let prelude = self.prelude.get();
        let mut by_name: BTreeMap<&str, &ScriptLibrary> = BTreeMap::new();
        for lib in prelude.iter().chain(session) {
            by_name.insert(&lib.name, lib);
        }
        let mut out = Vec::new();
        for (name, lib) in by_name {
            if let Err(why) = check_name(name) {
                if crate::log_once::first(&format!("library-name\0{name}")) {
                    tracing::error!(library = name, "script library left out: {why}");
                }
                continue;
            }
            if taken.contains(name) {
                if crate::log_once::first(&format!("library-taken\0{name}")) {
                    tracing::warn!(
                        library = name,
                        "script library left out: a binding or host namespace owns `{name}::`"
                    );
                }
                continue;
            }
            match self.cache.get(&lib.key, &lib.source) {
                (Ok(parsed), _) => out.push(Library {
                    name: name.to_string(),
                    description: lib.description.clone(),
                    parsed,
                }),
                (Err(why), fresh) => {
                    if fresh {
                        tracing::warn!(library = name, "script library left out: {why}");
                    }
                }
            }
        }
        out
    }
}

/// `resolver` with every answer's badly named libraries dropped, and every
/// repeat of a name after its first (as the prelude refuses one given
/// twice) — each logged with its name — so a snapshot only ever holds
/// callable, distinct names.
pub(crate) fn sanitizing(resolver: SessionPolicyResolver) -> SessionPolicyResolver {
    Arc::new(move |ctx: &PolicyContext| {
        let mut policy = resolver(ctx);
        let mut seen = BTreeSet::new();
        policy.script_libraries.retain(|lib| {
            if let Err(why) = check_name(&lib.name) {
                tracing::error!(session = %ctx.session, "{why}; left out of the session policy");
                return false;
            }
            if !seen.insert(lib.name.clone()) {
                tracing::error!(
                    session = %ctx.session,
                    "script library `{}` is given twice; the later one is left out of the \
                     session policy",
                    lib.name
                );
                return false;
            }
            true
        });
        policy
    })
}

#[cfg(test)]
mod tests;
