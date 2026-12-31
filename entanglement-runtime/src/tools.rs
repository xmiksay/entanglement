//! The host-tool vocabulary: the [`Tool`] trait every concrete host tool
//! implements and the [`ToolRegistry`] that owns them. Both live in the
//! **runtime** — core holds no executable tools, only advertises tool *schemas*
//! and round-trips each call back here (#58/#59, #206, ADR-0006/0010/0053). The
//! library ships no host tool (an embedder registers its own — `skutter`
//! brings the file, shell and fetch tools); [`crate::tool_runner`] resolves
//! permission and executes the cleared call against a registry.
//!
//! [`ToolSpec`]/[`ToolCall`] are the LLM ABI DTOs; they ride in
//! `entanglement-provider` (carried by `LlmRequest`/`LlmResponse`) and core
//! re-exports them, so the runtime pulls them from `entanglement_core` — keeping
//! the lean library free of a direct provider dependency (ADR-0025/0053).

use async_trait::async_trait;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use entanglement_core::{ContentPart, SessionId, ToolCall, ToolSpec};

use crate::capability::Capability;

mod closest;
mod outcome;
mod scope;
pub(crate) use closest::closest_name;
pub use outcome::text_parts;
pub use outcome::{Streams, ToolExecution, ToolRun};
pub use scope::{ArgKind, PermissionScope};

/// A single capability the engine can execute on the host.
#[async_trait]
pub trait Tool: Send + Sync {
    /// The tool's registry key and advertised name. Built-in tools return a
    /// `Cow::Borrowed` static literal (allocation-free); dynamically-named tools
    /// like [`McpTool`][crate::mcp::McpTool] return an owned `Cow::Owned` — no
    /// `Box::leak` needed (#314).
    fn name(&self) -> Cow<'static, str>;

    /// Short description surfaced to the model. Default empty so simple tools
    /// don't have to bother.
    fn description(&self) -> &str {
        ""
    }

