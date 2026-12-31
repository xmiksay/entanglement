# Gates & host tools §8 — One advertised surface, error taxonomy & removed sources

> Part of the [gates & host tools module](../gates-and-host-tools.md) of the [architecture overview](../../architecture.md).

### One advertised surface and discovery — [ADR-0226](../../adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md)

(Supersedes [ADR-0196](../../adr/archive/0196-tool-search-and-lazy-discovery-replace-the-invoke-envelope.md)
§1–§4 and [ADR-0204](../../adr/archive/0204-invoke-fallback-for-client-side-discovery.md).)
There is no advertising mode, per-wire encoding or discovery strategy. Every
session on every wire is advertised the same surface: every registered tool
whose **`Tool::advertised`** returns `true` (default `false`; the host tools
`read`/`edit`/`write`/`apply_patch`/`bash`/`web_fetch` and `load_skill` set
it), plus the executor's own routes, always advertised:
`poll`/`ask_user`/`update_tasks`, `propose_plan`/`request_mode`,
`agent`/`agent_send`, `script`, the other five discovery tools and the `mcp`
envelope. On `Engine::build`'s default surface `load_skill` joins those
routes when a skill resolver makes the executor serve it
([ADR-0266](../../adr/0266-executor-served-load-skill.md), #998); a bare
executor does not advertise it, so its embedder keeps a registered
`LoadSkillTool` for that. `request_mode` is advertised as the executor
serves it: `EngineBuilder`/`ToolExecutorBuilder::request_mode_spec()` is
its configured ladder's `ServedRequestMode` (spec + typed targets), or `None` when the embedder turns it off
(`request_mode(false)`) or the ladder has nothing to widen into — then the
executor answers a call with a tool error and `SurfaceSources`/
`build_surface`/`runtime_owned_specs` leave it (and a registered tool of
its name) off; it stays non-maskable
([ADR-0267](../../adr/0267-request-mode-knob-and-configured-ladder.md), #999).
`script` likewise only while served: `script(false)` leaves it (and a
registered tool of its name, never advertised) off and its wording out of
`poll`/`list_skills` ([script surface §off](script-surface.md#turning-script-off-1029), #1029). There is no name list (#965): an embedder's tool
joins the surface by setting the flag.
`tool_advertising::surface::build_surface` builds it from the registry and
the runtime-owned specs (deduped, name-sorted; the
`agent`/`agent_send`/served-`load_skill` route specs win the dedup over a
registered tool of their name, as they do at dispatch), **snapshots it at the
session's first resolution** (`AdvertisingState::surfaces`) and returns the
same bytes every later round — a tool registered or removed afterwards never
moves the cached prefix, and an MCP connect never touches it. End/hibernate
forgets the snapshot; a resume rebuilds the same bytes. Not advertised:
`glob`/`grep` (script-only bindings `host::glob`/`host::grep`, graded under their own
names, like `read_raw`/`glob_json`/`grep_json`) and every `mcp__*` tool.
ADR-0226's interim `endpoint__*`/`skill__*` additions are gone
([ADR-0227](../../adr/archive/0227-one-binding-path-namespaces-http-skill-libraries.md),
[ADR-0228](../../adr/archive/0228-rhai-path-and-args-skill-tools-frontmatter-removed.md)):
the surface is exactly the flagged tools plus the executor's routes.

**Guarded** (#934, `entanglement-runtime/tests/it/tool_surface_guard.rs`):
300 registered tools reached through six embedder binding sets
([ADR-0272](../../adr/0272-embedder-script-bindings.md),
[ADR-0278](../../adr/0278-host-namespaces-removed-binding-sets.md)) behind
six code-built skills leave the first provider request byte-identical to a
registry with none, under a hard budget on its serialized tool schemas
(16 KiB); a turn reaches a deep tool through `list_skills` → `load_skill` →
one `script` run, graded and carded under the binding's path
(`inventory::get_stock_level (script)`); only a model's direct call to the
envelope tool is graded under the deep tool's own name (its
`call_grading` target), card, pending listing and refusal alike; one script
calls several, each graded; the same scripted transcript yields the same `OutEvent` sequence.
The live variant (`tests/live_tool_surface.rs`, `make test-live`) runs the
scenario against z.ai and Anthropic and reports the first request's tokens.

**The six discovery tools** — each with no argument or one `name`, all
`Capability::Control` and non-maskable — the `poll` pattern: a Control
tool other than `agent`/`agent_send` is never graded ([ADR-0207](../../adr/archive/0207-permission-modes-replace-agent-borne-authority.md) §3;
`tool_names::DISCOVERY_TOOLS`, [ADR-0226](../../adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md)): the dispatch ladder's Control path
returns before the mode or ceiling are consulted, so nothing can
withdraw or decline them.

**Which Control tools are graded** ([ADR-0232](../../adr/archive/0232-spawning-is-graded-bookkeeping-control-tools-non-maskable.md), #849). The ungraded
ones are the bookkeeping tools — `poll`, `ask_user`, `update_tasks`,
`request_mode` (plus the discovery tools above): each only collects or
reports work the mode already authorized, or asks the user, so the dispatch
`Control` path (`capability::bypasses_grading`) or the runtime-owned
`Intercept` route skips the mode and the ceiling. `agent`/
`agent_send` are the exception: still `Capability::Control`, but a spawn
starts a session that runs tools, so `orchestration::spawn`/`agent_send`
climb the same ladder as a host tool (`Dispatcher::gate` —
grade + grants (any resolver veto included), mode deny, the unattended
collapse, the approval park) before launching. A refusal is an ordinary
`is_error` result, and no child starts. The spawn slot is reserved first
(the guard is loop state; the ladder may park in the detached task) and
released on a refusal. The child's event receiver is taken only once the
gate clears, so a long approval park can't lag it past the outbox
capacity. A session that ends or hibernates unwinds the cards of its
turn (`PendingDecisions::stop_attached` in the executor's lifecycle fold):
tool and spawn cards, `ask_user` questions, plan/mode cards, a blocking
script's nested cards. A resume re-offers a parked `ToolExec`. A background
(`detached`) script's nested card is exempt there. It is no `ToolExec`, so
nothing would re-offer it, and the script outlives the session (a compaction
successor inherits it,
[ADR-0231](../../adr/archive/0231-compaction-successor-inherits-background-work.md),
its card moves to the successor, [ADR-0238](../../adr/archive/0238-compaction-moves-a-background-scripts-card.md),
and its later calls park on the successor as its own, [ADR-0241](../../adr/archive/0241-background-script-follows-compaction.md)).
A session `Stop` is different: it unwinds every card of the session,
background ones included (`stop_session`). `Stop` is the user's explicit
escape hatch and the TUI clears its card view on it, while an attended park
never times out. The card itself says it is detached (`ToolRequest.detached`,
[ADR-0237](../../adr/archive/0237-detached-flag-on-tool-request.md)), so the TUI keeps
it past the turn's terminal `Status`. Whatever removes a card from
`PendingDecisions` (a decision from any head, a timeout, an unwind, a
superseding re-offer) emits `OutEvent::ApprovalResolved` on its home under
the registry lock, so every head drops it
([ADR-0240](../../adr/archive/0240-approval-resolved-event.md)). The unwound park ends the
background run: the seam returns no outcome for its nested call and the run
ends with `script error: script stopped` on `poll`
([ADR-0185](../../adr/archive/0185-rhai-joins-background-and-poll.md), changed by #1019). The built-in modes class-allow `control`, so a spawn runs
unprompted by default and a `deny`/`prompt` rule naming `agent` wins over that.
`propose_plan` grades only its own `plan` class (`resolve_effective`, before
any file is touched): that, not the Control path, keeps it in `plan` mode.

**Non-maskable names** (#843, `tool_names::NON_MASKABLE_TOOLS`) — the six
discovery tools, the `mcp` envelope (core unwraps it to
`mcp__<server>__<tool>` before dispatch, so the gates never see `mcp`),
and the bookkeeping Control
tools `poll`/`ask_user`/`update_tasks`/`request_mode`/`propose_plan`
(#849): a mode/ceiling rule may spell one but can
never match it. For `propose_plan`, the one member that is graded at all,
this is enforced by the matcher: `mode::rules::best_match` skips a rule
naming a non-maskable tool, so only its class or a `*` rule decides, and the
built-in `deny: [plan]` class rule never warns. The runtime says so
instead of accepting a silent no-op: a `modes:`/`permissions:` rule naming
one warns at config load with `skutter`'s `tool_vocab::non_maskable_reason`
(`config::mode_warn`, alongside the stale-name check) — the library's
reasons plus `skutter`'s script-only `read_raw`/`glob_json`/`grep_json`,
which grade as `read`/`glob`/`grep` through their `Tool::call_grading`
(#968; an out-of-root `read_raw` grades as itself and always fails), so a
rule naming one never decides a call that runs.
Per-tool MCP control is a `mcp__<server>__<tool>` rule (rule keys match
the tool part exactly, so a mode/ceiling rule spelling a name glob such as
`mcp__<server>__*` warns as never matching): it grades an envelope call and a script's
`mcp::<server>::<tool>()` binding identically, since both reach
`Dispatcher::grade` under the inner name; a server the user never wants is
removed from config. `list_agents`, `list_models` and `list_skills`
render static rosters (`discover::lists`); `load_skill` is the registry tool
(the executor's own, laid over the call's snapshot, under a skill resolver);
`list_mcp`/`mcp_tools` are the MCP pair (§10). The five non-registry ones
route through `Intercept::Discover`. Discovery is **pull-only**: the system
prompt carries no roster, only the static `system_prompt::TOOL_CONVENTIONS`
line (direct calls for the advertised tools, `mcp(server, tool, args)` for
MCP, `script` for anything else).

**The `mcp` envelope** — `mcp {server, tool, args}` (`discover::mcp_spec`;
the name `MCP_TOOL` is shared through the leaf crate) is the only way to call
an MCP tool. Core unwraps it to `mcp__<server>__<tool>` before any event and
keeps the emitted call in `Context` byte for byte ([engine](../engine.md)), so
every gate, hook, approval and `arg_validate` sees the inner tool. A
`ToolExec` still named `mcp` (a malformed envelope core refused) is declined
where an unknown tool is, via `tool_advertising::unknown_tool_reply`, on the
ADR-0176 `is_error` channel with the envelope's shape and schema. Calling an
`mcp__*` name natively is not advertised but dispatches and grades the same.

### Error taxonomy — five cases — [ADR-0196](../../adr/archive/0196-tool-search-and-lazy-discovery-replace-the-invoke-envelope.md) §6

One wording family on the ADR-0176 `is_error` channel:

| case | reply |
| --- | --- |
| user denial | the denial reason only |
| schema violation (malformed call, missing/unexpected params) | reason + **the tool's schema** + one example — the fix is to the call's shape |
| parameter error (valid shape, bad value) | why it failed + context (a directory listing, a valid range) — the fix is to a value, not the shape |
| command failure (e.g. a shelled-out command exits nonzero) | the normal result, verbatim — **not** `is_error`; a nonzero exit is a legitimate result to read, not a call to fix (unchanged from ADR-0176/0186) |
| unknown tool name | fuzzy catalog matches (closest-Levenshtein-distance hint), not a schema — the intended tool is unknown, so there is nothing to show a schema for |

The mechanism is **pre-dispatch validation of the input against the tool's
advertised `ToolSpec` schema** (`entanglement-runtime::arg_validate`,
subsuming the MCP required-param pre-check, §10's proxy): today an arg-parse
failure is indistinguishable from a runtime failure at the executor boundary
— all host tools deserialize inside `run()` and return bare `anyhow` errors —
so the validation runs before dispatch and renders the schema decline from
the same spec the model was advertised. A schema declaring no shape (the
permissive `Tool::schema()` default — no `properties`/`required` at all)
validates nothing: a tool with nothing structured to say makes no promise
about the input's format, so even non-JSON/non-object input isn't a
violation for it — schema-less tools keep their anything-goes input
contract, and every real structured tool declares at least one of
`properties`/`required`. An MCP call through the `mcp` envelope is validated
the same way against the server's real schema, so a violation never reaches
the server; its decline shows the example as the `mcp {server, tool, args}`
call that reaches the tool ([ADR-0226](../../adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md)). Two guards ride alongside: per-session
delivered-schema tracking (`tool_advertising::DeliveredSchemas`, marked by
every `mcp_tools` delivery and every decline to the model — never re-send a
schema already in context; reply with the diff instead) and a
two-identical-failures loop breaker (a repeated identical failure means the
schema isn't the problem — stop retrying the same shape). Both are about the
**model's** context, so only `Via::Model` calls touch them (#844): a script's
binding call (`Via::Script`) is validated the same way but never marks a
schema delivered, never consults the dedup, and never feeds or resets the
loop-breaker streak. Its decline (`arg_validate::Reader::Script`) always
carries the full schema. An MCP tool's example is the script call that reaches
it: the `mcp::<server>::<tool>` path the binding itself was called through,
carried on `dispatch::Call::script_path` (a server named `a__b` makes the
registered name ambiguous to split), with `script_ident::script_literal` args (Rune syntax) —
never the `mcp` envelope a script cannot call. A native tool's example is
labelled as the tool input its positional binding builds.

Parallel tool calls are unaffected by any of this: ADR-0061's batch
`ToolExec` parking already resolves a batch of calls in any order with every
call guaranteed a paired result, so there is no envelope-shaped concurrency
question to answer here.

### Definition-driven tool sources — removed

The #560 P8 sources are gone: `config.yml` `endpoints:` and the skill-tool
`endpoint` kind ([ADR-0227](../../adr/archive/0227-one-binding-path-namespaces-http-skill-libraries.md)),
then the whole `SKILL.md` `tools:` frontmatter — its preset-script `rhai`
and `alias` kinds, `AliasTool`, `Tool::alias_rewrite` and the ladder's
alias-rewrite step ([ADR-0228](../../adr/archive/0228-rhai-path-and-args-skill-tools-frontmatter-removed.md)).
A skill ships callable behavior as a `lib.rn` script library ([script surface](script-surface.md)) and
predefined scripts as `.rn` files run with `script` `path`. A stale `endpoints:` key
or a native `SKILL.md` still declaring `tools:` fails to load like any unknown
key (#920). A foreign skill dir's `tools:` is dropped like any unknown key
(ADR-0074).

---

Previous: [§8 — `web_fetch` and undo/rewind](web-fetch-and-undo.md) · Next: [§8 — Script surface](script-surface.md)
