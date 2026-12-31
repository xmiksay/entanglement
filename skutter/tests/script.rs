//! Integration tests for the runtime-owned script tool (#122, ADR-0046).
//!
//! The model calls `script`; the executor intercepts it on `ToolExec` (before the
//! generic dispatch), runs the sandboxed Rune engine on the executor task, and
//! resolves each host-function binding through the *same* `Allow | Ask | Deny`
//! machinery as a model-issued tool call — delegating to the real host-tool
//! registry so root containment and bounded output come for free.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, Agent, AgentCatalog, ApprovalScope, EngineConfig, Holly, InMsg, Llm,
    LlmRequest, LlmResponse, LlmStream, OutEvent, Permission, PermissionProfile, SessionId,
    ToolCall,
};
use entanglement_runtime::mode::{Limits, Mode, ModeTable, Rules};
use entanglement_runtime::policy::{
    GrantStore, InMemoryGrantStore, ModeResolver, PermissionResolver,
};
use entanglement_runtime::skills::LoadSkillTool;
use entanglement_runtime::tool_names::SCRIPT_TOOL;
use entanglement_runtime::tool_runner::ToolExecutor;
use skutter::host::escape::escape_grant;
use skutter::host::EscapeResolver;
use skutter::host::{host_tools, BashTool, GlobJsonTool, GrepJsonTool, ReadRawTool};
use skutter::skills::load_registry;
use skutter::state::ExtraRootStore;

// ADR-0227's unified binding path: FileChange from a script, the generated
// `mcp::` namespace against a stub server, `http()` grading.
#[path = "script/unified.rs"]
mod unified;
// #843: a per-tool mode deny refuses an `mcp` envelope call and a script's
// `mcp::` binding identically.
#[path = "script/mcp_parity.rs"]
mod mcp_parity;
#[path = "script/unified_harness.rs"]
mod unified_harness;
// #1000: an embedder's `http()` hop check refuses through the dispatch seam.
#[path = "script/http_hop_check.rs"]
mod http_hop_check;
// #941: the launch connects the MCP servers a script names; the hint for one
// it cannot reach; a mid-run reconnect cut at the script's budget.
#[path = "script/mcp_launch.rs"]
mod mcp_launch;

// ADR-0228: `path` runs, the constant `args` map, the XOR decline, and the
// skill side (`tools:` refused, `load_skill` doc-commented signatures).
#[path = "script/path_args.rs"]
mod path_args;
// The shared harness of the ADR-0228 launch tests, and the launch-gate
// tests themselves (unattended, workdir, background).
#[path = "script/launch_gate.rs"]
mod launch_gate;
#[path = "script/launch_harness.rs"]
mod launch_harness;
// ADR-0228's explicit denies inside trusted / Run-all scripts, and the
// never-hang read of a script `path`.
#[path = "script/launch_denies.rs"]
mod launch_denies;
// #849: a background script's nested card outlives a compaction/hibernate.
#[path = "script/background_park.rs"]
mod background_park;
// #872: that card is `detached` on the wire and outlives its turn's Idle.
#[path = "script/background_card.rs"]
mod background_card;
// #871: a compaction moves that card to the successor.
#[path = "script/background_move.rs"]
mod background_move;
// #886: the script follows the compaction — grades, grants, parks as the
// successor.
#[path = "script/background_follow.rs"]
mod background_follow;
// ...and per call reads the session's current mode.
#[path = "script/background_follow_mode.rs"]
mod background_follow_mode;
// ...its limits, and never a successor that is not live.
#[path = "script/background_follow_live.rs"]
mod background_follow_live;
// ADR-0243: every script run re-reads its session's mode per call.
#[path = "script/script_live_authority.rs"]
mod script_live_authority;
// #1048: a switch into a read-grading mode drops a run's Run all.
#[path = "script/mode_switch_posture.rs"]
mod mode_switch_posture;
// #884: a card parked after its session retired still gets a real seq.
#[path = "script/background_retired.rs"]
mod background_retired;
// #891: the script's seq lease follows it onto a compaction successor.
#[path = "script/background_lease.rs"]
mod background_lease;
// #888: a card across a chain of compactions, not one hop.
#[path = "script/background_chain.rs"]
mod background_chain;
// ADR-0228's write floor: mutating a trusted `*.rn` file or a skill's
// `SKILL.md`/`lib.rn` always asks — inside a Run-all script too.
#[path = "script/trusted_writes.rs"]
mod trusted_writes;
// ADR-0228: the launch graded like any tool (mode rules, path rules, grants),
// and `auto`'s `default: allow`.
#[path = "script/launch_grading.rs"]
mod launch_grading;
// #844: a script's bad MCP call never poisons the model's delivered-schema
// dedup or loop-breaker, and its decline shows the script path.
#[path = "script/schema_dedup.rs"]
mod schema_dedup;
// #1019: the `fs`/`process` compat modules grade like the tools behind them.
#[path = "script/compat_modules.rs"]
mod compat_modules;
// ADR-0229: every skill is listed, loaded and scriptable by the model.
#[path = "script/every_skill_visible.rs"]
mod every_skill_visible;
// ADR-0230: the structured card reason and honest scopes (#836, #846).
#[path = "script/card_reason.rs"]
mod card_reason;
// ADR-0233: a live-only `NestedCall` per binding call, capped with one
// closing summary, never persisted (#821).
#[path = "script/nested_calls.rs"]
mod nested_calls;
// ADR-0249: per-session skills (SkillResolver, SessionSkills, SkillMeta).
#[path = "script/session_skills.rs"]
mod session_skills;
// ADR-0249: per-call tool grading of a script binding's envelope tool.
#[path = "script/call_grading.rs"]
mod call_grading;
// #934: a script-only read variant is carded under the tool it grades as.
#[path = "script/graded_card.rs"]
mod graded_card;
// #838: the shipped `script` skill's worked example runs.
#[path = "script/skill_doc.rs"]
mod skill_doc;
// #1048: `research`/`plan` launch scripts, graded call by call.
#[path = "script/read_only_modes.rs"]
mod read_only_modes;
// #1048: unattended, only the model's repeat escalates a refusal.
#[path = "script/model_repeat.rs"]
mod model_repeat;
// ...and a script launched read-graded stays read-only after a switch to
// `build` (#1048).
#[path = "script/read_confined.rs"]
mod read_confined;

/// `script`'s own permission grading resolves through the same session-mode
/// route as any other tool (ADR-0207 stage 4b), and every binding through the
/// executor's dispatch seam (ADR-0227) — `ModeResolver` (the seam
/// `ToolExecutor::builder` takes) needs a mode table regardless of
/// which route a given test exercises. A single `"build"`-named, `default:
/// Allow` mode mirrors the pre-ADR-0207 `build` agent's `default: allow` for
/// every test in this file
/// that isn't specifically about mode grading.
/// An empty user skills layer under `root`, so the host's real user skills
/// never leak in (#773).
fn no_user(root: &std::path::Path) -> skutter::layers::UserLayer {
    skutter::layers::UserLayer::Dir(root.join("no-such-user-dir"))
}

fn allow_all_table() -> Arc<ModeTable> {
    let mode = Mode {
        name: "build".to_string(),
        default: Permission::Allow,
        rules: Rules::default(),
        limits: Limits::default(),
    };
    Arc::new(ModeTable::new(vec![mode]).expect("single-mode table is valid"))
}

fn perm_modes() -> Arc<Mutex<HashMap<SessionId, String>>> {
    Arc::new(Mutex::new(HashMap::new()))
}

