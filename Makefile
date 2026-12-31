.DEFAULT_GOAL := help
CARGO ?= cargo
PKG ?= 

## ---------- targets ----------
.PHONY: help build install run run-json run-tui pipe serve sessions inspect test test-unit test-integration test-live test-live-matrix test-gates lint fmt check-fmt verify clean check tree check-lean file-cap doc-cap userid msrv msrv-version coverage tag

# Forbidden-crate sets for the dependency-hygiene gates (issue #207; ADR-0006,
# amended by ADR-0053; ADR-0025). These are the *policy*; scripts/dep-gate.sh is
# the shared *mechanism* (unified edge policy + a hard fail on cargo error/empty
# output, closing the vacuous-pass defect #207).
#
# CORE_FORBIDDEN — UI/web-server crates that must never reach entanglement-core.
# reqwest/hyper/tower are NOT here: they now ride in legitimately via provider
# (ADR-0053). Beyond ADR-0053's named set (clap/axum/tonic/crossterm/ratatui)
# this also bans the web/websocket stacks the old grep let sail through
# (warp/actix/rocket/tungstenite/ureq — the #207 blocklist-completeness gap).
CORE_FORBIDDEN ?= clap|axum|warp|actix-web|actix|rocket|tonic|tungstenite|crossterm|ratatui|ureq
# LEAN_FORBIDDEN — CLI/TUI/web-server crates that must stay out of the runtime
# library, in its default *and* its no-default-features build (ADR-0025's set,
# amended by ADR-0053). Since #931 every head (clap, the TUI render stack, the
# axum `serve` server) lives in the `skutter` crate instead.
LEAN_FORBIDDEN ?= clap|ratatui|crossterm|syntect|pulldown-cmark|diffy|tracing-subscriber|axum

# Minimum line-coverage % the release gate enforces. First measured baseline
# (issue #107) was 65% workspace lines; floor set just under it to absorb CI
# variance. Ratchet up as coverage improves — never lower it.
COV_MIN ?= 60

# The declared MSRV, read from the workspace `rust-version` so the manifest stays
# the single source of truth for `make msrv` and its CI job.
MSRV ?= $(shell sed -n 's/^rust-version = "\(.*\)"/\1/p' Cargo.toml)

help: ## show this help
	@grep -E '^[a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) | awk 'BEGIN{FS=":.*?## "}{printf "  \033[36m%-17s\033[0m %s\n", $$1, $$2}'

build: ## cargo build --workspace
	$(CARGO) build --workspace

install: ## install the `skutter` binary into $CARGO_HOME/bin (cargo install --path)
	$(CARGO) install --path skutter --locked

run: build ## run one turn on the configured provider (no key: hint + exit 2; ENTANGLEMENT_PROVIDER=echo for the offline stub)
	$(CARGO) run -p skutter -- run "Hello, Holly!" $(ARGS)

run-json: build ## stream one turn as NDJSON events (like opencode run --format json; same provider rules as `run`)
	$(CARGO) run -p skutter -- run --format json "Hello, Holly!"

run-tui: build ## launch the terminal UI (first-run setup dialog when no provider is configured)
	$(CARGO) run -p skutter -- tui

pipe: build ## stdio pipe head — InMsg + skutter frames NDJSON on stdin, OutEvent + replies NDJSON on stdout (same provider rules as `run`)
	$(CARGO) run -p skutter -- pipe

serve: build ## WebSocket serve head — local loopback HTTP+WS on 127.0.0.1 (ARGS='--port 4517')
	$(CARGO) run -p skutter -- serve $(ARGS)

sessions: build ## list past conversations (resume by the ID column)
	$(CARGO) run -p skutter -- sessions

inspect: build ## inspect resolved prompt/agents/skills/config/aux-models/mcp-tokens/mcp/session, no engine (ARGS='prompt --agent general' | agents | 'skills --disclosures' | config | aux-models | mcp-tokens | mcp | 'session <id>')
	$(CARGO) run -p skutter -- inspect $(ARGS)

