# entanglement Architecture — Layers & the actor model (ABI)

> Part of the [architecture overview](../architecture.md). The *why* behind each choice is in the [decision log](../adr/README.md).

## 0. Layers: core / provider / runtime / skutter — [ADR-0006](../adr/archive/0006-core-dependency-hygiene-gate.md), [ADR-0053](../adr/archive/0053-invert-core-provider-seam.md)

Four crates, three seams. Dependency direction is `provider (leaf) ← core ←
runtime ← skutter`: **provider** is a leaf crate (no `entanglement-*` deps),
**core** depends on provider, the **runtime** library on both, and the
**skutter** CLI on all three. Heads depend on core; core never depends on a
head. The core↔provider seam was inverted in
[ADR-0053](../adr/archive/0053-invert-core-provider-seam.md) (superseding the
dependency-direction decisions of [ADR-0006](../adr/archive/0006-core-dependency-hygiene-gate.md)
and [ADR-0007](../adr/archive/0007-streaming-llm-and-provider-crate.md)): provider now
**owns** the LLM ABI and core consumes it.

```
┌──────────────── skutter (CLI, binary `skutter`) ────────────────────────┐
│ heads: stdio `run`/`pipe` · TUI · WebSocket `serve` · slash commands    │
│ `inspect` · `sessions` · `config set-key` · provider selection · wiring │
└─────────▲───────────────────────────────────────────────────────────────┘
          │ public API only
┌─────────┴──────────── entanglement-runtime (library) ──────────────────┐
│ user sessions · `Tool` trait + `ToolRegistry` · host tools · tool exec │
│ permission dispatch · approval · persistence · config · watcher        │
└─────────▲──────────────────────────────────────────────▲───────────────┘
          │ send()/subscribe() (ABI)      tool exec + approval (protocol)
┌─────────┴──────────────── entanglement-core (engine) ───┴───────────────┐
│ Holly actor · InMsg/OutEvent · agent turn loop · Context · tool schemas │
│ drives `dyn Llm` from the turn loop · re-exports the provider ABI       │
└─────────┬────────────────────────────────────────────────────────────────┘
          │ depends on provider; consumes the `Llm` trait + DTOs
 ┌─────────▼──────────── entanglement-provider (leaf, LLM ABI + I/O) ────────┐
│ OWNS the `Llm` trait, LlmRequest/Response/Event/Stream, LlmFactory,       │
│ ToolCall/ToolSpec, Message/MessageRole · OpenAI-compat + Anthropic +      │
│ native Gemini clients (#309) · pool · retry · rate-limit · reasoning      │
│ stream · MCP client mechanism + OAuth stack (ADR-0153)                    │
└────────────────────────────────────────────────────────────────────────────┘
```