    /// JSON Schema for the tool's input object (surfaces as Anthropic's
    /// `input_schema` / OpenAI's `parameters`). Default is a permissive
    /// empty-object schema; structured tools override it so the model knows the
    /// exact arguments to send.
    fn schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": {} })
    }

    async fn run(&self, input: &str) -> anyhow::Result<String>;

    /// Multimodal execution — what the tool executor actually calls. The default
    /// wraps [`run`][Tool::run]'s text in a single text part (empty text → no
    /// parts, matching a text-only tool result). `read` overrides it to emit an
    /// image content block when it opens an image file (#221); every other tool
    /// keeps the plain-text `run`.
    async fn run_content(&self, input: &str) -> anyhow::Result<Vec<ContentPart>> {
        let text = self.run(input).await?;
        Ok(text_parts(text))
    }

    /// Session-aware entry point (#360) — what [`ToolRegistry::execute`] actually
    /// calls. Default delegates to [`run_content`][Tool::run_content], so an
    /// existing single-tenant tool is unaffected; a multi-tenant embedder's tool
    /// (e.g. one that picks a per-tenant `HttpClient`/DB scope by session) overrides
    /// this instead. `request_id` is the calling `ToolExec`'s id (a file
    /// tool keys its per-write backup on it).
    async fn run_for_session(
        &self,
        _session: &SessionId,
        _request_id: &str,
        input: &str,
    ) -> anyhow::Result<Vec<ContentPart>> {
        self.run_content(input).await
    }

    /// Metadata-carrying entry point (#681, ADR-0186) — what
    /// [`ToolRegistry::execute`] actually calls. Default wraps
    /// [`run_for_session`][Tool::run_for_session] with no metadata, so only a
    /// tool that genuinely *has* a numeric exit status (`bash` — the
    /// process runners) overrides this; every other impl is untouched. The
    /// `[exit N]` text inside `content` is unchanged either way — the field is
    /// additive, mirroring how `is_error`/`duration_ms` ride beside the text
    /// (ADR-0176).
    async fn run_with_meta(
        &self,
        session: &SessionId,
        request_id: &str,
        input: &str,
    ) -> anyhow::Result<ToolRun> {
        Ok(ToolRun::new(
            self.run_for_session(session, request_id, input).await?,
        ))
    }

    /// What this tool does to the host or session (ADR-0207 §3) — vocabulary
    /// only in this stage, nothing reads it yet. Default is `Write`,
    /// deliberately the *most* restrictive answer a read-only mode can act
    /// on: the old name-table approach (ADR-0114) failed because a tool
    /// added without an entry silently inherited whatever the table's
    /// absence meant, which in practice was "allowed everywhere". An
    /// unannotated tool must instead fail closed — refused by a read-only
    /// mode until someone deliberately declares it `Read`, not silently
    /// let through because nobody wrote it down.
    fn capabilities(&self) -> &'static [Capability] {
        &[Capability::Write]
    }

    /// Per-call grading override: when `Some`, the dispatch ladder grades the
    /// call under the returned `name` and `capabilities` instead of the
    /// tool's own. This is how an embedder's envelope tool (e.g. `invoke`)
    /// is graded as the tool it dispatches to (e.g. `page_edit` with
    /// `Write`), derived from the call input. The `PermissionResolver`, the
    /// `GrantStore` and every `Always` approval see the target name, not the
    /// envelope's.
    ///
    /// Default is `None` — the tool grades under its own name and
    /// capabilities, unchanged.
    fn call_grading(&self, _input: &str) -> Option<CallGrading> {
        None
    }

    /// Path grading (ADR-0224): join this tool's relative path arguments in
    /// `args` onto `base` — the session workdir, root-relative (absolute
    /// outside the root) — before anything grades the call; `true` when one
    /// changed. Use [`crate::path_grading::join`]/`join_or_default`.
    /// Default: no path arguments.
    fn join_workdir(
        &self,
        _args: &mut serde_json::Map<String, serde_json::Value>,
        _base: &str,
    ) -> bool {
        false
    }

    /// Path grading (ADR-0109): the filesystem path a call would touch —
    /// what a head's own containment check judges the call by (`skutter`'s
    /// escape-root check asks before an out-of-root one, #968; the library
    /// keeps no containment of its own). Default: none.
    fn escape_target(&self, _input: &str) -> Option<String> {
        None
    }

    /// Permission scoping (#962): what argument- and workdir-scoped rules
    /// can match on this tool's calls. The argument comes from
    /// [`permission_arg`][Tool::permission_arg]; the workdir a
    /// `tool{pattern}` rule matches is always the input's top-level
    /// `workdir` string field, so declare `workdir: true` only when the
    /// input spells it exactly so. Default: neither.
    fn permission_scope(&self) -> PermissionScope {
        PermissionScope::default()
    }

    /// The argument a `tool(pattern)` rule and an `Always` grant key on, as
    /// the call spells it (a [`ArgKind::Path`] one is normalised
    /// root-relative before grading). `None` when the call carries none or
    /// `input` is malformed: only the tool's bare rules apply then. Only
    /// consulted when [`permission_scope`][Tool::permission_scope] declares
    /// an argument; an override without that declaration is ignored. Default: the
    /// [`escape_target`][Tool::escape_target] for an [`ArgKind::Path`]
    /// scope — the path a call touches is the one its rules scope on —
    /// otherwise none; override it when the graded string differs (`glob`
    /// grades its joined pattern).
    fn permission_arg(&self, input: &str) -> Option<String> {
        match self.permission_scope().arg {
            ArgKind::Path => self.escape_target(input),
            _ => None,
        }
    }

    /// Whether a `script` run's nested call to this tool runs past the
    /// script's remaining time budget instead of being cut at it: a tool
    /// that bounds itself (a command with its own timeout derived from the
    /// budget, #419), or one a dropped future could leave half-done (a file
    /// write cut between backup and write, ADR-0212). Default `false`.
    /// Such a tool that is no `Exec` command also runs on a task of its
    /// own when a script calls it: a `Stop` or background `kill` ending
    /// the script mid-call never cuts the write — it finishes and records.
    fn script_unbounded(&self) -> bool {
        false
    }

    /// Whether the spec joins the one surface every session is advertised
    /// ([`crate::tool_advertising::surface`]). Default `false`: registered is
    /// callable (by a script, by name), not model-facing.
    fn advertised(&self) -> bool {
        false
    }

    /// The async script functions a `script` run binds this tool to, each
    /// at its own module path (#933, #1019) — the library's own engine binds
    /// no file or process function, so this is how a head adds them.
    /// Default: none.
    fn script_bindings(&self) -> &'static [crate::tool_binding::ScriptBinding] {
        &[]
    }

    /// Back a script's `process::Command` with this tool (#1019); the
    /// name-first such tool wins. Default: none — no `process` module.
    fn script_command(&self) -> Option<crate::tool_binding::ScriptCommand> {
        None
    }

    /// Runtime-internal (#1029): whether this tool's output points the
    /// model at the `script` tool — a [`LoadSkillTool`] at its default
    /// `script(true)`, so `Engine::build` can warn when the engine serves
    /// no `script`.
    ///
    /// [`LoadSkillTool`]: crate::skills::LoadSkillTool
    #[doc(hidden)]
    fn points_at_script(&self) -> bool {
        false
    }
}

