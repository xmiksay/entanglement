# entanglement — Project Brief

Headless, Rust-based AI coding agent **engine**. The reasoning + tool-execution
loop is decoupled from any UI and exposed as an async actor: a typed `InMsg`
inbox and a broadcast `OutEvent` outbox. Every interface (ABI, stdio, WebSocket,
TUI) is a thin adapter over `holly.send()` / `holly.subscribe()`.

Architecture & the four interfaces:
[`../docs/architecture.md`](../docs/architecture.md). Overview:
[`../README.md`](../README.md). Embedding guide:
[`../docs/embedding.md`](../docs/embedding.md). Decisions:
[`../docs/adr/`](../docs/adr/README.md) (topic ADRs ADR-0250…0265, all `Proposed`
until verified in practice; ADR-0001…0249 are archived unchanged, their
status and topic ADR per number in
[`archive/MAPPING.md`](../docs/adr/archive/MAPPING.md)).
Intentional deferrals and docs-drift findings live as GitHub issues, one each
(#689).

## Stack

- **Rust** (stable, `../rust-toolchain.toml`; MSRV is the workspace `Cargo.toml` `rust-version`, CI-tested by `make msrv`).
- Async: **Tokio** (`mpsc` inbox, `broadcast` outbox). Errors: `anyhow` + `thiserror`.
- Logging: `tracing`. Serde everywhere (the wire protocol).
- No web framework in core or the runtime; `skutter serve` brings `axum`.

## Workspace

Four crates, dependency direction `provider (leaf) ← core ← runtime ← skutter`
([ADR-0053](../docs/adr/archive/0053-invert-core-provider-seam.md)); layering detail in
[layers & ABI](../docs/architecture/layers-and-abi.md).

| Crate | Role | Hard rule |
| --- | --- | --- |
| `entanglement-provider` | leaf: the `Llm` trait + DTOs, all LLM clients (OpenAI-compat, Anthropic, Gemini, Responses — crate-private; a backend is built only by `factory_for`/`resolve_model` from a catalog entry + key, #940), per-endpoint pool/retry/rate-limit, the YAML catalog, the MCP client mechanism (HTTP transport + OAuth). [provider](../docs/architecture/provider.md) | no `entanglement-*` deps; owns `reqwest`. |
| `entanglement-core` | actor engine: `Holly`, protocol, turn loop, `Context`. Advertises tool *schemas* only — no executable tools, no policy. Re-exports the provider ABI. [engine](../docs/architecture/engine.md) | no UI/web-server deps (`clap`/`axum`/`crossterm`/`ratatui`); `make tree` enforces. |
| `entanglement-runtime` | embedder library: `Engine::builder(llm, tools, resolver, sink)` — engine + executor + persistence tap in one chain (#935), `Tool`/`ToolRegistry`, permission dispatch, sub-agents, the per-session `SessionPolicy` snapshot (#1045), the persistence tap over a `RecordSink` + the log record types. Ships no host tool and keeps no filesystem-root logic (#968). Reads no config/env file and resolves no user dir — the embedder hands it plain values (#967). Stores no session log, loads no agent/skill file, runs no aux model, keeps no global MCP roster (#932) — MCP servers attach only through a session's scope (#941). No binary. One feature, `provider` (default, the throttle relay) ([ADR-0025](../docs/adr/archive/0025-runtime-cargo-feature-gates.md), changed by #931, #968, #932, #933, #942); both MCP transports and the `script` tool (Rune, #1019) are native (#942, #933); no Rune type in its public API (ADR-0269). [gates & host tools](../docs/architecture/gates-and-host-tools.md) | default and `--no-default-features` stay CLI/TUI/web-server-free; `make check-lean` enforces. |
| `skutter` | the coding CLI (binary `skutter`, `publish = false`): `run`/`pipe`/`tui`/`serve` + `sessions`/`inspect`/`config set-key`, the host tools with their containment, escape-root check, `/cd` and bwrap sandbox (#968), user slash commands, lifecycle hooks (#964), the file-backed grants/MCP/escape-root stores (#966), the layered `config.yml` + managed pin files + definitions watcher + key writer (#967), the on-disk conversation store (ADR-0277) + file sink + `ReplayFrom` answerer + per-write backups, file-based agents/skills + system-prompt assembly, the aux models (titles, narrator), its one MCP scope over the `mcp:` map + live add/remove + OAuth flows (#932, #941), its coding protocol extension — the MCP admin and `ReplayFrom` frames on a `CodingBus` (#939), log setup. Built on the runtime's public API. [heads & persistence](../docs/architecture/heads-and-persistence.md) | the only crate allowed `clap`/`axum`/`ratatui`/`crossterm`. |

## Commands — drive through `make`

```bash
make help          # list every target with its one-line description
make build | check | clean | install       # install the `skutter` binary into $CARGO_HOME/bin
make run           # one turn; no key → hint + exit 2, ENTANGLEMENT_PROVIDER=echo for the offline stub
make run-json      # one turn as NDJSON events (opencode run --format json)
make run-tui       # terminal UI (first-run setup dialog when no provider is configured)
make pipe          # stdio pipe head — InMsg + skutter frames NDJSON on stdin, OutEvent + replies on stdout
make serve         # local WebSocket head on 127.0.0.1 (ARGS='--port 4517')
make sessions      # list past (resumable) sessions
make inspect       # resolved state, no engine (ARGS='prompt --agent general' | agents | 'skills --disclosures' | config | aux-models | mcp-tokens | mcp | 'session <id>')
make test          # unit + integration (also test-unit / test-integration), HOME/XDG-sandboxed (#747)
make test-live     # live z.ai discovery/cache probes + the #934 tool-surface guard on z.ai/Anthropic (sources ~/.config/entanglement/live.env; skips without keys)
make test-live-matrix # live z.ai tool-use matrix (#826): every GLM model × call encodings × discovery shapes; results under scratch/ (sources live.env too)
make lint          # clippy, warnings = errors
make fmt | check-fmt
make verify        # check-fmt + tree + check-lean + file-cap + doc-cap + userid + lint + test  (CI-equivalent gate)
make tree          # entanglement-core dep hygiene gate (fails on UI/web-server crates)
make check-lean    # runtime (default + --no-default-features) stays CLI/TUI/web-server-free (ADR-0025)
make file-cap      # 400-line file cap gate (grandfathered debt in scripts/file-cap-allowlist.txt)
make doc-cap       # 400-line cap on docs/**/*.md outside docs/adr/ (split a module into a sub-page dir; the module file stays its index)
make userid        # UserId-free entanglement-runtime + skutter gate (ADR-0181)
make test-gates    # dep-gate + userid + file-cap + doc-cap + test-isolated self-tests, default + strict POSIX (scripts/dep-gate.test.sh)
make msrv          # cargo check (full + lean runtime) on the MSRV toolchain; msrv-version prints it
make coverage      # workspace line coverage via llvm-cov, fail under COV_MIN%
make tag           # cut a release tag (VERSION=vX.Y.Z): refuses dirty tree / red verify, does not push
```

Build jobs capped at 4 via `../.cargo/config.toml` (also links with `lld`);
dev-profile tuning lives in the workspace `../Cargo.toml`.

## Providers (`skutter`)

Set `ENTANGLEMENT_PROVIDER`, or let it auto-detect by key (z.ai first). No key
→ the TUI's first-run dialog, every other head a hint + exit 2; `EchoLlm` only
via `ENTANGLEMENT_PROVIDER=echo`
([ADR-0222](../docs/adr/archive/0222-no-silent-echo-first-run-onboarding-and-init.md)).

| `ENTANGLEMENT_PROVIDER` | wire | key env | model env (default) | base env |
| --- | --- | --- | --- | --- |
| `zai` (primary) | OpenAI-compat | `ZAI_API_KEY` | `ZAI_MODEL` (`glm-5.3`) | `ZAI_API_BASE` (Coding Plan) |
| `zai_paas` | OpenAI-compat | `ZAI_API_KEY` | `ZAI_PAAS_MODEL` (`glm-5.3`) | `ZAI_PAAS_API_BASE` (pay-as-you-go) |
| `openai` | OpenAI-compat | `OPENAI_API_KEY` | `OPENAI_MODEL` (`gpt-4o`) | `OPENAI_API_BASE` |
| `ollama` | OpenAI-compat, keyless | — | `OLLAMA_MODEL` (`llama3.1`) | `OLLAMA_API_BASE` |
| `anthropic` | `/v1/messages` | `ANTHROPIC_API_KEY` | `ANTHROPIC_MODEL` (`claude-sonnet-5`) | — |
| `gemini` | `:streamGenerateContent` | `GEMINI_API_KEY` | `GEMINI_MODEL` (`gemini-2.5-flash`) | `GEMINI_API_BASE` |
| `openai_responses` (opt-in) | Responses API | `OPENAI_API_KEY` | `gpt-5.4` | — |

The table is **catalog data** (`entanglement-provider/src/defaults.yml`
deep-merged with `${config_dir}/entanglement/providers.yml`; precedence env >
user YAML > embedded): a `wire:` tag adds any OpenAI-compatible endpoint
(authenticated by its static `key_env` key), and the per-model wire-fact
knobs are catalog-only
([ADR-0213](../docs/adr/archive/0213-prune-env-vars-and-catalog-knobs.md)) — see
[provider §advanced catalog](../docs/architecture/provider/catalog.md#advanced-catalog-wire-facts).
Resilience (pool, retry, the one rate limiter — `limits: {rpm, tpm,
concurrency}` per endpoint and per model — 429 park, cross-process shared
state) is **per endpoint**:
[provider](../docs/architecture/provider.md),
[ADR-0050](../docs/adr/archive/0050-per-endpoint-connection-pool-retry-rate-limit.md)/[ADR-0144](../docs/adr/archive/0144-file-backed-shared-endpoint-state-across-instances.md).

### Env vars — the one-place index

Each is documented inline at the feature that reads it.
[ADR-0213](../docs/adr/archive/0213-prune-env-vars-and-catalog-knobs.md) pruned the
list; a var no longer listed here is simply not read (no retired-var warning,
#920).

| Env var | Purpose |
| --- | --- |
| `ENTANGLEMENT_PROVIDER` | select provider (`zai`/`zai_paas`/`openai`/`ollama`/`anthropic`/`gemini`/`echo`); else auto-detect by key |
| `<NAME>_API_KEY` / `<NAME>_MODEL` / `<NAME>_API_BASE` | per-provider key/model/base; `<NAME>` is the uppercased catalog entry name, the key var is the entry's `key_env` |
| `ENTANGLEMENT_PROVIDERS_FILE` / `ENTANGLEMENT_CONFIG_FILE` / `ENTANGLEMENT_ENV_FILE` | override the provider catalog / layered `config.yml` / managed key `.env` path |
| `ENTANGLEMENT_AGENTS_DIR` / `ENTANGLEMENT_SKILLS_DIR` / `ENTANGLEMENT_COMMANDS_DIR` | replace the whole user agents/skills/slash-commands layer (also the cross-vendor opt-out) |
| `ENTANGLEMENT_PREAMBLE_FILE` / `ENTANGLEMENT_BRIEF_FILE` | override the system-prompt preamble / project-brief file; read by `skutter` only — the library takes no prompt inputs from the env (#975) |
| `ENTANGLEMENT_STATE_DIR` | relocate all seven managed-state files (`grants`, `agent-models`, `agent-generation`, `aux-models`, `extra-roots`, `mcp-tokens` `.yml`, and the `0600` session-policy `policy-key`, #1045; default `${config_dir}/entanglement`) |
| `ENTANGLEMENT_DEBUG` | comma list: `bodies` (LLM request-body logging), `echo` (`EchoLlm` appends the full system text), `no-shared-state` (no cross-process endpoint sharing); unknown token warns once |
| `ENTANGLEMENT_SANDBOX=bwrap` / `ENTANGLEMENT_SANDBOX_NETWORK=1` | bubblewrap-confine every `bash` (the only sandbox input — a mode carries no sandbox posture, #978) |
| `ENTANGLEMENT_HOOK_EVENT` / `ENTANGLEMENT_SESSION_ID` / `ENTANGLEMENT_TOOL_NAME` | set on every hook child by `skutter` (read-only context) |

Moved to `config.yml`/catalog by ADR-0213: `session_retention_days`,
`tui: {notify, mouse}` (also `theme`/`keybindings`/`statusline`),
`rpm`/`concurrency` (providers.yml, now `limits:`, #918). A key an older
release read (`discovery:`, `tool_advertising:`, `endpoints:`, MCP `state:`,
the free-form `permissions:` map, the catalog `discovery`/`tool_advertising`/
`advertise_discovered` knobs) is a plain unknown-field parse error — no
migration shim (#920).
`ENTANGLEMENT_SHARED_STATE_DIR` is only an undocumented subprocess-test hook.
The permission **mode** has no env var by design (`--mode` > `config.yml`
`mode:` > agent `default_mode` > `build`).

## The contract (read before touching the engine)

`entanglement-core/src/protocol/in_msg.rs` and `out_event.rs` are the single
set of engine types every head uses ([protocol](../docs/architecture/protocol.md));
`skutter`'s own frames (MCP admin, `ReplayFrom`/`History`) are its coding
extension `skutter::protocol` on a `CodingBus`, never engine variants (#939,
[heads §6](../docs/architecture/heads/stdio-and-serve.md#skutters-coding-protocol-extension-939)):

```
InMsg    : Prompt | Approve | Reject | ToolResult | AnswerQuestion | Stop
          | SetMode | SetModel | SetGeneration | SetSessionMeta | Oneshot | Compact | Spawn
          | ListSessions | ListQuestions | ListOperations | ListPending | CloseSession
          | RevertFiles | ForkSession | SetWorkdir | HibernateSession | Resume (internal, not serialized)
OutEvent : SessionStarted | SessionEnded | SessionHibernated | SessionList | QuestionList | OperationList | PendingList
          | Status | AgentChanged | ModeChanged | ModelChanged | GenerationChanged | SessionMetaChanged
          | WorkdirChanged | SystemPromptChanged | ParentChanged | Throttle
          | PersistenceDegraded | PersistenceRecovered
          | Plan | TextDelta | ReasoningDelta | ToolCallDelta | ToolCall | ToolRequest | ApprovalResolved
          | ToolExec | UserQuestion | ToolOutput | TaskList | Usage | Error | Done | Compacted | FileChange | PlanChanged
          | FilesReverted | SessionForked | SkillActive | PolicyChanged | AmbiguousRetry | ReasoningBlock
          | NestedCall | NestedCallSummary (live only, never persisted)
```

Load-bearing invariants — one claim each; **the detail lives in the linked
doc, never here**:

- **Tool execution is a protocol round-trip, parked as data** — a `ToolExec`
  batch parks the turn as serde `TurnState`; results (structured
  `is_error`/`duration_ms`/`exit_code`/`envelope`) resolve in any order
  ([engine](../docs/architecture/engine.md), [ADR-0061](../docs/adr/archive/0061-parked-turn-state-batch-tool-resolution.md)/[ADR-0176](../docs/adr/archive/0176-structured-tool-result-is-error-and-duration-fields.md)/[ADR-0186](../docs/adr/archive/0186-exit-code-joins-the-structured-tool-result-side-channel.md)).
- **One advertised surface** — the tools that set `Tool::advertised` plus
  the executor's routes (no name list, #965), snapshotted at a
  session's first resolution, identical on every wire, never changed
  mid-session (any change busts the prompt cache); no mode or runtime
  knob changes it — only the build-time `request_mode(bool)`/`script(bool)`
  builder switches (#1029) decide whether those tools exist at all
  ([gates §one surface](../docs/architecture/gates/one-surface.md), [ADR-0226](../docs/adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md)/[ADR-0202](../docs/adr/archive/0202-prompt-cache-discipline-anchors-deferral-replay-compaction-date.md)).
- **Authority is the session's permission mode; an agent only narrows it** —
  `research`/`plan`/`build`/`auto` (`auto` = allow all but its deny/prompt lists),
  graded at the runtime's dispatch gate with one precedence, deny > prompt >
  allow, first match (#936; a rule naming a non-maskable tool never
  matches; `agent`/`agent_send` scope on their target); an agent's
  `disallowed_tools` deny on top of any resolver, in its sub-agents too, and
  a resolver is asked per ancestor with the calling session as `origin`
  ([agents & permissions §3](../docs/architecture/agents/modes.md), [ADR-0207](../docs/adr/archive/0207-permission-modes-replace-agent-borne-authority.md)/[ADR-0209](../docs/adr/archive/0209-auto-mode-defaults-to-prompt-not-deny.md)/[ADR-0218](../docs/adr/archive/0218-agent-default-mode-is-a-starting-hint.md)/[ADR-0228](../docs/adr/archive/0228-rhai-path-and-args-skill-tools-frontmatter-removed.md)/[ADR-0232](../docs/adr/archive/0232-spawning-is-graded-bookkeeping-control-tools-non-maskable.md)/[ADR-0235](../docs/adr/archive/0235-scoped-spawn-rules-grade-the-target.md)/[ADR-0267](../docs/adr/0267-request-mode-knob-and-configured-ladder.md)).
- **Trusted/untrusted frame split** — `Holly::send` is privileged;
  `send_from_wire` admits what `EngineConfig::wire_policy` admits — by
  default the fail-closed allowlist `InMsg::wire_allowed`, an embedder that
  gates a trusted-only frame itself admits it per variant (#937); every
  refused variant + why: [protocol §2 trusted/untrusted split](../docs/architecture/protocol/sessions.md) ([ADR-0069](../docs/adr/archive/0069-trusted-untrusted-wire-frame-split.md)).
- **Session-multiplexed** — every frame carries `SessionId`; `(session, seq)`
  is unique per authored event and delivered in seq order; one task per id;
  `List*` are correlation-id queries
  ([protocol](../docs/architecture/protocol.md), [ADR-0068](../docs/adr/archive/0068-shared-per-session-seq-counter.md)/[ADR-0239](../docs/adr/archive/0239-retired-session-keeps-a-seq-high-water.md)/[ADR-0244](../docs/adr/archive/0244-seq-order-leases-and-one-task-per-id.md)).
- **A session's mode rides its `SessionStarted`** — replay takes it from the
  last start, then later `ModeChanged`s; pre-0.9 logs do not load
  ([protocol](../docs/architecture/protocol.md), [ADR-0275](../docs/adr/0275-session-started-carries-the-mode.md)).
- **Model/generation switching is live; aux models resolve per purpose; a
  model-less session resolves the engine's default model at its start**
  (refused if it can't, #1120) ([engine](../docs/architecture/engine.md), [heads §6d](../docs/architecture/heads/keys-and-aux-models.md), [ADR-0063](../docs/adr/archive/0063-realtime-model-provider-switch.md)/[ADR-0154](../docs/adr/archive/0154-per-purpose-auxiliary-models.md)).
- **Compaction always forks a successor session** — no path rewrites a live
  context, so every log replays exactly; the successor keeps the source's
  place in the spawn tree, its live sub-agents and its background work (a
  background script then grades and grants as the successor); `/fork` is
  the non-compacting copy; a lineage is linear — a compacted-away session is
  not resumable
  ([ADR-0243](../docs/adr/archive/0243-running-script-reads-mode-and-overlay-epochs.md));
  a host's trusted `Compact` may start the successor on a new system prompt,
  pinned in its log and winning over the resolver
  ([ADR-0274](../docs/adr/0274-host-compaction-with-a-successor-prompt.md))
  ([engine](../docs/architecture/engine.md), [ADR-0205](../docs/adr/archive/0205-every-compaction-forks-a-successor-session.md)/[ADR-0223](../docs/adr/archive/0223-non-compacting-session-fork.md)/[ADR-0234](../docs/adr/archive/0234-live-sub-agents-survive-compaction.md)/[ADR-0241](../docs/adr/archive/0241-background-script-follows-compaction.md)).
- **Session lifecycle** — hibernate is eviction, not termination; `Stop`
  cancels the turn, never the session; idle TTL, unknown-session policy, tenant-prefixed ids; a resumed sub-agent
  is clamped to its nearest ancestor's mode and folds its predecessor's
  teardown tail
  ([engine](../docs/architecture/engine.md), [heads §6b](../docs/architecture/heads/persistence.md), [ADR-0077](../docs/adr/archive/0077-session-hibernation-evictable-resumable.md)/[ADR-0210](../docs/adr/archive/0210-unknown-session-policy.md)/[ADR-0211](../docs/adr/archive/0211-idgen-context-and-tenant-prefix-inheritance.md)/[ADR-0246](../docs/adr/archive/0246-resume-under-ancestors-and-the-teardown-tail.md)).
- **`skutter` stores a directory per conversation** — a file per session
  ordered by a conversation sequence `c`, a journal index, one writer
  process per conversation (flock); resume reads the head's set merged by
  `c`, pre-0.9 logs are reported, never read
  ([heads §6b store](../docs/architecture/heads/conversation-store.md), [ADR-0277](../docs/adr/0277-skutter-conversation-store.md)).
- **A session has a working directory** — relative path args are rewritten
  onto it *before* grading; the model learns it from the per-round notice
  ([gates §8 session working directory](../docs/architecture/gates/host-tools.md), [engine](../docs/architecture/engine.md), [ADR-0224](../docs/adr/archive/0224-session-working-directory.md)).
- **Filesystem containment is `skutter`'s** — symlink-safe path resolution
  in its host tools, an escape-root `PermissionResolver` wrapper that asks
  (a reasoned `Grade::Ask`) before a path outside the root, optional
  bubblewrap sandbox from the env (#978); the library keeps none (#968)
  ([gates §8](../docs/architecture/gates/host-tools.md), [ADR-0054](../docs/adr/archive/0054-canonicalizing-symlink-safe-root-containment.md)/[ADR-0109](../docs/adr/archive/0109-escape-root-access-via-approval.md)/[ADR-0104](../docs/adr/archive/0104-bubblewrap-sandbox-for-bash-call.md)).
- **Undo/rewind is per-write backups, not git** (`skutter`'s; the library
  only scopes each call's `ToolExec` seq, #932) — exec changes are never
  tracked; replay never touches the disk; backups are per conversation and
  each change records the live tree it was made in, so a successor's rewind
  reaches its moved sub-agents' writes, placed in turns by `c`
  ([gates §undo](../docs/architecture/gates/web-fetch-and-undo.md), [ADR-0212](../docs/adr/archive/0212-undo-rewind-via-per-write-file-backups.md)/[ADR-0236](../docs/adr/archive/0236-rewind-follows-adopted-sub-agents.md)/[ADR-0277](../docs/adr/0277-skutter-conversation-store.md)).
- **`script` is a sandboxed Rune tool whose every binding is an async
  call (one in flight) through the executor's dispatch seam** —
  `mcp::<server>::<tool>` namespaces, embedder binding sets
  `<module>::<fn>` (typed Rust handlers, selected per session by the
  policy, graded under their path unless pure; no Rune type in the API —
  ADR-0272), named embedder script libraries
  `<library>::<fn>` (prelude + session policy; a skill's `lib.rn` is
  `skutter`'s way to supply one, the `skill::` namespace is gone), the `http`
  module with user-layer-only `http_auth` credentials, `process::Command`;
  the library binds no file or process function — a registered tool
  declares its own at module paths (`Tool::script_bindings`/`script_command`;
  `skutter`'s `fs::`/`host::` tools, #933); bounded by an instruction budget
  + memory limit (`ScriptLimits`), fixed host-copy and source
  size/depth caps, and a wall clock paused while a card waits; `Stop` drops
  the run, a hibernate/restart answers the started call with an error on
  resume instead of re-running it; inline `script` or a `.rn` file `path`; the
  launch is graded like any tool on its `path` (Allow → Ask per command,
  Ask → one Run all / Ask per command / Reject card); a `script.trusted`
  folder's script runs force-allowed with no card; in a mode denying the
  write/exec class (`research`/`plan`) the launch is read-graded, Ask per
  command, never force-allowed, and the run stays read-only after a switch
  to `build` (relaunch to act); no module loading or
  `eval` (a script is one file); writes of trusted scripts and skill files
  always ask, in every mode; an embedder's check/test run
  ([script check](../docs/architecture/gates/script-check.md)) is
  read-only, never logged, and refuses asks
  ([gates §script surface](../docs/architecture/gates/script-surface.md), [ADR-0260](../docs/adr/0260-native-sandboxed-rhai-scripting.md)/[ADR-0269](../docs/adr/0269-rune-script-engine.md)/[ADR-0271](../docs/adr/0271-named-script-libraries.md)/[ADR-0272](../docs/adr/0272-embedder-script-bindings.md)/[ADR-0273](../docs/adr/0273-read-graded-script-launch-and-model-only-repeat.md)/[ADR-0046](../docs/adr/archive/0046-rhai-sandboxed-script-tool.md)/[ADR-0185](../docs/adr/archive/0185-rhai-joins-background-and-poll.md)/[ADR-0227](../docs/adr/archive/0227-one-binding-path-namespaces-http-skill-libraries.md)/[ADR-0228](../docs/adr/archive/0228-rhai-path-and-args-skill-tools-frontmatter-removed.md)).
- **MCP** — called only through `mcp(server, tool, args)` (core unwraps to
  `mcp__<server>__<tool>`), schemas never advertised; registered = available
  (`disabled: true` the one opt-out), lazy connect; header values go out
  literally — only `skutter` expands its own config's `${VAR}`s
  ([ADR-0276](../docs/adr/0276-mcp-header-values-are-literal.md)); attached only through a
  session's scope (`mcp::McpScopes` + a server's transport config, #941) —
  no global roster, no public client; `skutter`'s one scope is the user
  `mcp:` map, its live add/remove and the OAuth flows are `skutter`'s (#932)
  ([gates §10](../docs/architecture/gates/mcp.md), [ADR-0067](../docs/adr/archive/0067-mcp-client-as-runtime-tool-provider.md)/[ADR-0226](../docs/adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md)/[ADR-0153](../docs/adr/archive/0153-mcp-server-oauth.md)/[ADR-0188](../docs/adr/archive/0188-session-keyed-per-user-mcp-scopes.md)).
- **One policy snapshot per session** — skills, MCP scope, script
  libraries/binding sets and limits come from one `SessionPolicy`, resolved
  once at the session's first round or call; a trusted refresh only marks
  it stale, and it
  re-resolves once at its next round or call, forward only; the surface and
  system prompt never change, a changed (keyed) fingerprint is a persisted
  `PolicyChanged`
  ([gates §session policy](../docs/architecture/gates/session-policy.md), [ADR-0270](../docs/adr/0270-session-policy-snapshot.md)).
- **Discovery is six `Control` tools** — `list_agents`/`list_models`/
  `list_skills`/`load_skill`/`list_mcp`/`mcp_tools`, no arg or one `name`;
  `mcp_tools` reads (and lazily connects) one server's catalog; they, `mcp`,
  the script-only read variants (`read_raw`/`*_json`) and the bookkeeping
  Control tools (`poll`/`ask_user`/`update_tasks`/`request_mode`/
  `propose_plan`) are non-maskable — a rule naming one warns, never a
  silent no-op (#843); `agent`/`agent_send` are
  graded like any tool
  ([gates §one surface](../docs/architecture/gates/one-surface.md), [ADR-0226](../docs/adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md)/[ADR-0232](../docs/adr/archive/0232-spawning-is-graded-bookkeeping-control-tools-non-maskable.md)).
- **Skills are additive-only and all model-visible; slash commands are
  head-side templates** — a skill is a description (plus script files;
  `skutter` supplies its `lib.rn` as a script library); `tools:`/`user_only` frontmatter removed (a parse error, #920)
  ([agents & permissions](../docs/architecture/agents-and-permissions.md), [ADR-0194](../docs/adr/archive/0194-skills-are-additive-only.md)/[ADR-0221](../docs/adr/archive/0221-user-slash-commands-are-head-side-prompt-templates.md)/[ADR-0228](../docs/adr/archive/0228-rhai-path-and-args-skill-tools-frontmatter-removed.md)/[ADR-0229](../docs/adr/archive/0229-every-skill-is-model-visible-user-only-removed.md)).
- **Definitions are data, layered** embedded < user < project (project
  trusted); `skutter` discovers agent and skill files (#932) — the library
  takes a built `AgentCatalog` and `SkillRegistry`; `skutter`'s managed files are advisory-locked and live-reloaded
  ([agents & permissions](../docs/architecture/agents-and-permissions.md), [heads §6c](../docs/architecture/heads/keys-and-aux-models.md), [ADR-0047](../docs/adr/archive/0047-local-trust-boundary.md)/[ADR-0084](../docs/adr/archive/0084-runtime-live-reload-and-managed-file-locking.md)).
- **Plans** — `propose_plan` (only in `plan` mode) is file-backed; approval
  switches the session's mode in place, to the approver's choice
  ([agents & permissions](../docs/architecture/agents-and-permissions.md), [ADR-0145](../docs/adr/archive/0145-one-plan-tool-file-backed-plans-and-blocking-review-loop.md)/[ADR-0207](../docs/adr/archive/0207-permission-modes-replace-agent-borne-authority.md)).
- **Approval cards are data** — `ToolRequest.reason` says why a card
  parked and `scopes` what an approval honors; heads never parse card text
  ([protocol](../docs/architecture/protocol.md), [ADR-0230](../docs/adr/archive/0230-structured-card-reason-and-honest-scopes-on-tool-request.md)).
- **`ask_user` questions are listable**; a decision
  only answers its own kind of park, and a question ends on its `ToolOutput`
  ([protocol](../docs/architecture/protocol.md), [ADR-0146](../docs/adr/archive/0146-ask-user-list-retract-replace.md)/[ADR-0245](../docs/adr/archive/0245-a-decision-only-answers-its-own-kind-of-card.md)).
- **A parked approval card's end is wire-visible** — `ApprovalResolved` on its
  home whenever it leaves `PendingDecisions`, after its `ToolRequest`
  ([protocol](../docs/architecture/protocol.md), [ADR-0240](../docs/adr/archive/0240-approval-resolved-event.md)).
- **Unattended is a fact about the session** — a watched session (TUI, a
  `serve` owner) or a child of one never collapses an `Ask` and its cards
  and questions never time out; a decision for no card gets an `Error`;
  unattended, only the model's repeat escalates a refusal, never a script's
  retry within one run
  ([agents & permissions](../docs/architecture/agents-and-permissions.md), [ADR-0247](../docs/adr/archive/0247-attended-sessions-wait-for-their-approver.md)/[ADR-0273](../docs/adr/0273-read-graded-script-launch-and-model-only-repeat.md)).
- **An ambiguous LLM stop retries in place**, bounded and persisted
  ([engine](../docs/architecture/engine.md), [ADR-0118](../docs/adr/archive/0118-ambiguous-stop-reason-bounded-retry.md)).
- **Throttle and persistence outages are wire-visible transitions**
  ([provider](../docs/architecture/provider.md), [heads §6b](../docs/architecture/heads/persistence.md), [ADR-0141](../docs/adr/archive/0141-wire-visible-throttle-transitions.md)).
- **A script's nested calls are live-only events** — one `NestedCall` per
  binding call (first 50 per run, then one `NestedCallSummary`), never
  persisted or replayed
  ([protocol](../docs/architecture/protocol.md), [gates §script surface](../docs/architecture/gates/script-surface.md), [ADR-0233](../docs/adr/archive/0233-live-only-nested-call-events-for-rhai-scripts.md)).
- **Reasoning has two rails** — `ReasoningDelta` renders, `ReasoningBlock`
  replays ([provider §extended thinking](../docs/architecture/provider/thinking-and-selection.md#extended-thinking-capture-and-replay), [ADR-0160](../docs/adr/archive/0160-extended-thinking-round-trip.md)).
- **Multi-user is an embedder library API** — `UserId` never appears in
  `entanglement-runtime` or `skutter` (`make userid`); no in-tree head is multi-user
  ([embedding §7](../docs/embedding/approvals-mcp-multi-user.md), [ADR-0147](../docs/adr/archive/0147-multi-user-mode-embedder-api.md)/[ADR-0181](../docs/adr/archive/0181-userid-leaves-the-runtime-crate.md)).

| Topic | Module |
| --- | --- |
| crate layering, the actor ABI | [layers & ABI](../docs/architecture/layers-and-abi.md) |
| `InMsg`/`OutEvent`, Plan/TaskList events | [protocol](../docs/architecture/protocol.md) |
| agent profiles, permission modes, spawn gating, plan authority, skills, slash commands, prompt assembly | [agents & permissions](../docs/architecture/agents-and-permissions.md) |
| turn loop, tool round-trip, steering, cancellation, compaction, fork, workdir | [engine](../docs/architecture/engine.md) |
| streaming clients, catalog, pool/retry/rate-limit, thinking | [provider](../docs/architecture/provider.md) |
| stdio/TUI/`serve` heads, persistence, managed files, aux models | [heads & persistence](../docs/architecture/heads-and-persistence.md) |
| dependency gates, host tools, undo, discovery, hooks, MCP | [gates & host tools](../docs/architecture/gates-and-host-tools.md) |

Debugging: `skutter inspect prompt|agents|skills|commands|config|modes|aux-models|mcp-tokens|mcp|session`
re-runs load-time discovery with **no engine** and prints the resolved state,
including the winning layer; the TUI shows the same via `/inspect` (`<leader>i`).
Trust & scope: [ADR-0047](../docs/adr/archive/0047-local-trust-boundary.md) (repo
trusted; system < user < repo) and
[ADR-0048](../docs/adr/archive/0048-serve-head-local-trust-model.md) (local-only `serve`).

## Conventions (project-specific)

- **Tests ship with the change.** Pure logic → unit tests in-module
  (`#[cfg(test)] mod tests`); actor/protocol behavior → `entanglement-core/tests/`.
- **No panicking operators on I/O/user/network/config paths** in `entanglement-core` —
  propagate with `?` (+ `.context()`). `.unwrap()`/`.expect()` only in tests or
  provably-unreachable spots (then `.expect("invariant …")`).
- **Comments: WHY, not WHAT.**
- **Conventional Commits** (`feat(engine): …`), fast-forward only, never commit
  to `master`. No `Co-Authored-By`.
- **Never edit `CHANGELOG.md` in a feature/fix change.** The changelog is
  generated once, at release time, from `git log <last-tag>..HEAD` + the
  release's closed issues (see [`../docs/releasing.md`](../docs/releasing.md)) —
  per-PR `[Unreleased]` edits conflict on every concurrent merge.
- **An ADR only for a hard-to-reverse boundary, protocol or security
  decision** (crate boundary / embedder API, wire shape, permission or trust
  model) — never one per PR, never for a feature, refactor or fix. ADRs are
  topic ADRs in [`../docs/adr/`](../docs/adr/README.md), amended by a new ADR
  that links back, not edited per PR. Archived ADRs are never edited: a PR
  that removes or changes what one decided updates its row in
  [`archive/MAPPING.md`](../docs/adr/archive/MAPPING.md) (`removed by #N` /
  `changed by #N`). The *what is* goes in the relevant
  [`../docs/architecture/`](../docs/architecture/) module. Drift check:
  `/arch check`.
- **Keep this brief + the `docs/architecture/` modules in sync.** The brief
  carries *pointers*; the architecture docs carry the *what is*; ADRs carry the
  *why*. When a message variant, profile, crate, env var or command changes,
  update the owning architecture doc (and the contract block / env index /
  command list above) in the same change. A new invariant gets **one** short
  bullet here — claim + links — never a re-statement of the docs.
- **Every intentional deferral and docs-drift finding gets its own GitHub
  issue** in the same change that defers it (#689 retired the old
  deferred-work ledger file — issues are the only tracker; an issue must be
  fully implemented by the change that closes it, never left half-open).

## Open work

Release history lives in [`../CHANGELOG.md`](../CHANGELOG.md) and the closed
GitHub issues; open work is the open issue list. Current focus: the
**0.9.0** release (epic #1018).
