# Agents & permissions §3 — Identity vs authority, starting mode & permission modes

> Part of the [agents & permissions module](../agents-and-permissions.md) of the [architecture overview](../../architecture.md).

## 3. Agent profiles + permission modes — [ADR-0207](../../adr/archive/0207-permission-modes-replace-agent-borne-authority.md)

**Authority is a second, independent axis from identity** — a session is a
pair `(agent, mode)`. The agent supplies *who the session is* — a persona,
chosen once at session start and fixed for that session's life. The mode
supplies *what it may do* — every permission fact — and is orthogonal:
switching mode never touches the agent, and vice versa. This replaces the
pre-[ADR-0207](../../adr/archive/0207-permission-modes-replace-agent-borne-authority.md)
world, where `Agent` carried both in one struct (`permission`,
`tools`/`disallowed_tools`, `can_spawn`/`spawnable_agents`, `sandbox`, `mode:
primary|subagent|all`) and nothing could change posture without changing
persona, or persona without changing posture
([ADR-0003](../../adr/archive/0003-agent-and-permission-profiles.md),
[ADR-0038](../../adr/archive/0038-physical-per-agent-tool-restriction.md),
[ADR-0040](../../adr/archive/0040-per-profile-spawn-control.md),
[ADR-0134](../../adr/archive/0134-per-profile-sandbox-scoping-and-spawn-chain-clamp.md) —
all superseded).

A session runs under exactly one core [`Agent`][profile], now
**identity plus narrowing**: `{ name, description, system_prompt, model?,
provider?, default_mode?, disallowed_tools }`.
`description` drives delegation matching (§8, the only field a spawning model
sees); `model`/`provider` are the existing per-profile model pin ([definitions](definitions.md),
unaffected by ADR-0207). The file-level definition (frontmatter + body, [definitions](definitions.md))
additionally carries `include_brief`/`skills` — baked into `system_prompt` at
load time, so they never survive as separate fields on the core struct. Any
agent may be a session root or a spawn target now; there is no more
`primary`/`subagent`/`all` distinction to gate that.