check: ## cargo check --workspace (fast typecheck)
	$(CARGO) check --workspace

# Every test-running target (test*, coverage) runs with HOME/XDG dirs in an
# empty sandbox and fails if a test wrote there (#747) — a test must never
# touch the developer's real session logs, grants, config or managed files.
test: ## all tests (unit + integration), HOME/XDG-sandboxed: fails if any test writes there
	@CARGO='$(CARGO)' sh scripts/test-isolated.sh test --workspace

test-unit: ## unit tests only (HOME/XDG-sandboxed)
	@CARGO='$(CARGO)' sh scripts/test-isolated.sh test --workspace --lib --bins

test-integration: ## integration tests only (tests/ dirs, HOME/XDG-sandboxed)
	@CARGO='$(CARGO)' sh scripts/test-isolated.sh test --workspace --test '*'

# Opt-in live probes (network + real keys; each test skips when its key is
# unset): the z.ai probes pinning ADR-0226's provider facts, and the #934
# tool-surface guard against z.ai and Anthropic, run independently so a failing
# z.ai probe never hides the guard's result. LIVE_ENV (ZAI_API_KEY,
# ANTHROPIC_API_KEY), when present, is sourced first by every live target. Kept
# out of `test`/`verify`.
LIVE_ENV ?= $(HOME)/.config/entanglement/live.env
test-live: ## live z.ai discovery/cache probes + the #934 tool-surface guard on z.ai/Anthropic (sources LIVE_ENV; skip without keys)
	@set -a; if [ -f '$(LIVE_ENV)' ]; then . '$(LIVE_ENV)'; fi; set +a; \
	status=0; \
	$(CARGO) test -p entanglement-provider --test live_tool_discovery -- --ignored --nocapture --test-threads=1 || status=1; \
	$(CARGO) test -p entanglement-runtime --test live_tool_surface -- --ignored --nocapture --test-threads=1 || status=1; \
	exit $$status

test-live-matrix: ## live z.ai tool-use matrix: every GLM model × call encodings × discovery shapes × tasks (#826); JSONL + markdown under scratch/ (sources LIVE_ENV)
	@set -a; if [ -f '$(LIVE_ENV)' ]; then . '$(LIVE_ENV)'; fi; set +a; \
	$(CARGO) test -p entanglement-provider --test live_tool_matrix -- --ignored --nocapture --test-threads=1

lint: ## cargo clippy, warnings = errors
	$(CARGO) clippy --all-targets -- -D warnings

fmt: ## cargo fmt (write)
	$(CARGO) fmt --all

check-fmt: ## cargo fmt --check (CI)
	$(CARGO) fmt --all -- --check

# Core hygiene gate (ADR-0006, amended by ADR-0053): entanglement-core must pull
# in zero UI/web-server crates. Since ADR-0053 inverted the seam, core depends on
# entanglement-provider and so legitimately carries `reqwest`/`hyper` (the LLM
# transport) transitively — those are no longer forbidden. The shared
# scripts/dep-gate.sh runs `cargo tree` and hard-fails on a cargo error or empty
# output (no more vacuous pass, #207).
tree: ## fail if entanglement-core pulls a forbidden UI/web-server crate
	@CARGO='$(CARGO)' sh scripts/dep-gate.sh entanglement-core '$(CORE_FORBIDDEN)' -p entanglement-core

# Lean gate (ADR-0025, amended by ADR-0053): entanglement-runtime must stay free
# of CLI/TUI/web-server crates so library consumers get a light build. It
# checks exactly the feature sets embedders build (#942): the default
# (`skutter`; site's `provider` is the same set) and --no-default-features
# (nexial) — dependency tree, then clippy over the crate alone, so feature
# unification matches what an embedder resolves. `reqwest`/`hyper` ride in via
# core → provider and are not forbidden here. Same shared mechanism as `tree`.
check-lean: ## fail if the runtime library in an embedder feature set (default, no-default-features) pulls CLI/TUI/web-server crates or warns
	@CARGO='$(CARGO)' sh scripts/dep-gate.sh runtime '$(LEAN_FORBIDDEN)' -p entanglement-runtime
	@CARGO='$(CARGO)' sh scripts/dep-gate.sh lean-runtime '$(LEAN_FORBIDDEN)' -p entanglement-runtime --no-default-features
	$(CARGO) clippy -p entanglement-runtime --all-targets -- -D warnings
	$(CARGO) clippy -p entanglement-runtime --no-default-features --all-targets -- -D warnings

