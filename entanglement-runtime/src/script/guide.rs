//! The scripting guide as data (#1022): the long-form `script` skill —
//! the language, async calls and errors, `script` vs `path` + `args`,
//! launch grading and mid-script approvals, the built-in modules and their
//! deviations from `rune-modules`, background runs, output and limits —
//! as a [`SkillMeta`] an embedder registers (or overrides) like any other
//! skill. The runtime registers no skill itself: with the
//! [`script`](crate::EngineBuilder::script) knob off, an embedder registers
//! no guide either (#1029).
//!
//! It describes only what the host binds: [`ScriptGuide`] says which
//! capability sections apply, so a host without `http`, a command tool or
//! module bindings gets no section about them. The library binds no file or
//! process function of its own (#933), so the guide never names a host
//! tool: an embedder describes its own modules in an **addendum**
//! ([`ScriptGuide::addendum`]).
//!
//! # Section order (stable)
//!
//! `# script guide` (language basics), `## Calls`, `## script or path`,
//! `## Launch grading and approvals`, `## Built-in modules`, then the
//! capability sections that apply — `## http`, `## process`, `## mcp`,
//! `## Host namespaces`, `## Host bindings at module paths` (with the given
//! binding sets), `## Script libraries` — then **the embedder addendum**,
//! verbatim, then `## Background runs and poll` and `## Output and limits`.
//! An addendum brings its own `##` headings.

use crate::binding_set::BindingSetDoc;
use crate::skills::SkillMeta;
use crate::tool_names::HTTP_TOOL;
use crate::tools::ToolRegistry;

/// The guide skill's name — what the `script` tool spec tells the model to
/// load when `list_skills` lists it.
pub const GUIDE_SKILL: &str = "script";

const DESCRIPTION: &str = "Long-form guide to the `script` tool: the language, \
    async calls and errors, `script` vs `path` and `args`, launch grading and \
    approvals, this host's modules, background runs, output and limits — with \
    worked examples. Load it when a script needs more than the tool spec's \
    signature list.";

const INTRO: &str = include_str!("guide/intro.md");
const CALLS: &str = include_str!("guide/calls.md");
const INPUT: &str = include_str!("guide/input.md");
const LAUNCH: &str = include_str!("guide/launch.md");
const MODULES: &str = include_str!("guide/modules.md");
const HTTP: &str = include_str!("guide/http.md");
const PROCESS: &str = include_str!("guide/process.md");
const MCP: &str = include_str!("guide/mcp.md");
const HOST_NAMESPACES: &str = include_str!("guide/host_namespaces.md");
const BINDINGS: &str = include_str!("guide/bindings.md");
const LIBRARIES: &str = include_str!("guide/libraries.md");
const BACKGROUND: &str = include_str!("guide/background.md");
const OUTPUT: &str = include_str!("guide/output.md");

/// What the host binds, so the guide covers exactly that. [`Self::new`]
/// is the core alone plus the session-scoped `mcp::` and library sections;
/// [`Self::for_tools`] reads the rest off a tool registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptGuide {
    http: bool,
    process: bool,
    mcp: bool,
    libraries: bool,
    host_namespaces: bool,
    tool_bindings: bool,
    binding_sets: Vec<BindingSetDoc>,
    addendum: Option<String>,
}

impl Default for ScriptGuide {
    fn default() -> Self {
        Self::new()
    }
}

impl ScriptGuide {
    /// The language core with the `mcp::` and script-library sections (a
    /// session's MCP scope and libraries are its policy's, not visible
    /// here); every host-bound section off.
    pub fn new() -> Self {
        Self {
            http: false,
            process: false,
            mcp: true,
            libraries: true,
            host_namespaces: false,
            tool_bindings: false,
            binding_sets: Vec::new(),
            addendum: None,
        }
    }

    /// [`Self::new`] plus what `tools` binds: `process` when a tool backs
    /// `process::Command`, the module-bindings section when a tool declares
    /// script bindings, `http` when the `http` tool is registered (the
    /// executor registers it itself from an `http_gate`, after this
    /// registry is built — set [`Self::http`] then).
    pub fn for_tools(tools: &ToolRegistry) -> Self {
        Self::new()
            .http(tools.contains(HTTP_TOOL))
            .process(super::spec::command_tool(tools).is_some())
            .tool_bindings(!super::spec::tool_bindings(tools).is_empty())
    }