/// Per-call grading override returned by [`Tool::call_grading`]: the
/// effective name and capabilities the dispatch gates see instead of the
/// tool's own.
#[derive(Debug, Clone)]
pub struct CallGrading {
    /// The name the permission resolver, grants and approval cards see.
    pub name: String,
    /// The capabilities the mode's class rules (`read`/`write`/`exec`)
    /// match against.
    pub capabilities: &'static [Capability],
}

/// Named lookup of tools. Cloning is cheap (tools are shared behind `Arc`), so
/// one registry built in config is cloned into every session.
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: HashMap<Cow<'static, str>, Arc<dyn Tool>>,
}

/// A [`ToolRegistry`] shared mutably across the engine's lifetime (#372,
/// ADR-0096) — the tool executor's replacement for owning a `ToolRegistry` by
/// value. `std::sync::RwLock` (not `tokio::sync`) so it can be read
/// synchronously from the [`entanglement_core::ToolSpecResolver`] closure,
/// which is deliberately sync (ADR-0076) and must not block on I/O; a registry
/// read is in-memory only, so the brief sync lock is never held across an
/// `.await`. A writer (live MCP add/remove, #4) briefly excludes readers, which
/// is fine — registration is rare compared to dispatch.
pub type SharedRegistry = Arc<RwLock<ToolRegistry>>;

/// A non-owning handle on a [`SharedRegistry`] (#556): a tool that must call
/// back into the registry holding it (`McpEnableTool`) takes this instead of
/// `SharedRegistry` itself, so the tool ↔ registry edge isn't a reference
/// cycle — without it, neither the `ToolRegistry` nor the `Arc<McpClient>`s
/// (and their `kill_on_drop` stdio children) it holds are ever freed, even
/// after every other handle (the engine, every session) drops.
pub type WeakRegistry = std::sync::Weak<RwLock<ToolRegistry>>;