# Self-test for the shared dep-gate mechanism (stubbed cargo; proves the #207
# vacuous-pass fix). Fast, no build — kept out of `verify` (CI runs it as its
# own step). Runs with the default tools, then under POSIXLY_CORRECT=1 (strict
# POSIX GNU grep/find), so a gate leaning on a GNU extension fails here instead
# of silently on another platform (#770). mawk ignores POSIXLY_CORRECT, so the
# file-cap counter's strict-POSIX awk coverage is a separate `gawk --posix` run
# (#779), plus an `AWK=mawk` run (CI ubuntu's default awk); each is skipped
# when that awk isn't installed — unless REQUIRE_AWKS=1 (set by CI, which
# installs both), where a missing awk fails instead of silently dropping the
# coverage after a runner-image change.
test-gates: ## run scripts/dep-gate.test.sh (dep-gate + userid + file-cap + doc-cap + test-isolated self-tests), default + strict POSIX (REQUIRE_AWKS=1: missing gawk/mawk fails)
	@sh scripts/dep-gate.test.sh
	@echo '--- strict POSIX (POSIXLY_CORRECT=1) ---'
	@POSIXLY_CORRECT=1 sh scripts/dep-gate.test.sh
	@if command -v gawk >/dev/null 2>&1; then \
		echo "--- AWK='gawk --posix' ---"; AWK='gawk --posix' sh scripts/dep-gate.test.sh; \
	elif [ "$(REQUIRE_AWKS)" = 1 ]; then echo 'FAIL: gawk not installed (REQUIRE_AWKS=1)' >&2; exit 1; \
	else echo '--- gawk not installed; skipping the strict-POSIX awk run ---'; fi
	@if command -v mawk >/dev/null 2>&1; then \
		echo '--- AWK=mawk ---'; AWK=mawk sh scripts/dep-gate.test.sh; \
	elif [ "$(REQUIRE_AWKS)" = 1 ]; then echo 'FAIL: mawk not installed (REQUIRE_AWKS=1)' >&2; exit 1; \
	else echo '--- mawk not installed; skipping the AWK=mawk run ---'; fi

# 400-line file cap (AGENTS.md; issue #451). Grandfathered violations live in
# scripts/file-cap-allowlist.txt, which must shrink as files get split — the
# gate fails just as loud on a stale (now-compliant) allowlist entry as on a
# fresh violation.
file-cap: ## fail if a src file exceeds 400 code lines and isn't grandfathered
	@sh scripts/file-cap-gate.sh

# 400-line doc cap (#848): every docs/**/*.md outside the immutable docs/adr/
# log, plain `wc -l`, no allowlist — an over-cap module splits into a sub-page
# directory and keeps its file as the index.
doc-cap: ## fail if a docs/**/*.md (outside docs/adr/) exceeds 400 lines
	@sh scripts/doc-cap-gate.sh

# UserId hygiene gate (ADR-0181/ADR-0184, #687): the runtime crate and the
# `skutter` CLI must never name `UserId` — per-user seams live in the provider
# crate and the embedder.
userid: ## fail if UserId appears anywhere in entanglement-runtime/src or skutter/src
	@sh scripts/userid-gate.sh entanglement-runtime/src
	@sh scripts/userid-gate.sh skutter/src