Authority lives entirely in the runtime, as the session's **permission mode**
— see §permission modes below for the full rule engine
([ADR-0207](../../adr/archive/0207-permission-modes-replace-agent-borne-authority.md)).
An agent can only **narrow** it (#936): `disallowed_tools` are rule keys in
the mode grammar that deny a matching call in the agent's session and in
every session below it, on top of whatever the resolver grades. The executor
wraps every resolver — the default `ModeResolver` and an embedder's own — in
that narrowing (`policy::AgentNarrowing`), so an agent never widens its mode
whoever grades. A narrowing deny tells the model which agent refused it.
A session's agent is the executor's lifecycle fold, else the agent a
sub-agent was spawned or resumed under (`AgentRegistry::agent_of`); a
session in neither — a root this process never saw start or call a tool —
narrows nothing (there is no strictest agent to fail closed to). In
`skutter` a `disallowed_tools` key that can never match (a tool-name glob
like `mcp__x__*`, a non-maskable tool, an unknown name) is a load error
naming the agent; `skutter inspect agents <name>` shows the list.

**Starting mode** ([ADR-0218](../../adr/archive/0218-agent-default-mode-is-a-starting-hint.md),
#752/#763). `default_mode` is a starting hint, not authority.

- **Allowed values.** It must name a built-in mode no wider than `build`
  (`research`/`plan`/`build`). Anything else, `auto` included, warns at load
  and is dropped. The shipped `plan` agent sets `default_mode: plan`.
- **Fresh roots.** Precedence is `--mode` > config `mode:` > the agent's
  `default_mode` > `DEFAULT_MODE` (`build`).
  - `run`, the implicit one-shot and the TUI share one launch path,
    `heads::start_fresh`. It sends a single `Spawn` carrying the agent and
    the launch mode (`InMsg::Spawn.mode`), so the session announces exactly
    one starting mode and never shows a "changed from" transition.
  - With no launch mode, core starts the root in the hint
    (`holly/supervisor/starting_mode.rs`), clamped on
    `EngineConfig::mode_ladder` to no wider than `DEFAULT_MODE`.
  - A typo'd `--mode`/config `mode:` stops the launch in
    `LaunchMode::resolve` (non-zero exit, nothing started). Behind that, an
    off-ladder `Spawn.mode` refuses the spawn, and `start_fresh` waits for
    `SessionStarted`-or-`Error` so a refusal is fatal rather than falling
    through to a lazily created `general`/`build` root.
- **Resumes in the TUI.** The TUI applies the same launch mode to the
  sessions it resumes (`LaunchMode`, `resume_with_mode`).
- **Spawned children.** The ladder is `research` < `plan` < `build` <
  `auto` (`EngineConfig::mode_ladder`), the same one `request_mode` widens
  along ([ADR-0267](../../adr/0267-request-mode-knob-and-configured-ladder.md)). A child takes its
  requested mode, else its agent's hint, only when the ladder shows it is no
  wider than its parent's mode. Otherwise, including any pair not on the
  ladder, the child inherits the parent's mode, so neither can widen a
  sub-tree.
- **Compaction successors** keep their source's mode.
- **Every start records its mode** on `SessionStarted { mode }`, and
  replay takes a session's mode from its last start, then folds the
  `ModeChanged`s after it — so a log that lost the start-up `ModeChanged`
  still resumes in the right mode, never the default
  ([ADR-0275](../../adr/0275-session-started-carries-the-mode.md)).
- **Resumed sessions** keep the mode their log replays; the hint never
  applies. A resumed **sub-agent** takes its nearest ancestor's current mode
  instead whenever that is stricter on the same ladder (an off-ladder pair
  keeps the replayed mode): the ancestor's live mode if it runs, else its
  logged one (its last start's, or a `ModeChanged` after it), itself
  clamped by its own ancestors. This holds on every
  resume path (explicit, cascade, ADR-0210 load, fresh process), and a
  change is a real switch, logged by the re-announced start and the
  start-up `ModeChanged` ([ADR-0246](../../adr/archive/0246-resume-under-ancestors-and-the-teardown-tail.md)).

**At a glance (epic [#111](https://github.com/xmiksay/entanglement/issues/111), synthesized in [ADR-0044](../../adr/archive/0044-agents-skills-system-prompt-epic-synthesis.md)).**
Agents and skills are **data, not code** — discovered from files, disclosed
progressively, and assembled into system prompts deterministically. The pieces
below realize one model:

- **Data, not code** — agents (`*.md` frontmatter+body), skills (`SKILL.md` dirs),
  and the provider catalog share one loader: embedded default < user
  (`${config_dir}/entanglement/…`) < project (`<root>/.entanglement/…`), later
  wins on `name`; a malformed override is a loud error. The agent and skill
  loaders share a runtime-local `layers` helper (`layers::load_layers`, #204):
  an *explicit* `ENTANGLEMENT_AGENTS_DIR`/`ENTANGLEMENT_SKILLS_DIR` override that
  points at a missing directory is `warn!`ed instead of silently swallowed (the
  default `${config_dir}` path being absent stays the normal "no user layer"
  case). The user layer is the embedder's `layers::UserLayer` argument to
  every loader (`skills::load_registry`/`resolve_registry`,
  `agents::load_registry`/`resolve_registry`/`prompt_report`,
  `slash_commands::resolve_registry_in`): `Empty` (the default), `Dir(path)`
  (exactly one dir, strict) or `Home { home, config }` (the cross-vendor +
  native dirs under them). The library reads no env var or user dir for it
  (#967): `skutter` maps `ENTANGLEMENT_*_DIR` to `Dir` and otherwise passes
  its real home/config dirs (`user_dirs::user_layer`); tests pass a `Dir`
  (#773). **Cross-vendor dirs are scanned too**
  ([ADR-0074](../../adr/archive/0074-cross-vendor-skill-and-agent-discovery.md)): within
  the user layer `~/.claude/<kind>` before the native `${config_dir}` dir, and
  within the project layer `.claude/<kind>` then `.agents/<kind>` before the
  native `.entanglement/<kind>` — native always wins on a `name` collision, and
  foreign dirs parse **leniently** (only `name`+`description` read, unknown keys
  ignored, a malformed file warned and skipped rather than aborting; strict
  `deny_unknown_fields` + abort stays for native dirs). The env override
  replaces the *whole* user layer, doubling as the cross-vendor opt-out.
  Editing a built-in is dropping a same-`name` file in a higher layer. This precedence is uniform (the
  user config/settings file follows it too) and the project layer is **trusted** —
  running inside a repo means the repo is trusted, with inspection (`skutter
  inspect`) as the mitigation rather than an enforced boundary
  ([ADR-0047](../../adr/archive/0047-local-trust-boundary.md)).
- **Progressive disclosure, recursively** — the model sees only *descriptions*
  until it acts: `name: description` rows from `list_agents` (agents) and
  `list_skills` (skills) — no roster in the `agent` schema or the prompt any
  more, so both stay byte-stable ([ADR-0226](../../adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md)) →
  full body on `load_skill` **or** preload (skills tier-2) → the definition body
  *becomes* a child's own assembled prompt at spawn.
- **Model decides *whether*, harness decides *how*** — selection is LLM reasoning
  over `description` text (no keyword/embedding router); path resolution, prompt
  assembly, authorization, and tool-list enforcement are deterministic runtime
  code. Injected content is always a `tool_result` / prompt section, never a
  spoofed `user` message.
- **Physical over prompted** — a call a mode denies is *refused by code* at
  dispatch, not a persona told not to make it. The tool's schema is still
  advertised ([advertisement & enforcement](advertisement-and-enforcement.md)
  covers why advertisement and enforcement are separate) — the guarantee is
  "the call cannot succeed", not "the model cannot see the tool".
- **Enforcement-locus split** — a gate lives where it can see the call: the
  session's permission mode, spawn bounds, the config ceiling, and plan
  authorship are all **runtime** — every tool, including
  `propose_plan`/`update_tasks`, round-trips there. See ADR-0044 for the
  original principle→enforcement map (predating ADR-0207, whose §3/§4 are the
  current enforcement mechanism) and the deferred follow-ups (skill
  provenance, skill-index masking, child-root isolation).

- An agent is chosen once, at session start (`--agent`, `config.yml` `agent:`,
  or a spawning `agent` tool call's own argument), and is fixed for that
  session's life — there is no live `SetAgent` any more
  ([ADR-0207](../../adr/archive/0207-permission-modes-replace-agent-borne-authority.md)
  §9: a persona is text already sent, so "switching" would only ever append a
  second one; a spawned sub-agent is a fresh session with its own system
  prompt, which is what delegating to a different persona actually needs). A
  profile carrying a **model pin** still rebinds the session's backend at that
  same moment, with a following `ModelChanged` (see *Per-profile model
  pinning* in [definitions](definitions.md)) — `SetModel`/`SetGeneration` themselves are unaffected and
  stay live.
- **Permission modes are the rule engine** — `entanglement-runtime::mode`
  ([ADR-0207](../../adr/archive/0207-permission-modes-replace-agent-borne-authority.md)
  §2/§4, superseding [ADR-0003](../../adr/archive/0003-agent-and-permission-profiles.md)/[ADR-0038](../../adr/archive/0038-physical-per-agent-tool-restriction.md)/[ADR-0040](../../adr/archive/0040-per-profile-spawn-control.md)/[ADR-0114](../../adr/archive/0114-capability-level-permission-keys.md)/[ADR-0134](../../adr/archive/0134-per-profile-sandbox-scoping-and-spawn-chain-clamp.md)/[ADR-0148](../../adr/archive/0148-glob-patterns-in-the-agent-tool-mask.md)/[ADR-0192](../../adr/archive/0192-universal-advertisement-enforcement-at-dispatch.md)/[ADR-0198](../../adr/archive/0198-out-of-mask-tool-calls-are-approvable.md)).
  A `Mode` is `{ name, default: Permission, rules: Rules, limits: Limits }`
  — no sandbox posture: process confinement is `skutter`'s, from the env
  (#978, [gates §8](../gates/host-tools.md)); a `ModeTable` is a named
  set of them. `skutter` compiles in exactly four — `research`, `plan`,
  `build`, `auto` — and reads no `modes/` directory: a user can tune one via
  `config.yml` `modes:` ([approvals & grants](approvals-and-grants.md)) but never define, add, or remove one; an
  embedder supplies its own table via `ModeTable::new` (the seam
  multi-tenant/custom-posture embedding needs, mirroring how `Agent`
  registries are pluggable). `entanglement-core` carries only an opaque
  `mode: String` on the session — it persists it, replays it, and emits
  `OutEvent::ModeChanged`, but never evaluates it; `Permission`/
  `PermissionProfile` (unchanged shapes: `Allow`/`Ask`/`Deny`, a
  `(pattern, grade)` rule list + a `default`) stay core types — no longer
  carried by `Agent`, which dropped its `permission` field entirely —
  now serving only as the `config.yml` `permissions:` ceiling's wire shape
  ([approvals & grants](approvals-and-grants.md)); `Capability` is new and lives entirely in the runtime
  (`entanglement-runtime::capability`), never in core.
  Every registered `Tool` declares `fn capabilities(&self) -> &'static
  [Capability]` — `Read`/`Write`/`Exec`/`Plan`/`Control`, a **slice** because
  `script` is genuinely multi-capability (`Read`+`Write`+`Exec`); the
  handful of runtime-owned pseudo-tools with no `ToolRegistry` entry
  (`agent`/`agent_send`/`poll`/`ask_user`/`list_agents`/`list_models`/
  `list_skills`/`list_mcp`/`mcp_tools`/`update_tasks`/`request_mode` ⇒
  `Control`; the registry tool `load_skill` is `Control` too, `propose_plan` ⇒ `Plan`) resolve
  through a small hardcoded table (`capability::runtime_owned`) instead. A
  **`Capability::Control`-only tool is never graded** — checked by capability
  (`capability::bypasses_grading`), not a second interception table, so it
  automatically covers every current and future bookkeeping tool with
  nothing to update at grading time; it reads/writes/executes nothing on the
  host itself. The exception is **spawning**: `agent`/`agent_send` stay
  `Control` (so a `control` class rule reaches them) but are graded like any
  tool, since a spawn starts a session that runs tools
  ([ADR-0232](../../adr/archive/0232-spawning-is-graded-bookkeeping-control-tools-non-maskable.md)) — the built-in modes class-allow `control`, so spawning
  runs unprompted unless a rule says otherwise. The `control` class key
  matches only a tool whose capabilities are exactly `[Control]`: its allow
  would otherwise lift a mixed tool (`exec` + `control`) off the mode's
  `default`. `request_mode` is the one
  ungraded Control tool whose semantics still force-park an approval
  (§permission-widening, [advertisement & enforcement](advertisement-and-enforcement.md)), mirroring `propose_plan`.
  **Grading**: a mode's `rules` is one flat list of `deny`/`allow`/`prompt`
  entries (`prompt` is the YAML spelling of `Permission::Ask` — the config
  surface uses the word a user thinks in, the enum keeps core's name), each
  keyed by a bare tool name, `*`, an **argument-scoped** `tool(pattern)`
  (unchanged ADR-0051/#173 grammar — the `*`/`?` glob matches the argument
  the registered tool declares, `Tool::permission_scope` +
  `Tool::permission_arg` (#962): the command for
  `bash`, the target path for `edit`/`write`/`read`/`apply_patch`,
  the `pattern` for `glob`, the file filter for `grep`, the script
  `path` for `script` — canonicalized, so a link grades as where it points
  ([ADR-0228](../../adr/archive/0228-rhai-path-and-args-skill-tools-frontmatter-removed.md)),
  the normalized URL for `web_fetch`, `{METHOD} {url}` for `http`, the
  profile a spawn runs for `agent` (an omitted `agent` is the default
  `general`, so `agent(general)` covers it) and the trimmed `agent_id`
  handle for `agent_send`
  ([ADR-0235](../../adr/archive/0235-scoped-spawn-rules-grade-the-target.md));
  an `ArgKind::Path` argument grades **root-relative**, ADR-0125; any
  other tool — every `mcp__<server>__<tool>` among them — declares no
  argument, so only its bare rule matches, and a scoped key on one warns
  once the engine has its registry (`Config::warn_unscopable_rules`,
  #878/#962)), a workdir-scoped `tool{pattern}` (unchanged ADR-0116/#425
  grammar — only a tool whose scope declares a `workdir` carries one, among
  the host tools `bash`, so a `{…}` scope on any other tool never matches
  and warns the same way, #881; a key carries one scope, so a combined
  `bash(git *){/x}` matches nothing and warns too), or a bare
  capability-class name
  (`read`/`write`/`exec`/`plan`/`control` — a scoped key always names the
  literal tool instead, since scoping has no class grammar). Both scoped
  grammars run through the runtime's one matcher,
  `entanglement_runtime::mode::rule_matches`.
  **One precedence (#936): deny > prompt > allow, first match** — any
  matching `deny` wins, else any matching `prompt`, else any matching
  `allow`, else the mode's `default`; within the winning grade the first
  declared rule decides (the key a repeat escalation keys on, ADR-0247).
  The same rule grades a mode, a `config.yml` `modes:` tuning, the
  `permissions:` ceiling and an agent's `disallowed_tools`. Key length,
  kind and order weigh nothing, so an `allow` never carves an exception out
  of a `deny` or a `prompt`: `build`'s bare `prompt: [script]` asks for every
  script although `write`/`exec` are class-allowed, and only a grant or a
  `script.trusted` folder lifts it; `plan` mode has no plans-folder write
  carve-out — its plan is written through `propose_plan` (the `plan`
  class). The tuning guard refuses an `allow`/`prompt` a class deny of the
  same mode shadows, since it could never take effect; a `script` rule is
  judged on what its launch is graded on — `Read` alone in a read-grading
  mode, so `research: prompt: [script]` is accepted and cards every launch
  (`mode::tune`). The `script` launch is graded like any tool, on its canonical
  script `path` (`script(scripts/deploy/*)`; an inline script matches only a
  bare `script` rule; a 0.8 `rhai` rule is a `skutter` config load error), and a script's nested calls by the same rules as direct
  calls — one rule set. In a mode with a rule denying the `write` or
  `exec` class (`research`, `plan`; `Mode::read_grades_scripts` — not a
  `default: deny`, a bare `script` rule or a scoped write deny) the launch
  is **read-graded**
  ([ADR-0273](../../adr/0273-read-graded-script-launch-and-model-only-repeat.md), #1048):
  graded on `Read` alone and run Ask per command, never force-allowed (a
  trusted folder and **Run all** grant nothing there, and a run's Run all
  or trusted posture lapses when its session's or an ancestor's mode
  switches into such a mode). The run is **read-confined** for life
  (`Posture::ReadConfined`): after a switch to a mode that does not
  read-grade (a `propose_plan` approval into `build`), its every call but
  a read is refused `denied` — relaunch it to act with that mode's
  authority.
  Each nested call is graded by the mode's rules: a write tool is a
  catchable `Err(denied)`, while an exec the mode's own allow list admits
  (`research`'s curated `bash(sed*)`, `bash(find*)`, `process::Command`
  graded as `bash`) runs as it would directly — and can modify files
  (#1081); nothing beyond those rules is guaranteed. The
  check reads the session's mode only: an agent's `disallowed_tools:
  [write]` or a `write` ceiling deny still refuses the launch in a mode
  that lets scripts write (a script carries `Write`), and in a read-graded
  mode it has nothing to refuse at launch — the nested writes it covers are
  denied call by call. A compound command — the argument of any tool
  that declares `ArgKind::Command`, such as `skutter`'s `bash` (#968;
  `&&`/`||`/`;`/`|`/`&`, ADR-0197) — grades **per segment**, folding to the most restrictive result, and
  anything the conservative splitter can't fully parse (`SplitOutcome::Opaque`
  — redirection, substitution, a heredoc, subshell grouping) grades at the
  mode's `default` outright — never a whole-string guess. A `Deny` is
  **absolute**: a flat decline naming the mode and the way out (`` tool `x`
  denied by mode `research` — use /mode to switch ``; a resolver's own
  `Deny` reason replaces it, #964 —
  [hooks & seams](../gates/hooks-and-seams.md)), no prompt, no escape
  hatch except the user's own `/mode`/`request_mode` (when served,
  [ADR-0267](../../adr/0267-request-mode-knob-and-configured-ladder.md)); `Ask` parks an ordinary
  approval exactly as before. (The skill-alias rewrite that used to precede
  grading is gone with skill `tools:`, [ADR-0228](../../adr/archive/0228-rhai-path-and-args-skill-tools-frontmatter-removed.md).)
  MCP tools grade like any other tool by name
  or pattern; today every `mcp__*` tool's `Capability` is hardcoded to
  `Write` (`McpTool::capabilities`, a deliberate fail-safe — an external
  server is opaque, it could do anything) with no per-server capability hint
  yet, unlike the retired ADR-0117 fan-out — a research-mode session
  therefore prompts/denies an MCP tool by the mode's `default`/`exec`-class
  rules unless a mode rule names it explicitly.
- **Unattended is a fact about the session**
  ([ADR-0207](../../adr/archive/0207-permission-modes-replace-agent-borne-authority.md)
  §11, amended by
  [ADR-0247](../../adr/archive/0247-attended-sessions-wait-for-their-approver.md)).
  A mode with a finite `question_timeout` (`auto`) is unattended only while
  no head watches the session or any of its ancestors
  (`entanglement-runtime::attendance`; the TUI watches every session, a
  `serve` connection the sessions it owns, `run`/`pipe` none). Unattended,
  a first `Ask` collapses to a refusal that says repeating the call in
  the same turn will ask the user, a repeat in that turn parks a card
  bounded by `question_timeout` (no answer is a refusal), and an
  `ask_user` question defaults to its first option. A repeat is the same
  call when the same scoped rule naming the tool graded it
  (`bash(rm -r*)`), else the same graded name and exact argument — a
  script's `read_raw` and the model's `read` of one path match
  (`run_limits::Repeat`, `Mode::deciding_rule`). **Only the model repeats**
  ([ADR-0273](../../adr/0273-read-graded-script-launch-and-model-only-repeat.md)):
  its direct call, or a relaunched script (a new run) making the call; a
  script retrying a call (graded name + permission argument) its run was refused
  is refused again and never parks — still recorded in the turn, so a
  relaunch escalates — while another call under the same rule follows the
  turn's record like any call. A run keeps its refusals across a mode change
  (they only stop its own retries from parking).
  A script-only tool (`http`) has no direct repeat, so its refusal names
  only the relaunch. The turn's refusals are shared, so one run's refusal
  lets a concurrent run's same call escalate (accepted).
  A `Deny` never escalates. Attended, an `Ask` parks
  at once and nothing times out; a watcher arriving cancels a running
  deadline for good, and a waiting item outlives its watcher (listed,
  answerable; resume re-offers it after a hibernate still waiting — the
  waiver is kept per park until answered or the session ends, in memory, so
  a restart re-parks it under whoever watches then).

[profile]: ../../../entanglement-core/src/protocol.rs

---

Next: [§3 — Mode tuning, approvals, grants & the permission ceiling](approvals-and-grants.md)