    /// The `http` module section (the engine has an `http_gate`).
    pub fn http(mut self, on: bool) -> Self {
        self.http = on;
        self
    }

    /// The `process::Command` section (a tool declares a `script_command`).
    pub fn process(mut self, on: bool) -> Self {
        self.process = on;
        self
    }

    /// The `mcp::<server>::<tool>` section. Default: on.
    pub fn mcp(mut self, on: bool) -> Self {
        self.mcp = on;
        self
    }

    /// The script-library section. Default: on.
    pub fn libraries(mut self, on: bool) -> Self {
        self.libraries = on;
        self
    }

    /// The host-namespace section (`host_namespace` on the builder).
    pub fn host_namespaces(mut self, on: bool) -> Self {
        self.host_namespaces = on;
        self
    }

    /// The module-bindings section for tools' `script_bindings`.
    pub fn tool_bindings(mut self, on: bool) -> Self {
        self.tool_bindings = on;
        self
    }

    /// The binding sets to document in full — signatures, docs, examples
    /// ([`crate::binding_set::BindingSets::describe`]); any turns the
    /// module-bindings section on.
    pub fn binding_sets(mut self, sets: Vec<BindingSetDoc>) -> Self {
        self.binding_sets = sets;
        self
    }

    /// The embedder's own section(s), inserted verbatim after the call
    /// surface and before `## Background runs and poll`: its modules'
    /// signatures, async shape and deviations, with its own `##` headings.
    pub fn addendum(mut self, markdown: impl Into<String>) -> Self {
        self.addendum = Some(markdown.into());
        self
    }

    /// The guide as a skill: [`guide_skill`].
    pub fn skill(&self) -> SkillMeta {
        guide_skill(self)
    }

    /// The guide's markdown body, sections in their stable order.
    pub fn body(&self) -> String {
        let bindings = (self.tool_bindings || !self.binding_sets.is_empty())
            .then(|| render_bindings(&self.binding_sets));
        let sections = [INTRO, CALLS, INPUT, LAUNCH, MODULES]
            .into_iter()
            .map(str::to_string)
            .chain(self.http.then(|| HTTP.to_string()))
            .chain(self.process.then(|| PROCESS.to_string()))
            .chain(self.mcp.then(|| MCP.to_string()))
            .chain(self.host_namespaces.then(|| HOST_NAMESPACES.to_string()))
            .chain(bindings)
            .chain(self.libraries.then(|| LIBRARIES.to_string()))
            .chain(self.addendum.clone())
            .chain([BACKGROUND.to_string(), OUTPUT.to_string()]);
        let parts: Vec<String> = sections.map(|s| s.trim().to_string()).collect();
        parts.join("\n\n") + "\n"
    }
}

/// The scripting guide skill (`script`, no directory, no library) for the
/// host `guide` describes. Register it in the skill registry — or serve it
/// per session from a skill resolver / session policy — only while the
/// engine serves `script`; a same-named skill in a higher layer overrides
/// it.
pub fn guide_skill(guide: &ScriptGuide) -> SkillMeta {
    SkillMeta::new(GUIDE_SKILL, DESCRIPTION, guide.body())
}

/// The module-bindings section, with each given set in full.
fn render_bindings(sets: &[BindingSetDoc]) -> String {
    let mut out = BINDINGS.trim_end().to_string();
    for set in sets {
        out.push_str(&format!("\n\n### `{}` — {}\n", set.name, set.description));
        for f in &set.functions {
            out.push_str(&format!("\n- `{}`", f.signature()));
            if f.pure {
                out.push_str(" (pure)");
            }
            if !f.doc.is_empty() {
                out.push_str(&format!(" — {}", f.doc));
            }
            for example in &f.examples {
                let code: Vec<&str> = example.trim().lines().collect();
                out.push_str(&format!("\n\n  ```rune\n  {}\n  ```", code.join("\n  ")));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests;