# MSRV gate (#728): typecheck on the declared `rust-version` toolchain against
# the committed lockfile, so the claim is tested rather than asserted. Separate
# from `verify` (which runs the pinned rust-toolchain.toml compiler) and its own
# target dir so the two toolchains don't thrash each other's build cache.
msrv-version: ## print the declared MSRV (the CI msrv job selects its toolchain from this)
	@echo $(MSRV)

msrv: ## cargo check (full + lean runtime) on the declared MSRV toolchain
	rustup toolchain install $(MSRV) --profile minimal
	CARGO_TARGET_DIR=target/msrv $(CARGO) +$(MSRV) check --locked --workspace --all-targets
	CARGO_TARGET_DIR=target/msrv $(CARGO) +$(MSRV) check --locked -p entanglement-runtime --no-default-features --all-targets

verify: check-fmt tree check-lean file-cap doc-cap userid lint test ## full CI-equivalent gate locally

# Release gate (issue #107): workspace line coverage via cargo-llvm-cov. Fails
# below COV_MIN, writes lcov.info + a Cobertura XML for artifact upload / badges.
# Install the tool locally with: cargo install cargo-llvm-cov --locked
coverage: ## cargo llvm-cov --workspace, fail under COV_MIN%
	@CARGO='$(CARGO)' sh scripts/test-isolated.sh llvm-cov --no-report --workspace
	$(CARGO) llvm-cov report --lcov --output-path lcov.info
	$(CARGO) llvm-cov report --cobertura --output-path cobertura.xml
	$(CARGO) llvm-cov report --fail-under-lines $(COV_MIN)

clean: ## cargo clean
	$(CARGO) clean

# Release tagging (issue #362). Refuses on a dirty tree or a red `make verify`
# so tagging stays a single trustworthy command; does NOT push — that's a
# separate, explicit `git push origin $(VERSION)` (see docs/releasing.md).
tag: verify ## cut a release tag (VERSION=v0.1.0 make tag): refuses dirty tree / red verify, does not push
	@test -n "$(VERSION)" || (echo "tag: VERSION=vX.Y.Z is required, e.g. 'make tag VERSION=v0.1.0'" >&2; exit 1)
	@git diff --quiet && git diff --cached --quiet || (echo "tag: working tree is dirty, commit or stash first" >&2; exit 1)
	@case "$(VERSION)" in v[0-9]*.[0-9]*.[0-9]*) ;; *) echo "tag: VERSION must look like vX.Y.Z, got '$(VERSION)'" >&2; exit 1 ;; esac
	@pkg_version=$$($(CARGO) metadata --no-deps --format-version 1 | grep -o '"version":"[^"]*"' | head -1 | cut -d'"' -f4); \
	if [ "$(VERSION)" != "v$$pkg_version" ]; then \
		echo "tag: VERSION=$(VERSION) does not match workspace.package.version $$pkg_version (bump Cargo.toml first)" >&2; exit 1; \
	fi
	@core_pin=$$(grep -o 'entanglement-core = { path = "entanglement-core", version = "[^"]*"' Cargo.toml | cut -d'"' -f4); \
	provider_pin=$$(grep -o 'entanglement-provider = { path = "entanglement-provider", version = "[^"]*"' Cargo.toml | cut -d'"' -f4); \
	pkg_version=$$($(CARGO) metadata --no-deps --format-version 1 | grep -o '"version":"[^"]*"' | head -1 | cut -d'"' -f4); \
	if [ "$$core_pin" != "$$pkg_version" ] || [ "$$provider_pin" != "$$pkg_version" ]; then \
		echo "tag: workspace.dependencies pins (core=$$core_pin, provider=$$provider_pin) do not match workspace.package.version $$pkg_version (bump Cargo.toml lines 18-19 too)" >&2; exit 1; \
	fi
	@grep -q "^## \[$(VERSION:v%=%)\]" CHANGELOG.md || (echo "tag: CHANGELOG.md has no '## [$(VERSION:v%=%)]' section (write the release notes first)" >&2; exit 1)
	git tag -a "$(VERSION)" -m "$(VERSION)"
	@echo "Tagged $(VERSION). Push with: git push origin $(VERSION)"