/// ADR-0228: every script outside a `script.trusted` folder raises one launch
/// card. These tests are about what the script's nested calls do, so the card
/// is answered **Ask per command** — nested calls graded exactly like direct
/// calls, which is what each test asserts on.
fn answer_launch_cards(holly: &Holly) {
    let mut sub = holly.subscribe();
    let holly = holly.clone();
    tokio::spawn(async move {
        while let Ok(ev) = sub.recv().await {
            if let OutEvent::ToolRequest {
                session,
                request_id,
                tool,
                ..
            } = ev
            {
                if tool == SCRIPT_TOOL {
                    let _ = holly
                        .send(InMsg::Approve {
                            session,
                            request_id,
                            scope: Default::default(),
                            mode: None,
                            run_all: false,
                        })
                        .await;
                }
            }
        }
    });
}

/// A `script` launch card — answered by [`answer_launch_cards`], so the
/// collectors leave it out of what a test asserts on.
fn is_launch_card(ev: &OutEvent) -> bool {
    matches!(ev, OutEvent::ToolRequest { tool, .. } if tool == SCRIPT_TOOL)
}

/// Replays scripted responses in order, then plain text so the turn terminates.
struct ScriptedLlm {
    responses: Mutex<Vec<LlmResponse>>,
}
impl ScriptedLlm {
    fn new(mut responses: Vec<LlmResponse>) -> Self {
        responses.reverse();
        Self {
            responses: Mutex::new(responses),
        }
    }
}
#[async_trait]
impl Llm for ScriptedLlm {
    async fn stream(&mut self, _req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        let resp = self
            .responses
            .lock()
            .unwrap()
            .pop()
            .unwrap_or_else(|| LlmResponse {
                text: "done".into(),
                tool_calls: vec![],
                ..Default::default()
            });
        Ok(stream_from_response(resp))
    }
}

