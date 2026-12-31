# Gates & host tools §8 — `web_fetch` and undo/rewind

> Part of the [gates & host tools module](../gates-and-host-tools.md) of the [architecture overview](../../architecture.md).

### `web_fetch` — SSRF-guarded page fetch — [ADR-0220](../../adr/archive/0220-web-fetch-ssrf-guard-and-clipboard-image-paste.md) (#736), [ADR-0225](../../adr/archive/0225-web-fetch-grades-redirect-hops.md) (redirect grading, #808)

`web_fetch { url, format?: markdown|text|raw, max_bytes?, offset? }`
(`skutter::host::web_fetch`, #968; the fetch mechanism is
`entanglement-provider`'s) fetches one
http(s) URL. HTML becomes Markdown (`htmd`; script/style/head/svg dropped),
`text` also strips link/image targets, `raw` is verbatim. Output is paged at
the 32 KiB host-tool cap with an `offset=` pointer. A non-text body is never
inlined: `[binary omitted: mime, size, url]`. Registered at startup and on
the advertised surface — it sets `Tool::advertised` ([ADR-0226](../../adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md): with `describe` gone every model-facing host
tool must be).

**Grading.** It declares `Capability::Exec`: outbound network to a
model-chosen URL is graded like `curl`, not like a host `read`. The shipped
modes give `build` → allow and `research`/`plan`/`auto` → prompt. The
permission argument is the **normalized** URL (`web_fetch::normalize_url`:
WHATWG-parsed with the host's trailing dot stripped), the same string the
fetcher requests. So `modes: research: allow:
["web_fetch(https://docs.rs/*)"]` widens it for one site, and a deny cannot be
dodged with `HTTPS://`, a trailing dot, or `:443`. Write rules as a literal
`scheme://host/` prefix: rule globs let `*` match `/`, so a host wildcard
(`https://*.example.com/*`) is unsafe.

**Redirect hops are graded like the initial URL**
([ADR-0225](../../adr/archive/0225-web-fetch-grades-redirect-hops.md), #808). The
executor scopes the call's own grading context around every graded dispatch.
It is a tokio task-local, `tool_runner::call_grader`, and holds the same
resolver (which clamps to the config ceiling), ancestor chain and grants as
`dispatch`, sharing
one `grade::grade_call`. `web_fetch` grades each normalized hop through it
before following the hop (`WebFetcher::fetch_checked`):

- `Allow` follows the hop.
- `Deny` stops the fetch with an error naming the mode.
- `Ask` stops the fetch with a hint to call `web_fetch` on the target
  directly, which goes through ordinary approval. Nothing parks mid-fetch.

Per redirect the order is redirect limit → SSRF guard → grading: a sixth
redirect fails before its target is guarded or graded, and a target the
guard refuses gets the SSRF error, never a grading one
([ADR-0268](../../adr/0268-http-gate-hop-check-and-body-cap.md)).

`tool_runner::grade_in_scope` is the public seam for any tool that reaches
targets beyond its own argument. Outside an executor no grader is in scope,
and hops are followed under the SSRF guard alone.

**Hostile HTML.** `htmd` recurses without a depth limit, and html5ever's
tree builder is quadratic in nesting depth. The conversion is guarded in
layers:

- **Tokenizer pre-scan.** html5ever's linear spec tokenizer runs first and
  builds no tree. An open-element stack estimates the nesting and collects
  the page text. A quoted `>` can't fool it. Inside `<svg>`/`<math>` it
  never switches to raw text, just as the tree builder doesn't. The scan is
  amortized O(1) per tag. A page above 256 levels, or with more than 50,000
  start tags, is answered with that text and is never parsed into a tree.
- **Real-tree check.** Otherwise the rcdom tree is built and its real depth
  is measured with an iterative walk. Above the limit, its text is extracted
  iteratively instead of handing the tree to `htmd`.
- **Isolation and limits.** Everything runs on its own 64 MiB-stack thread,
  never on a tokio worker. At most 2 conversions run at once, and each holds
  its slot until its thread really exits, even after a timeout. Waiting for
  a slot and converting share one 5 s budget. When that budget runs out, the
  tool falls back to the tokenizer text.

The code is in `host/web_fetch/html.rs`.

**SSRF policy** (`entanglement_provider::web_fetch`, re-exported as
`entanglement_core::web_fetch`):

- Only `http`/`https`. URLs with userinfo credentials are refused.
- Blocked: unspecified, `0/8`, loopback, RFC 1918, CGNAT `100.64/10`,
  link-local `169.254/16` (cloud metadata), `192.0.0/24`, documentation and
  benchmarking ranges, multicast, broadcast, `240/4`, `::`, `::1`, ULA
  `fc00::/7`, `fe80::/10`, `fec0::/10`, `2001:db8::/32` and Teredo. An
  IPv6 address that embeds an IPv4 one is judged by that IPv4 address. That
  covers IPv4-mapped, IPv4-translated (`::ffff:0:0:0/96`), IPv4-compatible,
  NAT64 (`64:ff9b::/96`), NAT64 local-use (`64:ff9b:1::/48`, where both the
  `/48` and `/96` embeddings are checked) and 6to4.
- An IP-literal host is checked after WHATWG parsing, so `2130706433`,
  `0x7f.1` and `[::ffff:127.0.0.1]` are all caught. `localhost` and
  `*.localhost` are refused by name.
- The client's own DNS resolver refuses the whole answer if any address is
  blocked. The addresses it vets are exactly the addresses the connector
  dials, so DNS rebinding has no second lookup to exploit.
- Redirects are followed manually, at most 5, and every hop is validated
  again.
- No proxy is ever used, and proxy environment variables are ignored: a
  proxy would resolve the name itself and bypass the guard.
- Timeouts are 10 s to connect, 30 s per request and 60 s for the whole
  chain. The byte cap defaults to 2 MiB and is clamped to 10 MiB.
- The client is built from `client_builder()` (shared TLS) but is not the
  pooled `HttpClient`, because the resolver is a client-wide setting. The
  endpoint pool would also create a persisted state entry for every site
  fetched.
- Tests reach `127.0.0.1` fixtures through a `#[cfg(test)]`-only guard
  field. No production build has a bypass.

### Undo / rewind — per-write file backups — [ADR-0212](../../adr/archive/0212-undo-rewind-via-per-write-file-backups.md) (#731)

`write`, `edit` and `apply_patch` — and therefore the script `fs::write`/`host::edit`
bindings, which run those same registry tools — back up what they replace
when built `with_backups(FileBackups)` (`skutter::host::host_tools_with` +
`HostToolOptions::backups`; `skutter` always wires it). The backups are
`skutter`'s (`skutter::file_backup`, #932); the library only puts each
dispatched call's `ToolExec` seq in scope (`exec_scope`), which a change
reads to name its log record. Only a session's run (`run_for_session`) is
recorded; a bare `run` is not.

- **Storage** (`skutter/src/file_backup.rs`): one directory per
  conversation (#1106, [ADR-0277](../../adr/0277-skutter-conversation-store.md)) — `SessionStore::backups_dir` =
  `<store>/conv/<conv_id>/backups/` — holding a content-addressed
  `blobs/<sha256>` (write-then-rename, deduped per conversation) and an
  append-only `manifest.jsonl`: one `change` line per mutation
  `{id, ts, session, request_id, exec_seq?, path (absolute, resolved),
  display, before: absent | stored{hash,size} | skipped{reason}, after:
  sha256 | null, mode?, ancestry?, adopted?}` plus `reverted{ids, attempted}` markers; the id
  counter and blob set are cached per conversation, so a write never
  re-reads the manifest. Every session of a conversation — sub-agents,
  compaction successors and a child moved under one
  ([ADR-0234](../../adr/archive/0234-live-sub-agents-survive-compaction.md)) —
  backs up into it: the store's locator names the conversation, and before a
  session's start reaches the disk its live ancestors' (Holly's ancestry
  probe) or its folded `SessionStarted` link's (a successor's predecessor)
  does (`FileBackups::track_roots`, which also folds `Status` for the busy
  check below). Backups live and die with the conversation directory:
  `SessionStore::delete` and `prune` remove them with it.
- **Reading** (`file_backup/load.rs`, #1109): a revert, an undo and the
  `/rewind` picker read the conversation's index (journal + catch-up), the
  target's own session file and the files of the sessions that wrote its
  candidate changes — never the whole conversation. The logs are parsed
  before the manifest lock (the manifest peeked unlocked for the writers)
  and the manifest is read under it.
- **Which changes are the target's**: each change records `ancestry`, the
  writing session and its live ancestors. The host tools take it with the
  change's `ts` through `FileBackups::stamp` *before* they write, and
  `record_stamped` stores both. It is read from Holly's session directory
  through `file_backup::holly_ancestry`, which `track_roots` installs. The
  supervisor re-parents a moved sub-agent there before it broadcasts
  `ParentChanged`, so a race can only make a post-move write look pre-move
  (a missed change, never a foreign one). A revert of session `T` takes the
  changes whose `ancestry` names `T`; a sub-agent target takes its own
  sub-tree's. A change with no `ancestry` (an older manifest, no engine
  wired, or a session already gone from the directory, such as a closed
  child's background script) uses the pre-#870 rule: its session is in
  `T`'s tree now, by each session's latest parent edge in the index
  (`file_backup/lineage.rs`; compacted-away predecessors are not in it).
  The busy check uses that same set and also every selected change's
  writer. Changes keep the manifest's record order.
- **Caps**: a prior version over `max_file_bytes` (default 8 MiB), or past a
  conversation's `max_conversation_bytes` stored budget (default 256 MiB;
  `max_root_bytes` before #1109, now an unknown-field error), is recorded as
  `skipped` (the change is still listed, so a revert names it as "can't
  restore … no backup (…)"). A backup failure is logged, never a tool error —
  the edit already happened.
- **Configuration** (#787): `config.yml` `undo: {enabled, max_file_bytes,
  max_conversation_bytes}` deserializes straight into `skutter`'s own
  `file_backup::BackupLimits`, whose serde form owns the size grammar
  (`file_backup/size.rs`: bytes or `B`/`KB`/`MB`/`GB`/`KiB`/`MiB`/`GiB`,
  1 byte – 64 GiB, `0` rejected in favor of `enabled: false`); `skutter`'s
  `boot.rs` builds `FileBackups::with_backup_limits`
  from it, and the definitions watcher re-applies it on every config change
  via `FileBackups::set_limits` (a config that no longer parses keeps the
  previous limits). Limits are read per record, so a change applies to the
  next write; nothing already recorded is re-evaluated. `enabled: false`
  stops recording (no manifest line at all — a later revert treats such a
  file as "changed since"), while backups taken before stay restorable; a
  revert that finds nothing left to restore while disabled fails with
  "undo disabled" instead of an empty report. `skutter inspect config` shows
  the effective block and its winning layer.
- **Turns**: the executor runs each permission-graded/`script` call task under
  `exec_scope::with_exec_seq(ToolExec.seq)` — a task-local the backups
  read, so the executor never names them (#930) — so a change records the exact
  `(session, seq)` of its call. The call is found as that `ToolExec` in the
  writer's own session file, and the change's turn in target `T` is the
  number of `T`'s `Prompt`s with a lower conversation sequence `c` than the
  call. Request ids are never the key
  (Gemini's `name#ordinal` repeats every turn). Without a seq (a tool run
  outside the executor's call task): the latest `(session, request_id)`
  call logged no later than the change (`<id>:script:<tool>` → outer call),
  then the wall clock against `T`'s prompts' timestamps. A background script's call after it switched to its
  session's compaction successor runs with the launch seq masked and its
  change marked `adopted` (`exec_scope::without_exec_seq`): the launch's
  seq and request id belong to the predecessor's log, so it is placed by
  timestamp alone
  ([ADR-0243](../../adr/archive/0243-running-script-reads-mode-and-overlay-epochs.md)).
  A call logged before the writer joined `T`'s tree (the latest edge on its
  chain up to `T`: a background script launched before a compaction moved
  its session) cannot date a later write, so that change also goes by the
  wall clock. A change recorded inside the target's tree is in turn 1 at
  least: a successor's seed prompt is logged only after its start and the
  moves.
- **Revert** (`FileBackups::revert`, behind core's `EngineConfig::file_reverter`
  seam — see [protocol](../protocol.md) `RevertFiles`/`FilesReverted`): refused
  with an `Error` while any session of the sub-tree is mid-turn or running
  detached work (`file_backup::detached_work_probe` over the job and script
  registries, wired in `boot.rs`) — moved sub-agents included. Otherwise
  every unreverted change of the session and its sub-tree after the target
  turn is grouped per file;
  the file goes back to the *first* change's `before` (rewritten through a
  synced, randomly named temp file created `create_new` + `O_NOFOLLOW` — no
  planted symlink is ever written through — then rename + directory fsync,
  keeping its mode; a file whose directory was since swapped for a symlink
  is refused as "its directory moved"; or deleted when the agent
  created it; recreated when the agent deleted it) **only if** it still
  hashes to the *last* change's `after` — or counts as restored if it is
  already at `before`. A user edit or a `bash` change is reported as skipped,
  left untouched, and marked `attempted` (still revertable, but undo steps
  past it); a change with no backup is reported once and marked `reverted`.
  A failed marker append is only logged. Out-of-root writes (an approved
  escape-root ask) are covered the same way — the manifest holds the
  resolved absolute path.
- **Not covered**: anything `bash` or a script's `host::bash`/`process::Command`
  does to the filesystem, plan files written by `propose_plan`, and
  `!bash` passthrough commands. Every report and the model's note say so.

---

Previous: [§8 — Host tools: output, wiring, orchestration & `poll`](host-tools-contracts.md) · Next: [§8 — One advertised surface, error taxonomy & removed sources](one-surface.md)