/// `tool`'s advertised spec — the one builder, so a spec advertised outside
/// the registry (the executor's served `load_skill`) stays byte-identical to
/// the schema its calls are validated against.
pub(crate) fn spec_of(tool: &dyn Tool) -> ToolSpec {
    ToolSpec::with_schema(tool.name(), tool.description(), tool.schema())
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: impl Tool + 'static) {
        let name = tool.name();
        self.tools.insert(name, Arc::new(tool));
    }

    /// [`register`][Self::register] for a tool that is already shared — the
    /// per-scope MCP overlay (#684) registers the same `Arc<McpTool>`s into
    /// every dispatch snapshot rather than re-wrapping them per call.
    pub fn register_arc(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.name(), tool);
    }

    /// Drop a registered tool by name, returning it if it was present. The
    /// dynamic counterpart to [`register`][Self::register] — the seam live MCP
    /// server removal (#4) needs to retract a server's tools without rebuilding
    /// the whole registry.
    pub fn unregister(&mut self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.remove(name)
    }

    /// Drop every tool whose name starts with `prefix` — e.g. `mcp__<server>__`
    /// to retract an entire MCP server's tools in one call (#4).
    pub fn unregister_prefix(&mut self, prefix: &str) {
        self.tools.retain(|name, _| !name.starts_with(prefix));
    }

    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    /// Look one registered tool up by name, cloning the shared `Arc` (cheap —
    /// a refcount bump).
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    /// Every registered tool name, for a listing surface (e.g. `/mcp list`).
    /// Unsorted — callers that need a stable order sort it themselves.
    pub fn names(&self) -> Vec<String> {
        self.tools.keys().map(|n| n.to_string()).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// One registered tool's advertised spec, byte-identical to what
    /// [`specs`][Self::specs] would produce for it — "the exact schema for
    /// this one name" without rebuilding the whole sorted array.
    pub fn spec_for(&self, name: &str) -> Option<ToolSpec> {
        self.tools.get(name).map(|t| spec_of(t.as_ref()))
    }

    /// Wrap into the shared, mutably-lockable form the tool executor dispatches
    /// against (#372, ADR-0096): cheap to clone (an `Arc`), read-locked per
    /// dispatch to snapshot an owned [`ToolRegistry`] without holding the lock
    /// across a tool's `.await`.
    pub fn shared(self) -> SharedRegistry {
        Arc::new(RwLock::new(self))
    }

    /// Specs advertised to the model (for the `tools` field of an LLM request).
    /// Each carries the tool's [`Tool::schema`] so the model sees the real
    /// `input_schema`, not an empty object.
    ///
    /// Sorted by name (#566): the backing `HashMap` has no stable iteration
    /// order, so an unsorted list reshuffles on every registry mutation (MCP
    /// add/remove) — busting a provider's
    /// cached prefix for the *entire* tools array instead of appending, and
    /// differing across process restarts so a resumed session inside the
    /// cache TTL never re-hits. A stable name order keeps unrelated
    /// registrations from perturbing the tools already advertised.
    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut specs: Vec<ToolSpec> = self.tools.values().map(|t| spec_of(t.as_ref())).collect();
        specs.sort_by(|a, b| a.name.cmp(&b.name));
        specs
    }

    /// Execute a model-requested [`ToolCall`] for a given session, returning the
    /// result as a [`ToolExecution`] (#636, ADR-0176) — multimodal
    /// [`ContentPart`]s (#221, text for most tools, an image block for `read` on
    /// an image) plus whether the call failed to run at all. Unknown tools and
    /// failures still yield an explanatory text part the engine feeds back to the
    /// model rather than erroring the run — `is_error` is additive, not a
    /// replacement for that text. `session` (#360) lets a session-aware tool
    /// (e.g. a multi-tenant embedder's per-tenant MCP dispatch) tell callers
    /// apart; the executor already has it at every call site (`resolve_effective`
    /// takes it too). `call.id` is the request id, threaded to
    /// [`Tool::run_for_session`] as-is (#449) — it is already the same identifier
    /// the executor uses for the `ToolExec`/`ToolResult` round-trip, so no
    /// separate id is minted here.
    pub async fn execute(&self, call: &ToolCall, session: &SessionId) -> ToolExecution {
        match self.tools.get(call.name.as_str()) {
            Some(tool) => match tool.run_with_meta(session, &call.id, &call.input).await {
                Ok(run) => ToolExecution::ok(run),
                Err(e) => {
                    ToolExecution::err(text_parts(format!("tool `{}` failed: {e}", call.name)))
                }
            },
            None => ToolExecution::err(text_parts(self.unknown_tool_message(&call.name))),
        }
    }

    /// Format the "unknown tool" error for a name that isn't registered (#437),
    /// enriched with a closest-match hint (smallest edit distance over the
    /// registered names) and — when the roster is short — the full name list, so
    /// a weak model that hallucinated a name can self-correct in one round
    /// instead of guessing again.
    pub fn unknown_tool_message(&self, name: &str) -> String {
        let mut names: Vec<&str> = self.tools.keys().map(AsRef::as_ref).collect();
        names.sort_unstable();
        let mut msg = format!("unknown tool: `{name}`");
        if let Some(hint) = closest_name(name, &names) {
            msg.push_str(&format!(" — did you mean `{hint}`?"));
        }
        if !names.is_empty() && names.len() <= 12 {
            msg.push_str(&format!(" (registered tools: {})", names.join(", ")));
        }
        msg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;
    #[async_trait]
    impl Tool for Echo {
        fn name(&self) -> Cow<'static, str> {
            Cow::Borrowed("echo")
        }
        fn description(&self) -> &str {
            "echo its input"
        }
        async fn run(&self, input: &str) -> anyhow::Result<String> {
            Ok(input.to_string())
        }
    }

    fn dummy_session() -> SessionId {
        SessionId::new("test-session")
    }

    /// Pins the fail-safe default (ADR-0207 §3): a tool that never overrides
    /// `capabilities` — like `Echo` above — must read as the *most*
    /// restrictive answer, `Write`, never something a read-only mode would
    /// let through unannounced. If a future edit relaxes the trait default,
    /// this is the test that should break.
    #[test]
    fn unannotated_tool_defaults_to_write() {
        assert_eq!(Echo.capabilities(), &[Capability::Write]);
    }

    #[tokio::test]
    async fn runs_registered_tool() {
        let mut reg = ToolRegistry::new();
        reg.register(Echo);
        let out = reg
            .execute(
                &ToolCall {
                    id: "1".into(),
                    name: "echo".into(),
                    input: "hi".into(),
                    provider_meta: None,
                },
                &dummy_session(),
            )
            .await;
        assert_eq!(out.content, vec![ContentPart::text("hi")]);
        assert!(!out.is_error);
        // #681, ADR-0186: a tool that doesn't override `run_with_meta` (i.e.
        // everything but the process runners) carries no exit code.
        assert_eq!(out.exit_code, None);
    }

    /// #681, ADR-0186: a `run_with_meta` override's exit code survives the
    /// registry boundary onto [`ToolExecution`]; the default path stays `None`.
    struct ExitCoded;
    #[async_trait]
    impl Tool for ExitCoded {
        fn name(&self) -> Cow<'static, str> {
            Cow::Borrowed("exit_coded")
        }
        async fn run(&self, _input: &str) -> anyhow::Result<String> {
            unreachable!("run_with_meta is overridden; run/run_content are never called")
        }
        async fn run_with_meta(
            &self,
            _session: &SessionId,
            _request_id: &str,
            _input: &str,
        ) -> anyhow::Result<ToolRun> {
            Ok(ToolRun {
                exit_code: Some(7),
                ..ToolRun::new(text_parts("[exit 7]".to_string()))
            })
        }
    }

    #[tokio::test]
    async fn run_with_meta_exit_code_reaches_tool_execution() {
        let mut reg = ToolRegistry::new();
        reg.register(ExitCoded);
        let out = reg
            .execute(
                &ToolCall {
                    id: "1".into(),
                    name: "exit_coded".into(),
                    input: "".into(),
                    provider_meta: None,
                },
                &dummy_session(),
            )
            .await;
        assert_eq!(out.exit_code, Some(7));
        assert!(!out.is_error);
    }

    #[tokio::test]
    async fn unknown_tool_is_reported_not_fatal() {
        let reg = ToolRegistry::new();
        let out = reg
            .execute(
                &ToolCall {
                    id: "1".into(),
                    name: "nope".into(),
                    input: "".into(),
                    provider_meta: None,
                },
                &dummy_session(),
            )
            .await;
        assert_eq!(out.content.len(), 1);
        assert!(out.content[0].as_text().unwrap().contains("unknown tool"));
        assert!(out.is_error);
    }

    #[test]
    fn unknown_tool_message_hints_the_closest_registered_name() {
        let mut reg = ToolRegistry::new();
        reg.register(Echo);
        let msg = reg.unknown_tool_message("ecko");
        assert!(msg.contains("unknown tool: `ecko`"), "{msg}");
        assert!(msg.contains("did you mean `echo`?"), "{msg}");
        assert!(msg.contains("registered tools: echo"), "{msg}");
    }

    #[test]
    fn unknown_tool_message_omits_hint_when_nothing_is_close() {
        let mut reg = ToolRegistry::new();
        reg.register(Echo);
        let msg = reg.unknown_tool_message("completely_different_name");
        assert!(!msg.contains("did you mean"), "{msg}");
    }

    /// A session-aware tool overriding `run_for_session` (#360) sees the caller's
    /// [`SessionId`] and can branch on it — the seam a multi-tenant embedder needs
    /// to dispatch per-tenant (distinct MCP endpoints, DB-scoped writes) through one
    /// shared registry instead of one registry per user.
    struct WhoAmI;
    #[async_trait]
    impl Tool for WhoAmI {
        fn name(&self) -> Cow<'static, str> {
            Cow::Borrowed("whoami")
        }
        async fn run(&self, _input: &str) -> anyhow::Result<String> {
            unreachable!("run_for_session is overridden; run/run_content are never called")
        }
        async fn run_for_session(
            &self,
            session: &SessionId,
            _request_id: &str,
            _input: &str,
        ) -> anyhow::Result<Vec<ContentPart>> {
            Ok(text_parts(session.0.clone()))
        }
    }

    #[tokio::test]
    async fn session_aware_tool_sees_caller_session() {
        let mut reg = ToolRegistry::new();
        reg.register(WhoAmI);
        let call = ToolCall {
            id: "1".into(),
            name: "whoami".into(),
            input: "".into(),
            provider_meta: None,
        };
        let alice = reg.execute(&call, &SessionId::new("alice")).await;
        let bob = reg.execute(&call, &SessionId::new("bob")).await;
        assert_eq!(alice.content[0].as_text().unwrap(), "alice");
        assert_eq!(bob.content[0].as_text().unwrap(), "bob");
        assert_ne!(alice.content, bob.content);
    }

    #[test]
    fn specs_advertise_name_description_and_schema() {
        let mut reg = ToolRegistry::new();
        reg.register(Echo);
        let specs = reg.specs();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "echo");
        assert_eq!(specs[0].description, "echo its input");
        // Default schema is a permissive empty object.
        assert_eq!(
            specs[0].schema,
            serde_json::json!({"type":"object","properties":{}})
        );
    }

    #[test]
    fn specs_are_sorted_by_name_regardless_of_registration_order() {
        // #566: the registry is a HashMap with no stable iteration order — a
        // request-body cache breakpoint on the `tools` array only survives a
        // registry mutation (MCP add/remove, live bash enable) if unrelated
        // tools keep the same relative order, so `specs()` must sort.
        struct Named(&'static str);
        #[async_trait]
        impl Tool for Named {
            fn name(&self) -> Cow<'static, str> {
                Cow::Borrowed(self.0)
            }
            async fn run(&self, _input: &str) -> anyhow::Result<String> {
                Ok(String::new())
            }
        }

        let mut reg = ToolRegistry::new();
        for name in ["write", "bash", "read", "glob", "edit"] {
            reg.register(Named(name));
        }
        let names: Vec<String> = reg.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["bash", "edit", "glob", "read", "write"]);
    }

    #[test]
    fn unregister_removes_and_returns_the_tool() {
        let mut reg = ToolRegistry::new();
        reg.register(Echo);
        assert!(reg.contains("echo"));
        let removed = reg.unregister("echo");
        assert!(removed.is_some());
        assert!(!reg.contains("echo"));
        assert!(reg.unregister("echo").is_none());
    }

    #[test]
    fn contains_and_names_reflect_registered_tools() {
        let mut reg = ToolRegistry::new();
        assert!(!reg.contains("echo"));
        assert_eq!(reg.names(), Vec::<String>::new());
        reg.register(Echo);
        assert!(reg.contains("echo"));
        assert_eq!(reg.names(), vec!["echo".to_string()]);
    }

    struct NamedTool(&'static str);
    #[async_trait]
    impl Tool for NamedTool {
        fn name(&self) -> Cow<'static, str> {
            Cow::Borrowed(self.0)
        }
        async fn run(&self, _input: &str) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    #[test]
    fn unregister_prefix_drops_only_matching_names() {
        let mut reg = ToolRegistry::new();
        reg.register(NamedTool("mcp__github__list_issues"));
        reg.register(NamedTool("mcp__github__create_issue"));
        reg.register(NamedTool("mcp__slack__post"));
        reg.register(Echo);
        reg.unregister_prefix("mcp__github__");
        let mut names = reg.names();
        names.sort();
        assert_eq!(
            names,
            vec!["echo".to_string(), "mcp__slack__post".to_string()]
        );
    }

    #[test]
    fn shared_registry_reads_reflect_writes() {
        let mut reg = ToolRegistry::new();
        reg.register(Echo);
        let shared = reg.shared();
        assert!(shared.read().unwrap().contains("echo"));
        shared.write().unwrap().register(NamedTool("extra"));
        assert!(shared.read().unwrap().contains("extra"));
        shared.write().unwrap().unregister("echo");
        assert!(!shared.read().unwrap().contains("echo"));
    }
}