/// Unique temp dir rooted per test, cleaned on drop.
struct TempDir {
    path: std::path::PathBuf,
}
impl TempDir {
    fn new(tag: &str) -> TempDir {
        let path = std::env::temp_dir().join(format!(
            "entanglement-script-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Spawn a Holly whose scripted LLM calls `script` once with `script`, wired to a
/// real host-tool registry rooted at `root` and the given `profiles`. The `script`
/// tool call id is `t1` (so nested binding approvals use `t1:script:<tool>`).
fn spawn_with_script(script: &str, root: &std::path::Path, agents: AgentCatalog) -> Holly {
    let input = serde_json::json!({ "script": script }).to_string();
    let scripted = Arc::new(vec![
        LlmResponse {
            text: "".into(),
            tool_calls: vec![ToolCall {
                id: "t1".into(),
                name: SCRIPT_TOOL.into(),
                input,
                provider_meta: None,
            }],
            ..Default::default()
        },
        LlmResponse {
            text: "ok".into(),
            tool_calls: vec![],
            ..Default::default()
        },
    ]);
    let cfg = EngineConfig {
        llm_factory: Arc::new(move || {
            Box::new(ScriptedLlm::new((*scripted).clone())) as Box<dyn Llm>
        }),
        agents: agents.clone(),
        ..EngineConfig::default()
    };
    let holly = Holly::spawn(cfg);
    answer_launch_cards(&holly);
    // `read_raw` + the script-facing search variants mirror main.rs's
    // `build_setup`: registered into the same registry the executor/script
    // bridge use, but never advertised as standalone tools (they aren't in
    // any `tool_specs`/`cfg.tool_specs` here).
    let mut tools = host_tools(root.to_path_buf());
    tools.register(ReadRawTool::new(root.to_path_buf()));
    tools.register(GlobJsonTool::new(root.to_path_buf()));
    tools.register(GrepJsonTool::new(root.to_path_buf()));
    let _executor = ToolExecutor::builder(&holly, tools.shared())
        .agents(agents)
        .base(entanglement_core::PermissionProfile::new(
            entanglement_core::Permission::Allow,
        ))
        .spawn();
    holly
}

/// [`spawn_with_script`] plus `bash` registered into the same registry —
/// mirroring the head's ADR-0195 posture — so the script-facing `bash(...)`
/// binding has a real host tool to delegate to (#419). A test that wants the *absent*-tool shape passes
/// `bash_registered: false` (a bespoke registry omitting it, as an embedder
/// might assemble).
fn spawn_with_script_exec(
    script: &str,
    root: &std::path::Path,
    agents: AgentCatalog,
    bash_registered: bool,
) -> Holly {
    spawn_with_script_exec_and_base(
        script,
        root,
        agents,
        bash_registered,
        PermissionProfile::new(Permission::Allow),
    )
}

/// [`spawn_with_script_exec`] with a caller-chosen config-level permission
/// ceiling (#172) instead of the hardcoded allow-all `base` — lets a test
/// exercise a `tool{pattern}`-style ceiling rule (#425/#480) against the
/// `script` `bash` binding.
fn spawn_with_script_exec_and_base(
    script: &str,
    root: &std::path::Path,
    agents: AgentCatalog,
    bash_registered: bool,
    base: PermissionProfile,
) -> Holly {
    let input = serde_json::json!({ "script": script }).to_string();
    let scripted = Arc::new(vec![
        LlmResponse {
            text: "".into(),
            tool_calls: vec![ToolCall {
                id: "t1".into(),
                name: SCRIPT_TOOL.into(),
                input,
                provider_meta: None,
            }],
            ..Default::default()
        },
        LlmResponse {
            text: "ok".into(),
            tool_calls: vec![],
            ..Default::default()
        },
    ]);
    let cfg = EngineConfig {
        llm_factory: Arc::new(move || {
            Box::new(ScriptedLlm::new((*scripted).clone())) as Box<dyn Llm>
        }),
        agents: agents.clone(),
        ..EngineConfig::default()
    };
    let holly = Holly::spawn(cfg);
    answer_launch_cards(&holly);
    let mut tools = host_tools(root.to_path_buf());
    tools.register(ReadRawTool::new(root.to_path_buf()));
    tools.register(GlobJsonTool::new(root.to_path_buf()));
    tools.register(GrepJsonTool::new(root.to_path_buf()));
    if bash_registered {
        tools.register(BashTool::new(root.to_path_buf()));
    }
    let _executor = ToolExecutor::builder(&holly, tools.shared())
        .agents(agents)
        .base(base)
        .spawn();
    holly
}

/// [`spawn_with_script`], but wraps the resolver in `skutter`'s escape-root
/// check (ADR-0109, #968; mirroring `services`'s wiring) — so a binding
/// targeting a path outside `root` asks first. Returns the `Holly`, the
/// in-memory [`ExtraRootStore`] (to pre-seed durable entries) and the grant
/// store (to inspect what an approval earned).
fn spawn_with_script_escape(
    script: &str,
    root: &std::path::Path,
    agents: AgentCatalog,
) -> (Holly, Arc<ExtraRootStore>, Arc<dyn GrantStore>) {
    let input = serde_json::json!({ "script": script }).to_string();
    let scripted = Arc::new(vec![
        LlmResponse {
            text: "".into(),
            tool_calls: vec![ToolCall {
                id: "t1".into(),
                name: SCRIPT_TOOL.into(),
                input,
                provider_meta: None,
            }],
            ..Default::default()
        },
        LlmResponse {
            text: "ok".into(),
            tool_calls: vec![],
            ..Default::default()
        },
    ]);
    let cfg = EngineConfig {
        llm_factory: Arc::new(move || {
            Box::new(ScriptedLlm::new((*scripted).clone())) as Box<dyn Llm>
        }),
        agents: agents.clone(),
        ..EngineConfig::default()
    };
    let holly = Holly::spawn(cfg);
    answer_launch_cards(&holly);
    let store = Arc::new(ExtraRootStore::ephemeral());
    let mut tools = host_tools(root.to_path_buf());
    tools.register(ReadRawTool::new(root.to_path_buf()));
    let base = PermissionProfile::new(Permission::Allow);
    let active = Arc::new(Mutex::new(HashMap::new()));
    let modes = perm_modes();
    let shared_tools = tools.shared();
    let resolver: Arc<dyn PermissionResolver> = Arc::new(EscapeResolver::new(
        Arc::new(ModeResolver::new(
            modes.clone(),
            allow_all_table(),
            shared_tools.clone(),
            base.clone(),
            Some(root.to_path_buf()),
        )),
        root.to_path_buf(),
        store.clone(),
        shared_tools.clone(),
    ));
    let grants: Arc<dyn GrantStore> = Arc::new(InMemoryGrantStore::new());
    let _executor = ToolExecutor::builder(&holly, shared_tools)
        .agents(agents)
        .base(base)
        .active(active)
        .perm_modes(modes)
        .resolver(resolver)
        .grants(grants.clone())
        .root(root.to_path_buf())
        .mode_table(allow_all_table())
        .spawn();
    (holly, store, grants)
}

/// A single primary profile named for the caller's scenario — grading itself
/// comes entirely from the session's permission mode now (ADR-0207), never
/// from this `Agent`, which carries no permission/mask fact any more.
/// `_permission` stays as a parameter only because most call sites also feed
/// the same value to [`mode_table_for`] to build the mode that actually
/// grades the test.
fn one_profile(name: &str, _permission: PermissionProfile) -> AgentCatalog {
    let mut profiles = skutter::agents::built_in_registry().expect("built-in agents must parse");
    profiles.insert(Agent {
        name: name.into(),
        description: String::new(),
        system_prompt: String::new(),
        model: None,
        provider: None,
        default_mode: None,
        disallowed_tools: Vec::new(),
    });
    profiles
}

/// A single `"build"`-named mode carrying `permission`'s own `default` +
/// `rules` (ADR-0207 stage 4b): the mode-table analog of the
/// `Agent.permission` these `script`-binding tests used to grade off
/// directly, before binding grading moved onto the mode table.
/// Named `"build"` — not the caller's agent name — because a session's mode
/// is `DEFAULT_MODE` ("build") unless something sends `SetMode`, which none
/// of these tests do; the *agent* profile name is now identity only and no
/// longer where grading comes from. Every rule set these tests build is a
/// single rule, or rules on different tools, so the one precedence (#936)
/// grades them as the fixtures mean — with one deliberate exception: a bare
/// key spelled like one of the five capability
/// classes (`read`/`write`/`exec`/`plan`/`control`) means the *class* under
/// `mode::Rules` (ADR-0207 §4), not the literal tool the old flat-string
/// `PermissionProfile` meant, and `script` itself declares all three of
/// `Read`/`Write`/`Exec` — so a bare `"read": deny` would (correctly, by the
/// new design) deny `script` outright rather than just its `read` binding. These
/// fixtures mean the literal tool, so a colliding bare key is rewritten to its
/// scoped `key(*)` spelling, which `capability_class` never treats as a class
/// name — every literal-tool rule keeps grading exactly the same either way.
fn mode_table_for(permission: &PermissionProfile) -> Arc<ModeTable> {
    const CAPABILITY_CLASS_NAMES: [&str; 5] = ["read", "write", "exec", "plan", "control"];
    let mut allow = Vec::new();
    let mut deny = Vec::new();
    let mut prompt = Vec::new();
    for (key, grade) in &permission.rules {
        let key = if CAPABILITY_CLASS_NAMES.contains(&key.as_str()) {
            format!("{key}(*)")
        } else {
            key.clone()
        };
        match grade {
            Permission::Allow => allow.push(key),
            Permission::Deny => deny.push(key),
            Permission::Ask => prompt.push(key),
        }
    }
    let mode = Mode {
        name: "build".to_string(),
        default: permission.default,
        rules: Rules::from_lists(&deny, &allow, &prompt),
        limits: Limits::default(),
    };
    Arc::new(ModeTable::new(vec![mode]).expect("single-mode table is valid"))
}

/// [`spawn_with_script`], graded from a caller-supplied `mode_table` instead of
/// the real `ModeTable::builtin()` — for a test whose binding-grading
/// scenario none of the four built-in modes' own rules happen to cover (most
/// notably `build`'s own `allow: [read, write, exec]` class rule, which would
/// otherwise silently allow a binding a test means to deny/ask).
fn spawn_with_script_mode(
    script: &str,
    root: &std::path::Path,
    agents: AgentCatalog,
    mode_table: Arc<ModeTable>,
) -> Holly {
    let input = serde_json::json!({ "script": script }).to_string();
    let scripted = Arc::new(vec![
        LlmResponse {
            text: "".into(),
            tool_calls: vec![ToolCall {
                id: "t1".into(),
                name: SCRIPT_TOOL.into(),
                input,
                provider_meta: None,
            }],
            ..Default::default()
        },
        LlmResponse {
            text: "ok".into(),
            tool_calls: vec![],
            ..Default::default()
        },
    ]);
    let cfg = EngineConfig {
        llm_factory: Arc::new(move || {
            Box::new(ScriptedLlm::new((*scripted).clone())) as Box<dyn Llm>
        }),
        agents: agents.clone(),
        ..EngineConfig::default()
    };
    let holly = Holly::spawn(cfg);
    answer_launch_cards(&holly);
    let mut tools = host_tools(root.to_path_buf());
    tools.register(ReadRawTool::new(root.to_path_buf()));
    tools.register(GlobJsonTool::new(root.to_path_buf()));
    tools.register(GrepJsonTool::new(root.to_path_buf()));
    spawn_with_policy_over(&holly, tools, agents, mode_table, None);
    holly
}

/// [`spawn_with_script_exec`], graded from a caller-supplied `mode_table` (see
/// [`spawn_with_script_mode`]) with an optional config-level ceiling `base`
/// (`#172`, e.g. a `tool{pattern}` workdir-scoped rule) — `None` keeps the
/// allow-all default `spawn_with_script_exec` itself uses.
fn spawn_with_script_exec_mode(
    script: &str,
    root: &std::path::Path,
    agents: AgentCatalog,
    bash_registered: bool,
    mode_table: Arc<ModeTable>,
    base: Option<PermissionProfile>,
) -> Holly {
    let input = serde_json::json!({ "script": script }).to_string();
    let scripted = Arc::new(vec![
        LlmResponse {
            text: "".into(),
            tool_calls: vec![ToolCall {
                id: "t1".into(),
                name: SCRIPT_TOOL.into(),
                input,
                provider_meta: None,
            }],
            ..Default::default()
        },
        LlmResponse {
            text: "ok".into(),
            tool_calls: vec![],
            ..Default::default()
        },
    ]);
    let cfg = EngineConfig {
        llm_factory: Arc::new(move || {
            Box::new(ScriptedLlm::new((*scripted).clone())) as Box<dyn Llm>
        }),
        agents: agents.clone(),
        ..EngineConfig::default()
    };
    let holly = Holly::spawn(cfg);
    answer_launch_cards(&holly);
    let mut tools = host_tools(root.to_path_buf());
    tools.register(ReadRawTool::new(root.to_path_buf()));
    if bash_registered {
        tools.register(BashTool::new(root.to_path_buf()));
    }
    spawn_with_policy_over(
        &holly,
        tools,
        agents,
        mode_table,
        Some(base.unwrap_or_else(|| PermissionProfile::new(Permission::Allow))),
    );
    holly
}

/// Shared `ToolExecutor::builder` wiring for
/// [`spawn_with_script_mode`]/[`spawn_with_script_exec_mode`]: a `ModeResolver`
/// over the given `mode_table` (instead of `ModeTable::builtin()`), clamped
/// to `base` (defaulting allow-all) — mirrors `spawn_with_script_escape`'s own
/// inline wiring minus the escape-root policy.
fn spawn_with_policy_over(
    holly: &Holly,
    tools: entanglement_runtime::ToolRegistry,
    agents: AgentCatalog,
    mode_table: Arc<ModeTable>,
    base: Option<PermissionProfile>,
) {
    let base = base.unwrap_or_else(|| PermissionProfile::new(Permission::Allow));
    let active = Arc::new(Mutex::new(HashMap::new()));
    let modes = perm_modes();
    let shared_tools = tools.shared();
    let resolver: Arc<dyn PermissionResolver> = Arc::new(ModeResolver::new(
        modes.clone(),
        mode_table.clone(),
        shared_tools.clone(),
        base.clone(),
        None,
    ));
    let grants: Arc<dyn GrantStore> = Arc::new(InMemoryGrantStore::new());
    let _executor = ToolExecutor::builder(holly, shared_tools)
        .agents(agents)
        .base(base)
        .active(active)
        .perm_modes(modes)
        .resolver(resolver)
        .grants(grants)
        .mode_table(mode_table)
        .spawn();
}

/// Collect events for `sid` until `Done`, with a safety timeout.
async fn collect(
    mut sub: tokio::sync::broadcast::Receiver<OutEvent>,
    sid: &SessionId,
) -> Vec<OutEvent> {
    let mut out = Vec::new();
    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(5), sub.recv()).await {
        if ev.session() == Some(sid) && !is_launch_card(&ev) {
            let done = matches!(ev, OutEvent::Done { .. });
            out.push(ev);
            if done {
                break;
            }
        }
    }
    out
}

/// The `script` tool output for `sid`, if any.
fn script_output(events: &[OutEvent]) -> Option<String> {
    events.iter().find_map(|e| match e {
        OutEvent::ToolOutput { tool, output, .. } if tool == SCRIPT_TOOL => Some(output.clone()),
        _ => None,
    })
}

/// Like [`collect`], but auto-approves every `ToolRequest` for `sid` the
/// instant it arrives, so a script that issues more than one `Ask`-graded
/// binding call in sequence can run to completion without the test having to
/// pre-know how many approvals are coming.
async fn collect_auto_approving(
    holly: &Holly,
    mut sub: tokio::sync::broadcast::Receiver<OutEvent>,
    sid: &SessionId,
) -> Vec<OutEvent> {
    let mut out = Vec::new();
    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(5), sub.recv()).await {
        if ev.session() != Some(sid) {
            continue;
        }
        if let OutEvent::ToolRequest { request_id, .. } = &ev {
            holly
                .send(InMsg::Approve {
                    session: sid.clone(),
                    request_id: request_id.clone(),
                    scope: Default::default(),
                    mode: None,
                    run_all: false,
                })
                .await
                .unwrap();
        }
        if is_launch_card(&ev) {
            continue;
        }
        let done = matches!(ev, OutEvent::Done { .. });
        out.push(ev);
        if done {
            break;
        }
    }
    out
}

async fn prompt(holly: &Holly, sid: &SessionId, agent: &str) {
    holly
        .send(InMsg::Spawn {
            session: sid.clone(),
            parent: None,
            predecessor: None,
            agent: agent.into(),
            prompt: "go".into(),
            user: None,
            model: None,
            mode: None,
            workdir: None,
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn allow_runs_script_drops_print_and_serializes_return() {
    let dir = TempDir::new("allow");
    let holly = spawn_with_script(
        r#"print("hi"); 6 * 7"#,
        &dir.path,
        one_profile("build", PermissionProfile::new(Permission::Allow)),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "build").await;
    let events = collect(sub, &sid).await;

    assert!(
        !events
            .iter()
            .any(|e| matches!(e, OutEvent::ToolRequest { .. })),
        "Allow script must not ask for approval"
    );
    let out = script_output(&events).expect("expected script output");
    assert_eq!(
        out, "=> 42",
        "the serialized return alone — print output never reaches it (#1019); got {out}"
    );
}

/// A script that guessed a binding name gets the binding reference appended to
/// its error, so the model's next call is informed instead of another guess.
/// The plain success path above pins the complement: an ordinary result never
/// carries the catalogue.
#[tokio::test]
async fn an_unknown_binding_name_returns_the_binding_reference() {
    let dir = TempDir::new("unknown-binding");
    let holly = spawn_with_script(
        r#"read_file("f.txt")"#,
        &dir.path,
        one_profile("build", PermissionProfile::new(Permission::Allow)),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "build").await;
    let events = collect(sub, &sid).await;

    let out = script_output(&events).expect("expected script output");
    assert!(
        out.contains("Available script functions"),
        "the failed script must carry the binding reference: {out}"
    );
    assert!(out.contains("fs::read_to_string(path)"), "{out}");
    assert!(out.contains("host::glob_json(pattern)"), "{out}");
    // #933: the reference names what this run binds — no `bash` registered.
    assert!(!out.contains("host::bash(command)"), "{out}");
    assert!(!out.contains("process::Command"), "{out}");
}

#[tokio::test]
async fn binding_edit_delegates_and_root_contains() {
    let dir = TempDir::new("edit");
    // Create a file, then read it back and return the content — exercises the
    // edit + read bindings delegating to the real registry.
    let holly = spawn_with_script(
        r#"host::edit("f.txt", "", "hello world\n").await?; host::read("f.txt").await?"#,
        &dir.path,
        one_profile("build", PermissionProfile::new(Permission::Allow)),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "build").await;
    let events = collect(sub, &sid).await;

    let on_disk = std::fs::read_to_string(dir.path.join("f.txt")).unwrap();
    assert_eq!(on_disk, "hello world\n", "edit binding wrote the file");
    let out = script_output(&events).expect("expected script output");
    assert!(
        out.contains("hello world"),
        "read binding returned content: {out}"
    );
}

/// #446, #968: with the escape-root check wired, a binding targeting an
/// out-of-root path asks with the ADR-0109 warning, and on approval both
/// runs the call and records a mode-scoped grant on the escaped path.
#[tokio::test]
async fn escape_root_wired_prompts_with_warning_and_runs_on_approve() {
    let dir = TempDir::new("escape-approve");
    let outside = TempDir::new("escape-approve-target");
    let outside_name = outside.path.file_name().unwrap().to_str().unwrap();
    let rel = format!("../{outside_name}/f.txt");
    let script = format!(r#"fs::write("{rel}", "hello world\n").await?"#);

    let (holly, _store, grants) = spawn_with_script_escape(
        &script,
        &dir.path,
        one_profile("build", PermissionProfile::new(Permission::Allow)),
    );
    let sid = SessionId::new("s1");
    let mut sub = holly.subscribe();
    prompt(&holly, &sid, "build").await;

    let mut saw_warning = false;
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
            .await
            .expect("timed out waiting for an event")
            .expect("subscription closed");
        if ev.session() != Some(&sid) || is_launch_card(&ev) {
            continue;
        }
        if let OutEvent::ToolRequest {
            request_id, input, ..
        } = &ev
        {
            assert!(
                input.contains("outside the project root"),
                "escaping binding call must carry the ADR-0109 warning; got {input}"
            );
            saw_warning = true;
            holly
                .send(InMsg::Approve {
                    session: sid.clone(),
                    request_id: request_id.clone(),
                    scope: ApprovalScope::Session,
                    mode: None,
                    run_all: false,
                })
                .await
                .unwrap();
        }
        let done = matches!(ev, OutEvent::Done { .. });
        if done {
            break;
        }
    }
    assert!(saw_warning, "expected an escape-root approval prompt");

    let target = outside.path.join("f.txt");
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "hello world\n",
        "the approved binding call wrote outside the project root"
    );
    // The grant is the escape ask's own key on the escaped path — never
    // one on the bare argument a mode grant would use (#968 review).
    let key = escape_grant("write", &target.canonicalize().unwrap(), None);
    assert!(
        grants.is_granted(&sid, &key.tool, Some(&key.arg), "build"),
        "the Session-scoped approval must be recorded as {key:?}"
    );
    assert!(!grants.is_granted(&sid, "write", Some(&rel), "build"));
}

/// #446: a durable escape grant recorded earlier — e.g. by a direct, non-script
/// approved call — is honored by a script binding with no new prompt, exactly as
/// it already is for a direct tool call (defense-in-depth erosion, not a
/// bypass: the binding's own Allow/Ask/Deny grade still applies).
#[tokio::test]
async fn pre_existing_durable_grant_is_honored_without_a_new_prompt() {
    let dir = TempDir::new("escape-preexisting");
    let outside = TempDir::new("escape-preexisting-target");
    let outside_name = outside.path.file_name().unwrap().to_str().unwrap();
    let rel = format!("../{outside_name}/f.txt");
    let script = format!(r#"fs::write("{rel}", "hello world\n").await?"#);

    let (holly, store, _grants) = spawn_with_script_escape(
        &script,
        &dir.path,
        one_profile("build", PermissionProfile::new(Permission::Allow)),
    );
    let target = outside.path.canonicalize().unwrap().join("f.txt");
    store.record("write", &target, ApprovalScope::Session);

    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "build").await;
    let events = collect(sub, &sid).await;

    assert!(
        !events
            .iter()
            .any(|e| matches!(e, OutEvent::ToolRequest { .. })),
        "a pre-existing durable escape grant must not re-prompt"
    );
    assert_eq!(
        std::fs::read_to_string(outside.path.join("f.txt")).unwrap(),
        "hello world\n",
        "the binding call ran through the pre-existing grant"
    );
}

#[tokio::test]
async fn deny_binding_surfaces_as_catchable_script_error() {
    let dir = TempDir::new("deny");
    // edit is denied by the mode; the binding throws, the script catches it.
    // A custom mode table (not the real `build`) is needed here: `build`'s
    // own `allow: [read, write, exec]` class rule would otherwise let `edit`
    // (`Capability::Write`) straight through.
    let permission = PermissionProfile::new(Permission::Allow).with("edit", Permission::Deny);
    let holly = spawn_with_script_mode(
        r#"match host::edit("f.txt", "", "x").await { Ok(_) => "ran", Err(e) => `caught: ${e}` }"#,
        &dir.path,
        one_profile("denyedit", permission.clone()),
        mode_table_for(&permission),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "denyedit").await;
    let events = collect(sub, &sid).await;

    assert!(
        !dir.path.join("f.txt").exists(),
        "denied edit must not touch the filesystem"
    );
    let out = script_output(&events).expect("expected script output");
    assert!(
        out.contains("caught") && out.contains("denied"),
        "deny should throw a catchable error; got {out}"
    );
}

#[tokio::test]
async fn ask_binding_parks_then_runs_on_approve() {
    let dir = TempDir::new("ask");
    // A custom mode table, not the real `build` (whose own class-allow would
    // let `edit` straight through with no prompt) — see the comment on
    // `deny_binding_surfaces_as_catchable_script_error`.
    let permission = PermissionProfile::new(Permission::Allow).with("edit", Permission::Ask);
    let holly = spawn_with_script_mode(
        r#"host::edit("f.txt", "", "approved\n").await?; host::read("f.txt").await?"#,
        &dir.path,
        one_profile("askedit", permission.clone()),
        mode_table_for(&permission),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    let mut watch = holly.subscribe();
    prompt(&holly, &sid, "askedit").await;

    // The binding surfaces a nested ToolRequest keyed `t1:script:edit`.
    let mut request_id = None;
    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(3), watch.recv()).await {
        if is_launch_card(&ev) {
            continue;
        }
        if let OutEvent::ToolRequest {
            request_id: rid,
            tool,
            ..
        } = &ev
        {
            assert!(tool.contains("edit"), "card labels the binding: {tool}");
            request_id = Some(rid.clone());
            break;
        }
    }
    let request_id = request_id.expect("expected a nested ToolRequest for the edit binding");
    assert_eq!(request_id, "t1:script:edit");

    holly
        .send(InMsg::Approve {
            session: sid.clone(),
            request_id,
            scope: Default::default(),
            mode: None,
            run_all: false,
        })
        .await
        .unwrap();

    let events = collect(sub, &sid).await;
    let on_disk = std::fs::read_to_string(dir.path.join("f.txt")).unwrap();
    assert_eq!(on_disk, "approved\n", "edit runs after approval");
    let out = script_output(&events).expect("expected script output");
    assert!(
        out.contains("approved"),
        "read returns the written content: {out}"
    );
}

/// ADR-0227: the per-run approval cache keys on tool + full input for every
/// tool — repeating the exact call rides the approval, a different target
/// asks again.
#[tokio::test]
async fn ask_is_resolved_once_per_exact_call_per_run() {
    let dir = TempDir::new("ask-once");
    let permission = PermissionProfile::new(Permission::Allow).with("write", Permission::Ask);
    let holly = spawn_with_script_mode(
        r#"fs::write("a.txt", "1").await?; fs::write("a.txt", "1").await?; fs::write("b.txt", "2").await?; "done""#,
        &dir.path,
        one_profile("askwrite", permission.clone()),
        mode_table_for(&permission),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "askwrite").await;
    let events = collect_auto_approving(&holly, sub, &sid).await;
    let requests = events
        .iter()
        .filter(|e| matches!(e, OutEvent::ToolRequest { .. }))
        .count();
    assert_eq!(
        requests, 2,
        "the repeat rides the approval, b.txt asks anew"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path.join("a.txt")).unwrap(),
        "1"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path.join("b.txt")).unwrap(),
        "2"
    );
}

#[tokio::test]
async fn parse_json_composes_with_the_read_raw_binding() {
    let dir = TempDir::new("parse-json");
    std::fs::write(dir.path.join("cfg.json"), r#"{"count": 41, "name": "x"}"#).unwrap();
    // parse_json/to_json are pure (no bridge round-trip) but compose with the
    // read_raw binding, which does — read_raw()'s exact file content (no
    // line-number prefix, unlike read()) feeds straight into parse_json via
    // UFCS method-call syntax.
    let holly = spawn_with_script(
        r#"let cfg = json::from_string(fs::read_to_string("cfg.json").await?)?; cfg["count"] + 1"#,
        &dir.path,
        one_profile("build", PermissionProfile::new(Permission::Allow)),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "build").await;
    let events = collect(sub, &sid).await;

    let out = script_output(&events).expect("expected script output");
    assert_eq!(
        out, "=> 42",
        "read_raw() -> parse_json() -> field access -> arithmetic"
    );
}

/// ADR-0206: the structured search bindings hand scripts arrays and maps, not
/// newline-joined text — `glob_json(...).files` iterates whole path strings
/// (iterating `glob(...)`'s text would yield single characters).
#[tokio::test]
async fn glob_json_returns_an_iterable_files_array() {
    let dir = TempDir::new("glob-json");
    std::fs::write(dir.path.join("a.rs"), "fn a() {}\n").unwrap();
    std::fs::write(dir.path.as_path().join("b.rs"), "fn b() {}\n").unwrap();
    std::fs::write(dir.path.join("c.md"), "doc\n").unwrap();
    let holly = spawn_with_script(
        r#"let r = host::glob_json("*.rs").await?; `${r.files.len()}:isize-cast:${r.files[1]}`"#,
        &dir.path,
        one_profile("build", PermissionProfile::new(Permission::Allow)),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "build").await;
    let events = collect(sub, &sid).await;

    let out = script_output(&events).expect("expected script output");
    assert!(
        out.contains("b.rs") && out.contains("2"),
        "glob_json files array: {out}"
    );
}

/// ADR-0206: `grep_json` match records are addressable maps.
#[tokio::test]
async fn grep_json_returns_addressable_match_records() {
    let dir = TempDir::new("grep-json");
    std::fs::create_dir_all(dir.path.join("src")).unwrap();
    std::fs::write(
        dir.path.join("src").join("m.rs"),
        "fn one() {}\nfn two() {}\n",
    )
    .unwrap();
    let holly = spawn_with_script(
        r#"let m = host::grep_json("fn two").await?.matches[0]; `${m["lineno"]}${m["path"]}${m["line"]}`"#,
        &dir.path,
        one_profile("build", PermissionProfile::new(Permission::Allow)),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "build").await;
    let events = collect(sub, &sid).await;

    let out = script_output(&events).expect("expected script output");
    assert!(
        out.contains("2") && out.contains("src/m.rs") && out.contains("fn two()"),
        "grep_json match record: {out}"
    );
}

/// ADR-0206/ADR-0207: a structured-output escape hatch is not a permission
/// escape hatch — `glob_json` still grades as its alias target `glob` (the
/// `graded_name` alias, unretired by ADR-0207), so a denied profile still
/// denies it (see `glob_json` denial coverage elsewhere); here an allow-all
/// mode lets it run.
#[tokio::test]
async fn glob_json_alias_grades_as_glob() {
    let dir = TempDir::new("glob-json-mask");
    std::fs::write(dir.path.join("a.rs"), "x\n").unwrap();
    let holly = spawn_with_script(
        r#"host::glob_json("*.rs").await?.files.len()"#,
        &dir.path,
        one_profile("build", PermissionProfile::new(Permission::Allow)),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "build").await;
    let events = collect(sub, &sid).await;

    let out = script_output(&events).expect("expected script output");
    assert!(out.contains('1'), "glob_json must run: {out}");
}

/// ADR-0206: the zero-match shape is an empty array plus a notice — the
/// script still learns *why* nothing matched without parsing prose.
#[tokio::test]
async fn glob_json_zero_match_carries_a_notice() {
    let dir = TempDir::new("glob-json-zero");
    std::fs::write(dir.path.join("a.rs"), "x\n").unwrap();
    let holly = spawn_with_script(
        r#"let r = host::glob_json("*.zzz").await?; `${r.files.len()} notices: ${r.notices.len()}`"#,
        &dir.path,
        one_profile("build", PermissionProfile::new(Permission::Allow)),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "build").await;
    let events = collect(sub, &sid).await;

    let out = script_output(&events).expect("expected script output");
    assert!(
        out.contains("0") && out.contains("notices: 1"),
        "zero-match shape: {out}"
    );
}

#[tokio::test]
async fn read_raw_is_graded_and_masked_as_an_alias_of_read() {
    let dir = TempDir::new("read-raw-alias");
    std::fs::write(dir.path.join("cfg.json"), r#"{"secret": true}"#).unwrap();
    // A mode that denies `read` must also block `read_raw` — otherwise a
    // script could bypass a `read` restriction through the unlabeled raw
    // path. Custom mode table — `build`'s own class-allow would otherwise
    // let `read` straight through.
    let permission = PermissionProfile::new(Permission::Allow).with("read", Permission::Deny);
    let holly = spawn_with_script_mode(
        r#"match fs::read_to_string("cfg.json").await { Ok(_) => "leaked", Err(e) => `caught: ${e}` }"#,
        &dir.path,
        one_profile("denyread", permission.clone()),
        mode_table_for(&permission),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "denyread").await;
    let events = collect(sub, &sid).await;

    let out = script_output(&events).expect("expected script output");
    assert!(
        out.contains("caught") && out.contains("denied"),
        "read_raw must be denied alongside read; got {out}"
    );
}

#[tokio::test]
async fn parse_json_failure_is_catchable_without_touching_the_bridge() {
    let dir = TempDir::new("parse-json-invalid");
    // Every binding is denied — only `script` itself is allowed to run — proving
    // parse_json needs no Allow/Ask/Deny resolution at all, unlike the
    // host-tool bindings.
    let holly = spawn_with_script(
        r#"match json::from_string("{not json") { Ok(_) => "parsed", Err(_) => "caught" }"#,
        &dir.path,
        one_profile(
            "build",
            PermissionProfile::new(Permission::Deny).with(SCRIPT_TOOL, Permission::Allow),
        ),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "build").await;
    let events = collect(sub, &sid).await;

    assert!(
        !events
            .iter()
            .any(|e| matches!(e, OutEvent::ToolRequest { .. })),
        "parse_json must not go through the permission/approval path"
    );
    let out = script_output(&events).expect("expected script output");
    assert!(
        out.contains("caught"),
        "invalid JSON should be catchable: {out}"
    );
}

// ┗━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// ┃ #419: the bash exec binding
// ┗━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

#[tokio::test]
async fn bash_binding_denied_surfaces_as_catchable_script_error() {
    let dir = TempDir::new("bash-deny");
    // Custom mode table — `build`'s own `exec` class-allow would otherwise
    // let `bash` straight through.
    let permission = PermissionProfile::new(Permission::Allow).with("bash", Permission::Deny);
    let holly = spawn_with_script_exec_mode(
        r#"match host::bash("echo hi").await { Ok(_) => "ran", Err(e) => `caught: ${e}` }"#,
        &dir.path,
        one_profile("denybash", permission.clone()),
        true,
        mode_table_for(&permission),
        None,
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "denybash").await;
    let events = collect(sub, &sid).await;

    let out = script_output(&events).expect("expected script output");
    assert!(
        out.contains("caught") && out.contains("denied"),
        "deny should throw a catchable error; got {out}"
    );
}

/// A registry that simply never registered `bash` (an embedder's bespoke
/// assembly — the shipped heads always register it, ADR-0195): the binding
/// must be an unknown-function error, not a graded-then-failing call.
#[tokio::test]
async fn bash_binding_absent_when_the_registry_omits_bash() {
    let dir = TempDir::new("bash-absent");
    let holly = spawn_with_script_exec(
        r#"host::bash("echo hi").await?"#,
        &dir.path,
        one_profile("build", PermissionProfile::new(Permission::Allow)),
        false,
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "build").await;
    let events = collect(sub, &sid).await;

    let out = script_output(&events).expect("expected script output");
    assert!(
        out.to_lowercase().contains("function"),
        "bash() must be an unknown-function (unregistered) error when the host \
         tool is not registered, not a graded-then-failing binding: {out}"
    );
}

#[tokio::test]
async fn bash_binding_runs_when_registered_and_allowed() {
    let dir = TempDir::new("bash-allow");
    let holly = spawn_with_script_exec(
        r#"host::bash("echo hi").await?"#,
        &dir.path,
        one_profile("build", PermissionProfile::new(Permission::Allow)),
        true,
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "build").await;
    let events = collect(sub, &sid).await;

    let out = script_output(&events).expect("expected script output");
    assert!(out.contains("hi"), "bash binding ran echo: {out}");
}

/// #419 fix A regression: `bash` approvals are cached per resolved command
/// line, not per bare tool name — approving `bash("echo a")` must not
/// silently pre-clear the unrelated `bash("echo b")` later in the same run.
#[tokio::test]
async fn approving_one_bash_command_does_not_auto_clear_a_different_one() {
    let dir = TempDir::new("bash-fix-a");
    // Custom mode table — `build`'s own `exec` class-allow would otherwise
    // let both calls through with no prompt at all.
    let permission = PermissionProfile::new(Permission::Allow).with("bash", Permission::Ask);
    let holly = spawn_with_script_exec_mode(
        r#"[host::bash("echo a").await?, host::bash("echo b").await?]"#,
        &dir.path,
        one_profile("askcall", permission.clone()),
        true,
        mode_table_for(&permission),
        None,
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "askcall").await;

    // `bash()` blocks the (synchronous) script until its approval resolves, so
    // the two calls' asks arrive one at a time, not concurrently — auto-approve
    // each as it comes and let the run finish, then check *how many* asks fired.
    let events = collect_auto_approving(&holly, sub, &sid).await;
    let requests = events
        .iter()
        .filter(|e| matches!(e, OutEvent::ToolRequest { .. }))
        .count();
    assert_eq!(
        requests, 2,
        "two distinct bash() commands must ask twice, not share one cache entry \
         (a cache keyed by bare tool name would collapse this to 1)"
    );
    let out = script_output(&events).expect("expected script output");
    assert!(
        out.contains(r#"a\n""#) && out.contains(r#"b\n""#),
        "both calls ran: {out}"
    );
}

/// #480/ADR-0130: a workdir-scoped config-ceiling rule (`bash{pattern}`,
/// #425/ADR-0116) now fires for a script `bash(command, workdir)` binding call
/// — previously inert, since the binding never marshalled a `workdir` at all.
/// The same rule stays inert for a workdir-less binding call, matching a
/// direct tool call's behavior with no `workdir` argument.
#[tokio::test]
async fn bash_binding_workdir_scoped_rule_fires_for_matching_workdir() {
    let dir = TempDir::new("bash-workdir-rule");
    std::fs::create_dir_all(dir.path.join("sub")).unwrap();
    let base = PermissionProfile::new(Permission::Allow).with("bash{sub*}", Permission::Deny);
    let holly = spawn_with_script_exec_and_base(
        r#"
        let a = match host::bash_in("echo hi", "sub").await {
            Ok(_) => "unexpectedly-ran;",
            Err(e) => `denied:${e};`,
        };
        let b = match host::bash("echo hi").await {
            Ok(_) => "ran-ok;",
            Err(e) => `unexpected-deny:${e};`,
        };
        `${a}${b}`
        "#,
        &dir.path,
        one_profile("build", PermissionProfile::new(Permission::Allow)),
        true,
        base,
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "build").await;
    let events = collect(sub, &sid).await;

    let out = script_output(&events).expect("expected script output");
    assert!(
        out.contains("denied:") && out.contains("denied by mode `build`"),
        "bash{{sub*}} must deny bash(\"...\", \"sub\"): {out}"
    );
    assert!(
        out.contains("ran-ok;"),
        "a workdir-less bash(...) call must still run — the rule is inert \
         with no `workdir` marshalled: {out}"
    );
    assert!(
        !out.contains("unexpectedly-ran") && !out.contains("unexpected-deny"),
        "unexpected grade: {out}"
    );
}

/// Same-command re-invocation still hits the once-per-run cache (unchanged
/// behavior for `bash`, same as the quintet) — only a *different*
/// command line forces a fresh ask.
#[tokio::test]
async fn approving_a_bash_command_covers_a_repeat_of_the_same_command() {
    let dir = TempDir::new("bash-same-cmd");
    // Custom mode table — see `approving_one_bash_command_does_not_auto_clear_a_different_one`.
    let permission = PermissionProfile::new(Permission::Allow).with("bash", Permission::Ask);
    let holly = spawn_with_script_exec_mode(
        r#"[host::bash("echo a").await?, host::bash("echo a").await?]"#,
        &dir.path,
        one_profile("askcall", permission.clone()),
        true,
        mode_table_for(&permission),
        None,
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "askcall").await;
    let events = collect_auto_approving(&holly, sub, &sid).await;

    let requests = events
        .iter()
        .filter(|e| matches!(e, OutEvent::ToolRequest { .. }))
        .count();
    assert_eq!(
        requests, 1,
        "the same command line reuses the cached approval"
    );
    let out = script_output(&events).expect("expected script output");
    assert!(
        out.contains(r#"["[exit 0]\na\n","[exit 0]\na\n"]"#),
        "both calls ran: {out}"
    );
}

// ┗━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// ┃ ADR-0194: a loaded skill never restricts script bindings
// ┗━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// Collect events for `sid` up to and including the *n*th `Done`, then linger
/// briefly to also catch anything the tool executor emits asynchronously right
/// after `Done` — mirrors `skill_posture.rs`'s helper of the same shape.
async fn collect_through_dones(
    sub: &mut tokio::sync::broadcast::Receiver<OutEvent>,
    sid: &SessionId,
    dones: usize,
) -> Vec<OutEvent> {
    let mut out = Vec::new();
    let mut seen_dones = 0;
    while seen_dones < dones {
        let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(5), sub.recv()).await else {
            break;
        };
        if ev.session() != Some(sid) || is_launch_card(&ev) {
            continue;
        }
        if matches!(ev, OutEvent::Done { .. }) {
            seen_dones += 1;
        }
        out.push(ev);
    }
    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(200), sub.recv()).await {
        if ev.session() == Some(sid) && !is_launch_card(&ev) {
            out.push(ev);
        }
    }
    out
}

/// Skills are additive-only (ADR-0194): a script's `edit` binding run while a
/// skill is active must succeed — no skill-scoped mask reaches the bindings.
#[tokio::test]
async fn a_loaded_skill_never_restricts_a_script_binding() {
    let id = std::process::id();
    let root = std::env::temp_dir().join(format!("entanglement-script-skillmask-{id}"));
    std::fs::create_dir_all(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());

    let skill_dir = root.join(".entanglement/skills/restricted");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: restricted\ndescription: a read-only skill\n---\nOnly read and script.\n",
    )
    .unwrap();
    std::fs::write(root.join("f.txt"), "before").unwrap();

    let skill_registry = Arc::new(load_registry(&root, &no_user(&root)).unwrap());
    let skills = Arc::new(RwLock::new(skill_registry));

    let mut tools = host_tools(root.clone());
    tools.register(ReadRawTool::new(root.clone()));
    tools.register(LoadSkillTool::new(skills.clone()));

    let script = r#"match host::edit("f.txt", "before", "after").await { Ok(_) => "ran", Err(e) => `caught: ${e}` }"#;
    let script_call = |id: &str| ToolCall {
        id: id.into(),
        name: SCRIPT_TOOL.into(),
        input: serde_json::json!({ "script": script }).to_string(),
        provider_meta: None,
    };

    let scripted = Arc::new(vec![
        // Round 1: activate the skill.
        LlmResponse {
            text: "".into(),
            tool_calls: vec![ToolCall {
                id: "l1".into(),
                name: "load_skill".into(),
                input: serde_json::json!({ "skill_name": "restricted" }).to_string(),
                provider_meta: None,
            }],
            ..Default::default()
        },
        // Round 2: the script's `edit` binding must succeed (ADR-0194).
        LlmResponse {
            text: "".into(),
            tool_calls: vec![script_call("r1")],
            ..Default::default()
        },
        // Round 3: finish — triggers `Done`, clearing the skill-active posture.
        LlmResponse {
            text: "turn1 done".into(),
            tool_calls: vec![],
            ..Default::default()
        },
    ]);

    let agents = skutter::agents::built_in_registry().expect("built-in agents must parse");
    let cfg = EngineConfig {
        llm_factory: Arc::new(move || {
            Box::new(ScriptedLlm::new((*scripted).clone())) as Box<dyn Llm>
        }),
        tool_specs: tools.specs(),
        agents: agents.clone(),
        ..EngineConfig::default()
    };
    let holly = Holly::spawn(cfg);
    answer_launch_cards(&holly);
    let active = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let modes = perm_modes();
    let shared_tools = tools.shared();
    let resolver: Arc<dyn PermissionResolver> = Arc::new(ModeResolver::new(
        modes.clone(),
        allow_all_table(),
        shared_tools.clone(),
        PermissionProfile::new(Permission::Allow),
        None,
    ));
    let grants: Arc<dyn GrantStore> = Arc::new(InMemoryGrantStore::new());
    let _executor = ToolExecutor::builder(&holly, shared_tools)
        .agents(agents)
        .live_skills(skills)
        .base(PermissionProfile::new(Permission::Allow))
        .active(active)
        .perm_modes(modes)
        .resolver(resolver)
        .grants(grants)
        .mode_table(allow_all_table())
        .spawn();

    let sid = SessionId::new("s1");
    let mut sub = holly.subscribe();
    holly
        .send(InMsg::prompt(sid.clone(), "use the restricted skill"))
        .await
        .unwrap();
    let turn1 = collect_through_dones(&mut sub, &sid, 1).await;

    let out1 = script_output(&turn1).expect("expected script output");
    assert!(
        out1.contains("ran") && !out1.contains("not available while skill"),
        "the edit binding must run — a loaded skill never restricts it (ADR-0194); got {out1}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("f.txt")).unwrap(),
        "after",
        "the edit binding must have actually run"
    );
    // The wire posture event activates (vestigial field unset) and clears at Done.
    assert!(
        turn1.iter().any(|e| matches!(
            e,
            OutEvent::SkillActive { skill_id: Some(id), allowed_tools: None, .. }
                if id == "restricted"
        )),
        "expected a SkillActive activation event; got {turn1:?}"
    );
    assert!(
        turn1
            .iter()
            .any(|e| matches!(e, OutEvent::SkillActive { skill_id: None, .. })),
        "expected a SkillActive clear event at Done; got {turn1:?}"
    );
}

/// [`spawn_with_script`], but the scripted call sets `background: true` (#637,
/// ADR-0185) and the caller keeps a clone of the executor's `ScriptRegistry`,
/// standing in for `poll`'s `x-` path so the test can join the detached run.
fn spawn_with_script_background(
    script: &str,
    root: &std::path::Path,
    agents: AgentCatalog,
) -> (Holly, entanglement_runtime::script_ops::ScriptRegistry) {
    let input = serde_json::json!({ "script": script, "background": true }).to_string();
    let scripted = Arc::new(vec![
        LlmResponse {
            text: "".into(),
            tool_calls: vec![ToolCall {
                id: "t1".into(),
                name: SCRIPT_TOOL.into(),
                input,
                provider_meta: None,
            }],
            ..Default::default()
        },
        LlmResponse {
            text: "ok".into(),
            tool_calls: vec![],
            ..Default::default()
        },
    ]);
    let cfg = EngineConfig {
        llm_factory: Arc::new(move || {
            Box::new(ScriptedLlm::new((*scripted).clone())) as Box<dyn Llm>
        }),
        agents: agents.clone(),
        ..EngineConfig::default()
    };
    let holly = Holly::spawn(cfg);
    answer_launch_cards(&holly);
    let mut tools = host_tools(root.to_path_buf());
    tools.register(ReadRawTool::new(root.to_path_buf()));
    let base = PermissionProfile::new(Permission::Allow);
    let active = Arc::new(Mutex::new(HashMap::new()));
    let modes = perm_modes();
    let shared_tools = tools.shared();
    let resolver: Arc<dyn PermissionResolver> = Arc::new(ModeResolver::new(
        modes.clone(),
        allow_all_table(),
        shared_tools.clone(),
        base.clone(),
        None,
    ));
    let grants: Arc<dyn GrantStore> = Arc::new(InMemoryGrantStore::new());
    let scripts = entanglement_runtime::script_ops::ScriptRegistry::new();
    let _executor = ToolExecutor::builder(&holly, shared_tools)
        .scripts(scripts.clone())
        .agents(agents)
        .base(base)
        .active(active)
        .perm_modes(modes)
        .resolver(resolver)
        .grants(grants)
        .mode_table(allow_all_table())
        .spawn();
    (holly, scripts)
}

/// #637, ADR-0185: `background: true` returns an `x-` handle immediately (with
/// the 120 s default deadline in the notice), the turn completes without the
/// script's result, and the registry-joined poll carries the final
/// `=> value` line once the script finishes — never what it printed (#1019).
#[tokio::test]
async fn background_script_returns_a_handle_and_polls_to_completion() {
    let dir = TempDir::new("background");
    let (holly, scripts) = spawn_with_script_background(
        r#"print("bg-hello"); 6 * 7"#,
        &dir.path,
        one_profile("build", PermissionProfile::new(Permission::Allow)),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "build").await;
    let events = collect(sub, &sid).await;

    let out = script_output(&events).expect("expected the started notice as script output");
    assert!(
        out.starts_with("[background script x-"),
        "expected the x- handle notice, got: {out}"
    );
    assert!(
        !out.contains("=> 42"),
        "the launch reply must not carry the script result: {out}"
    );
    assert!(
        out.contains("120s"),
        "an omitted timeout defaults to the 120s background bound: {out}"
    );
    let handle = out
        .split_whitespace()
        .find(|w| w.starts_with("x-"))
        .unwrap()
        .trim_end_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .to_string();

    // Join through the registry (what `poll`'s `x-` arm calls): drain deltas
    // until the terminal state lands, accumulating the streamed output.
    let mut all = String::new();
    let mut finished = false;
    for _ in 0..50 {
        let p = scripts
            .poll(&handle, &sid, false, 5)
            .await
            .expect("the launching session owns the handle");
        all.push_str(&String::from_utf8_lossy(&p.output));
        if !p.running {
            assert!(!p.is_error, "script must finish cleanly");
            finished = true;
            break;
        }
    }
    assert!(
        finished,
        "script never reached a terminal state; got: {all}"
    );
    assert!(!all.contains("bg-hello"), "a print reached the poll: {all}");
    assert!(all.contains("=> 42"), "final result line missing: {all}");

    // Ownership scoping (#605 convention): a stranger session sees nothing.
    let stranger = SessionId::new("stranger");
    assert!(scripts.poll(&handle, &stranger, false, 1).await.is_none());
}
