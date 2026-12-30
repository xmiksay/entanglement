# AGENTS.md

Compact ramp-up for AI agents working in `entanglement`. Every line below is
something you'd plausibly get wrong without being told. For the *why* and depth,
read the authoritative sources it defers to:

- **`.claude/CLAUDE.md`** — the full project brief (stack, crates, contract, conventions, open work). Read this first.
- **`docs/architecture.md`** — architecture reference, now a per-module index under `docs/architecture/` (actor model, wire protocol, heads, host tools); each module file is an index over the sub-pages in its own directory (e.g. `docs/architecture/gates/`), and every doc page stays under the 400-line cap (`make doc-cap`).
- **`docs/adr/`** — the *why* behind hard-to-reverse choices: topic ADRs (ADR-0250…0265, `Proposed` until verified in practice) indexed in `docs/adr/README.md`; ADR-0001…0249 archived unchanged in `docs/adr/archive/`, each `ADR-NNNN`'s current status and topic ADR in `docs/adr/archive/MAPPING.md`.

## Commands — drive through `make`, NOT raw `cargo`

This is a hard project rule, not a style preference. The Makefile wraps every
command and `make help` lists them. Key targets:

- **`make verify`** — the pre-"done" gate. Equals `check-fmt + tree + check-lean + file-cap + doc-cap + userid + lint + test`. Run it before declaring a task complete or pushing.
- **`make tree`** — the **non-obvious** one. It's the dependency-hygiene gate (ADR-0006, amended by ADR-0053): `entanglement-core` must pull in **zero** UI/web-server crates. Adding `clap`/`axum`/`warp`/`actix-web`/`actix`/`rocket`/`tonic`/`tungstenite`/`crossterm`/`ratatui`/`ureq` to `entanglement-core` will make `make verify` fail here even though `cargo build` is green. `reqwest`/`hyper`/`tower` are **not** forbidden — they ride in legitimately via provider (ADR-0053).
- **`make file-cap`** — enforces the 400-line file cap below (issue #451). A currently-over-cap file must be listed in `scripts/file-cap-allowlist.txt` (grandfathered debt) or the gate fails; splitting a file below the cap requires deleting its row in the same change, or the gate fails the other way (a stale allowlist entry).
- **`make doc-cap`** — the same 400-line cap for prose (#848): every `docs/**/*.md` outside the immutable `docs/adr/` log, plain `wc -l`, no allowlist. Split an over-cap doc along a section seam into a sub-page directory named after it and keep the original file as the index, preserving its section headings (anchors) as pointer stubs.
- `make test-unit` / `make test-integration` — split suites (`--lib --bins` vs `--test '*'`). Every test-running target (incl. `make coverage`) runs with `HOME`/`XDG_*` pointed at an empty sandbox and **fails if any test writes there** (`scripts/test-isolated.sh`, #747): a test injects its paths (`skutter::session_store::SessionStore::at`, `InMemoryGrantStore::new()`, `skutter::state::FileGrantStore::at`, `skutter::config::Config::load_with`, `skutter::skills::load_registry` with a `UserLayer::Dir`, …) and never touches the developer's real data/config dirs — nor mutates process env another test reads (an env read is a pure function over an injected lookup, tested as such; #773). Plain `cargo test` holds too: `entanglement-runtime` resolves no user dir at all (the embedder passes paths, #967), and in `skutter` every home/config/data-dir read goes through its `user_dirs`, which **panics under `cfg(test)`** (as does the provider catalog's `providers.yml` fallback), so a unit test reaching a real user dir fails loudly. A test spawning `skutter` uses `isolated_skutter()` (`skutter/tests/it/skutter_cmd.rs`), which sets the sandbox dirs on the child only.
- `make run` / `make run-json` / `make run-tui` — build + run the `skutter` binary one turn (text / NDJSON / TUI); `make pipe` / `make serve` start the stdio pipe / local WebSocket heads. `make inspect ARGS=…` prints the resolved prompt/agents/skills with no engine; `make sessions` lists past sessions.

For a **single test** the Makefile has no target — raw cargo is fine here:
`cargo test -p entanglement-core --lib session::tests::<name>`.

Build jobs are capped at 4 via `.cargo/config.toml`; don't override unless asked.

## The one crate boundary that matters

Workspace = `entanglement-core`, `entanglement-provider`, `entanglement-runtime`, `skutter`. Dependency
direction is `provider (leaf) ← core ← runtime ← skutter` (ADR-0053, inverting ADR-0006/0007):

- **`entanglement-provider`** — the **leaf** crate (no `entanglement-*` deps): owns the LLM ABI — the `Llm` *trait* + DTOs — plus all concrete backends over `reqwest`, built only from a catalog entry + key (`factory_for`/`resolve_model`, #940). Usable standalone.
- **`entanglement-core`** — the actor engine. Depends on provider, drives `dyn Llm`, and re-exports the ABI. **Zero UI/web-server deps** (enforced by `make tree`): `clap`/`axum`/`crossterm`/`ratatui` are *forbidden*, but `reqwest`/`hyper`/`tower` ride in transitively via provider and are allowed (ADR-0053).
- **`entanglement-runtime`** — the embeddable library: the `Tool` trait, execution, permission dispatch, sessions, the persistence tap over a `RecordSink`. It ships no host tool and no filesystem-root logic (#968), reads no config or env file and resolves no user dir: the embedder hands it plain values (#967). It stores no session log, loads no agent or skill file, runs no aux model and keeps no global MCP roster (#932) — MCP servers attach only through a session's scope (`mcp::McpScopes`, #941). **No binary and no CLI/TUI/web-server deps** in any feature set (`make check-lean` gates the default and the `--no-default-features` build).
- **`skutter`** — the coding CLI (binary `skutter`, `publish = false`, #931): every head — stdio `run`/`pipe`, the TUI, the WebSocket `serve` head — plus the host tools (`skutter::host`: file/search/shell/fetch tools, containment, the escape-root `PermissionResolver` wrapper, `/cd`, the bwrap sandbox, #968), slash commands, `inspect`, the layered `config.yml`, the managed state files, the definitions watcher and `config set-key`, the on-disk session store and per-write backups, file-based agents/skills and the system-prompt assembly, the aux models and its MCP scope over the `mcp:` map with live add/remove and OAuth (#932, #941), and its own coding protocol extension (`skutter::protocol`: the MCP admin and `ReplayFrom` frames, never engine variants, #939). Built on the runtime's public API only.

Heads depend on core, **never the reverse.**

## Code conventions (this repo-specific)

- **Files must not exceed 400 lines of code.** Split long files into modules when they exceed this limit. Enforced by `make file-cap` (issue #451; every line except a test module gated by the exact `#[cfg(test)]` form counts — a compound `#[cfg(all(test, …))]` module or a `#[cfg(test)]` helper counts too, #745) — see `scripts/file-cap-allowlist.txt` for the shrinking list of grandfathered violations.
- **Tests ship with the change.** Pure logic → in-module `#[cfg(test)] mod tests`; actor/protocol behavior → `entanglement-core/tests/` (e.g. `actor.rs`, `turn_loop.rs`); runtime behavior → `entanglement-runtime/tests/` (stub tools only — the library has no host tool); host-tool and script-binding behavior → `skutter/tests/host/` and `skutter/tests/script.rs`; the session store, file-based definitions and aux models → `skutter/tests/coding/`; head behavior (a spawned `skutter`, the `serve` socket) → `skutter/tests/it/`.
- **No panicking operators on I/O / user / network / config paths** in `entanglement-core`. Propagate with `?` + `.context()`. `.unwrap()`/`.expect()` only in tests or provably-unreachable spots (then `.expect("invariant …")`).
- **Comments: WHY, not WHAT.**
- Rust stable, edition 2021, MSRV 1.88 (`rust-version` in the workspace `Cargo.toml`); the dev/CI toolchain is pinned to an exact release in `rust-toolchain.toml` (bump deliberately, fixing new lints in the same change).

## Commit & PR workflow

- **Conventional Commits with a real scope**: `feat(engine): …`, `fix(cli): …`, `docs: …`. No `Co-Authored-By` trailer.
- **Fast-forward only; never commit to `master`.** Work on a feature branch; rebase; push `--force-with-lease` (never `--force`) after a rebase.
- **An ADR only for a hard-to-reverse boundary, protocol or security decision** (crate boundary / embedder API, wire shape, permission or trust model) — never one per PR, never for a feature, refactor or fix. Topic ADRs are amended by a new ADR that links back, not edited per PR. Never edit an archived ADR: a PR that removes or changes what one decided updates its row in `docs/adr/archive/MAPPING.md` (`removed by #N` / `changed by #N`). The *what is* goes in `docs/architecture/` in the same change.
- **Never touch `CHANGELOG.md` in a feature/fix PR.** The changelog is written once, at release time, generated from `git log <last-tag>..HEAD` + the release's closed issues ([`docs/releasing.md`](docs/releasing.md)). Per-PR `[Unreleased]` entries conflict on every concurrent merge — leave the file alone.
- Full issue→PR loop (branch → push → PR → address review): see the `/git` skill at `.agents/skills/git/SKILL.md`.
- **Cutting a release**: `make tag VERSION=vX.Y.Z` (refuses dirty tree / red `make verify` / a version that doesn't match `workspace.package.version`), then `git push origin vX.Y.Z`. Full runbook, including the one-time crates.io Trusted Publishing setup: [`docs/releasing.md`](docs/releasing.md).

## Runtime env (for `make run`/`skutter`)

With no provider configured, `run`/`pipe`/`serve` print a hint and exit 2 and
the TUI opens its first-run setup dialog (ADR-0222). For an offline dev loop
set `ENTANGLEMENT_PROVIDER=echo` (the `EchoLlm` stub, no network). To hit a
real backend:

- `ENTANGLEMENT_PROVIDER` = `zai` (primary) | `zai_paas` | `openai` | `ollama` | `anthropic` | `gemini` | `echo`; or auto-detected by key presence (z.ai first).
- `<PROV>_API_KEY` / `<PROV>_MODEL` / `<PROV>_API_BASE` (Ollama is keyless). The retired `<PROV>_BASE`/`_RPM`/`_CONCURRENCY` suffixes are not read (no warning, #920).
- `bash` (a real shell) is registered **unconditionally** (ADR-0195; there is no opt-in env var) and graded by the session's permission mode (`--mode research|plan|build|auto`, default `build`; ADR-0207) like every other tool. It is the one exec tool; `glob`/`grep` are script-only bindings (`host::glob`/`host::grep`), graded under their own names (ADR-0226). Each host tool declares its own async script functions at module paths (`Tool::script_bindings`, `skutter::host::script_bindings`, #933, #1019) — the library's engine binds no file or process function. `bash`'s background jobs (`background=true`) — and a backgrounded `script` run's — are joined with the always-available runtime-owned `poll` tool (#605/#606). It runs unsandboxed by default but can be bubblewrap-confined via `ENTANGLEMENT_SANDBOX=bwrap` (ADR-0104, `skutter`'s `host::sandbox`) — the env is the only input; a mode carries no sandbox posture (#978). The sandboxed `script` tool (Rune, ADR-0269) needs no opt-in either.
