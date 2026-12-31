//! Runtime crate for the entanglement agent engine.
//!
//! The library half of the engine seam: the `Tool` trait + `ToolRegistry`,
//! tool execution, permission dispatch, sub-agent spawn and event-sourced
//! persistence over `entanglement-core`. It ships no host tool: an embedder
//! registers its own (`skutter` brings the file, shell and fetch tools). It carries no binary
//! and no head, and reads no config or env file: the embedder hands it plain
//! values. The `skutter` crate is the CLI built on it (layered `config.yml`,
//! the managed state files, live reload, the key writer).
//!
//! # Feature gates
//!
//! One feature, `provider` (default): the throttle relay, which polls the
//! `entanglement-provider` endpoint pool directly. Both MCP transports
//! (stdio, streamable HTTP + OAuth) and the `script` tool are in every
//! build (#942, #933).
//!
//! The two sets embedders build — the default and `--no-default-features` —
//! pull no CLI, TUI or web-server crate; `make check-lean` gates both.

pub mod agent_registry;
pub mod agent_send;
// Pre-dispatch argument validation against a tool's advertised `ToolSpec`
// schema (#560, ADR-0196 §6): the three-way error taxonomy (schema
// violation / parameter error / command failure) plus the delivered-schema
// and loop-breaker guards.
pub mod arg_validate;
pub mod ask_user;
// Which sessions a head is watching (ADR-0247): an attended session's
// cards and questions wait for their approver instead of collapsing.
pub mod attendance;
// Embedder script bindings (#1021, ADR-0272): typed Rust functions a
// script calls as `<module>::<fn>`, graded at the dispatch seam.
pub mod binding_set;
pub mod cancel;
// The capability vocabulary tools declare (#560, ADR-0207 §3), consumed by
// `crate::policy::ModeResolver` (stage 4) to grade a call by its tool's
// declared capabilities under the session's permission mode.
pub mod capability;
mod date;
// `Engine::builder` (#935): the embedder's one constructor — engine,
// executor and persistence tap, wired to share their state.
pub mod engine;
// The discovery tools (ADR-0226): `list_agents`/`list_models`/`list_skills`/
// `list_mcp`/`mcp_tools` plus the `mcp` envelope spec. Ungated — pure
// state/logic over core + the lean `mcp` module, needed by the lean build's
// executor too.
pub mod discover;
pub mod env_date;
pub mod exec;
// The running call's `ToolExec` seq, which an embedder's file tools read to
// tie a change to its log record (`skutter`'s per-write backups).
pub mod exec_scope;
pub mod file_change;
// The credentialed-`http()` gate (ADR-0227) — shared by the `http` tool and
// the dispatch seam; ungated so the lean executor compiles the same ladder.
pub mod http_gate;
// The credentials that gate injects (ADR-0227), as plain data.
pub mod http_auth;
// The script-only `http` tool behind that gate.
pub mod http_tool;
pub mod jobs;
// A warning logged once per key, not on every launch or listing.
mod log_once;
// The identifier mapping for generated script namespaces (ADR-0227).
pub mod script_ident;
// `script.trusted` folders on disk: containment and the trusted-script write
// floor (ADR-0228).
pub mod script_trust;
// Env vars no child process may inherit — `http_auth`'s secrets (ADR-0227).
pub mod secret_env;
// MCP client — attach external tool servers as a runtime-side tool provider
// (#198, #312). Both transports are in every build (#942): stdio is tokio
// process + serde_json, and the streamable-HTTP one is `entanglement-provider`'s,
// which core already links, so neither adds a CLI/TUI/web-server dep.
pub mod mcp;
// Permission modes (#560, ADR-0207): the mode table and its grade-resolution
// engine, built on `capability`'s vocabulary. Wired into the dispatch ladder
// (`crate::policy::ModeResolver`) as of stage 4. Ungated — pure logic
// over core types + capability + serde_yaml, needed by the lean build too.
pub mod mode;
// Pending-operations listing (#607, ADR-0161 §6): shared by `poll`'s
// no-handle model surface and `InMsg::ListOperations`'s head surface.
pub mod operations;
pub mod output;
// Path grading: the session-workdir rewrite of relative path arguments.
pub mod path_grading;
pub mod pending;
pub mod permission;
mod permission_arg;
// Root-relative normalization of path-shaped permission arguments (#485).
pub mod permission_path;
pub mod persistence;
pub mod plan_files;
pub mod plan_tasks;
pub mod plan_watch;
pub mod policy;
// The provider catalog `list_models` and `agent`'s `model` check read, and
// which providers count as usable (#1030).
pub mod provider_catalog;
// The `poll` join tool (#605, ADR-0161 §1-4) — replaces `bash_output`/
// `agent_poll` outright.
pub mod poll;
pub mod propose_plan;
pub mod questions;
pub mod request_mode;
pub mod retained_output;
// `question_timeout`/`on_timeout` unattended-run policy (ADR-0207 §11,
// stage 5c): the `Ask`-collapses-to-deny rule, its repeat-denial
// escalation, and a timed-out `ask_user` call's default answers.
pub mod run_limits;
// Sandboxed `script` tool (#122, ADR-0046), native in every build (#933).
pub mod script;
// Named embedder Rune libraries a script calls as `<library>::<fn>`
// (#1020, ADR-0271): the prelude handle, the parse cache.
pub mod script_library;
// Background-script registry (#637, ADR-0185): shared by `script`'s
// `background: true` launcher and `poll`'s `x-` handle path.
pub mod script_ops;
pub mod seam;
// The one per-session policy snapshot (#1045, ADR-0270): skills, MCP
// scope, script libraries, binding sets and limits, resolved once per start.
pub mod session_policy;
pub mod session_store;
// Conservative, quote-aware compound-command splitter (ADR-0197) — the
// splitting side a mode's `bash` rules grade against. Ungated — pure `char`
// scanning, no deps.
pub mod shell_split;
pub mod skills;
pub mod subagent;
// Composes the ADR-0196 §5 `ToolSearch`-mode prompt slimming with the
// existing env-date freshness patch into the one `SystemPromptResolver`
// slot `EngineConfig` exposes. Ungated — pure string transforms over core
// types, needed by the lean build's `Config`-driven mode too.
pub mod system_prompt_mode;
#[cfg(test)]
mod test_tools;
// Wire-visible LLM-endpoint throttle transitions (#517, ADR-0141). Behind
// `provider` since it polls `entanglement_provider::HttpClient` directly.
#[cfg(feature = "provider")]
pub mod throttle;
pub mod tool_names;
// What a registered tool binds itself as in a `script` run (#933, #1019):
// `ScriptBinding`s at module paths and the `process::Command` backing.
pub mod tool_binding;
// The one advertised surface (ADR-0226): the one-surface resolver, the
// per-session surface snapshots and delivered-schema set. Ungated — pure state
// over core types, needed by the lean build too.
pub mod tool_advertising;
pub mod tool_runner;
// The host-tool vocabulary (`Tool` trait + `ToolRegistry`) lives here, not in
// core: core holds no executable tools, only advertises schemas and round-trips
// each call back to the runtime (#206, ADR-0006/0010/0053).
pub mod tools;
// The debounced file-watch primitive (#329) `plan_watch` and an embedder's
// own reload watcher share.
pub mod watch;

pub use engine::{Engine, EngineBuilder};
pub use tools::{SharedRegistry, Tool, ToolRegistry};

/// A pool client with cross-process endpoint state disabled (#743): a unit
/// test must never read or write the developer's real endpoint-state dir, and
/// steering it via process env would race every parallel test.
#[cfg(test)]
pub(crate) fn test_http_client() -> entanglement_core::HttpClient {
    entanglement_core::HttpClient::with_shared_state(
        entanglement_core::SharedStateLocation::Disabled,
        entanglement_core::RetryConfig::default(),
    )
    .expect("reqwest client builds in tests")
}