- **core** — the reasoning engine: actor, protocol, turn loop, `Context` (the
  rolling conversation history, built on provider's `Message`), `EngineConfig`.
  Advertises tool *schemas* (`ToolSpec`) only — the `Tool` trait + `ToolRegistry`
  are runtime vocabulary ([ADR-0059](../adr/archive/0059-tool-trait-and-registry-live-in-the-runtime.md), #206).
  Depends on provider and drives `dyn Llm`
  from the turn loop; re-exports the provider ABI (`pub use
  entanglement_provider::{Llm, Message, ToolSpec, …}`) for its heads. No UI/web
  deps, but **no longer transport-free** — `reqwest`/`hyper`/`tower` ride in
  transitively via provider (§7).
- **provider** — a **leaf crate** (no `entanglement-*` deps) that owns the LLM
  ABI *and* all LLM I/O behind the `Llm` trait (§5b). Usable standalone for raw
  LLM queries with no engine. A backend is built only from a catalog entry
  plus its key (`factory_for`/`resolve_model`, #940); the wire clients are
  crate-private.
- **runtime** — the embeddable library: `Engine::builder(llm, tools,
  resolver, sink)` (#935), which spawns the core engine, the tool executor
  and the persistence tap with defaults that agree with each other — the
  one constructor an embedder calls; the `Tool` trait + `ToolRegistry`
  ([ADR-0059](../adr/archive/0059-tool-trait-and-registry-live-in-the-runtime.md), #206),
  tool execution, permission dispatch + approval, sub-agents, the persistence
  tap over a `RecordSink` with the log record types (§8). It ships no host
  tool and keeps no filesystem-root logic (#968), reads no config or env file
  and resolves no user directory: the embedder hands it plain values (#967).
  It stores no session log, loads no agent or skill file and runs no aux
  model (#932). No binary (#931). Features
  ([ADR-0025](../adr/archive/0025-runtime-cargo-feature-gates.md), changed by
  #931, #968, #932, #933, #942): `default = ["provider"]`;
  `--no-default-features` drops only the throttle relay. Both MCP
  transports are in every build (#942). The `script` tool (Rune, #1019) is
  native in both (#933) and binds no
  file or process function of its own — a registered tool declares its
  script functions (`Tool::script_bindings`, `Tool::script_command`); no
  Rune type is in the public API. Neither build pulls a CLI, TUI or
  web-server crate (`make check-lean` gates both, §7); `reqwest` rides in
  transitively via core → provider.
- **skutter** — the coding CLI (#931, `publish = false`): every head (`run`/
  `pipe`/`tui`/`serve`), the host tools, their containment, the escape-root
  check, `/cd` and the bubblewrap sandbox (`host`, #968), user slash
  commands, lifecycle hooks (#964), the
  file-backed grants/MCP-credential/MCP-tool-name/escape-root stores and the
  `mcp:` write-back behind the runtime's in-memory seams (#966), the layered
  `config.yml`, the managed pin files, the definitions watcher and the key
  writer (`config`, `watch`, #967), the on-disk session store with its file
  sink, `ReplayFrom` answerer and per-write backups, file-based agent and
  skill definitions with the system-prompt assembly, the aux models (session
  titles, the narrator), its one MCP scope over the `mcp:` map with live
  add/remove and the OAuth flows (#932, #941), `inspect`, the log setup and `config set-key`, built on
  the runtime's public API only. Its library (`host`, `serve`,
  `slash_commands`, `hooks`, `state`, `config`, `watch`, `session_store`,
  `persistence`, `history`, `file_backup`, `agents`, `skills`, `layers`,
  `system_prompt`, `aux_llm`, `session_title`, `narrate`, `mcp`, `protocol`,
  `inspect`, `logging`, `tool_vocab`) is
  what its integration tests drive; the binary holds the heads (`pipe`/`run`/`tui`, dispatched by
  `heads`), the clap surface (`args`) and the startup wiring (`providers`/
  `factories` → `engine_setup` → `boot` → `services`, #737). Its own frames —
  the MCP admin ops and the history query — are `protocol`'s coding
  extension on a `CodingBus` beside the engine's (#939,
  [heads §6](heads/stdio-and-serve.md#skutters-coding-protocol-extension-939)).

**Responsibility relocation is mostly landed:** the host-tool *implementations*
now live in `entanglement-runtime` (✅ #57, §8) — as does the `Tool` trait +
`ToolRegistry` that types them (✅ #206, [ADR-0059](../adr/archive/0059-tool-trait-and-registry-live-in-the-runtime.md)),
so core carries no tool vocabulary beyond the advertised `ToolSpec`. Tool
*execution* moved there too — core emits `OutEvent::ToolExec` and the runtime answers with
`InMsg::ToolResult` (✅ #58, §3, §8). *Permission dispatch* (the `Allow|Ask|Deny`
decision + approval wait) also moved to the runtime (✅ #59, §3): core emits
`ToolExec` for *every* host tool and no longer consults `PermissionProfile`; the
runtime tool executor resolves the permission and drives approval. Core's
`Session` is now slimmed to loop + turn state (✅ #61): it holds the `Context`,
the LLM backend (`llm: Box<dyn Llm>`, #55; no per-session handle — [ADR-0062](../adr/archive/0062-collapse-llmsession-placeholder-newtype.md)), the profile, the plan/tasks snapshots,
and the loop counters — no cached tool set (the schemas come from
`EngineConfig.tool_specs` at turn time).

## 1. The actor model (the ABI) — [ADR-0001](../adr/archive/0001-actor-model-abi.md)

`entanglement-core` exposes one engine, [`Holly`][holly], as an async actor:

```
                       ┌──────────── entanglement-core ────────────┐
  ABI (direct) ───────►│  inbox   mpsc<Sender<InMsg>>        │
  stdio (NDJSON) ─────►│  ────────────────────────► engine   │
  WebSocket ──────────►│  outbox  broadcast<Sender<OutEvent>│────► subscribe()
  TUI ────────────────►│  (seq'd, session-multiplexed)       │
                       └────────────────────────────────────┘
```

- `holly.send(InMsg)` — push a typed message in (zero serialization).
- `holly.subscribe()` — get a `broadcast::Receiver<OutEvent>` (fan-out to N
  subscribers).
- `holly.shutdown().await` — stop every session and the supervisor and close
  both broadcasts (subscribers see `RecvError::Closed`) **however many `Holly`
  clones are still alive** (#700): a handle holds the broadcast senders only
  through a shared, takeable slot, so a stray clone (a detached task, a live
  `serve` socket) can no longer keep the outbox open. Idempotent; afterwards
  `send` fails and a fresh `subscribe()` is already closed. Dropping every
  clone without calling it still stops the engine (the inbox closes). `skutter`
  calls it at teardown, before the bounded persistence drain (#545).
- `holly.await_live(&id, timeout).await` — resolve once a session is live
  (at once, or on its `SessionStarted`, subscribed before it checks), or
  `LiveError::{Refused, Timeout, Closed}` (#1028,
  [embedding §3a](../embedding/barriers.md)).

This **is** the ABI. The other three heads are adapters that translate their
wire format to/from `InMsg`/`OutEvent`. Adding a head never touches the engine;
a frame only one head answers is that head's own, never an engine variant
(#939: `skutter`'s coding extension).
