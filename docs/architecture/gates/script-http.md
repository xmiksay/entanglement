# Gates & host tools §8 — Script `http` module & credentials

> Part of the [gates & host tools module](../gates-and-host-tools.md) of the [architecture overview](../../architecture.md). Continues [§8 — Script surface](script-surface.md).

### The `http` module — [ADR-0227](../../adr/archive/0227-one-binding-path-namespaces-http-skill-libraries.md) §4, [ADR-0268](../../adr/0268-http-gate-hop-check-and-body-cap.md), [ADR-0269](../../adr/0269-rune-script-engine.md)

A script reaches the network only through the runtime's `http` module
(`script::http_module`), the `rune-modules` `http` shape over the
registered, never-advertised `http` tool (`http_tool`, beside its
`http_gate`; its own capability `Exec`, but each call is graded by method —
below):

```rune
let page = http::get("https://api.github.com/repos/o/r").await?.json().await?;
let reply = http::Client::new()
    .post("https://api.example.com/items")
    .header("X-Trace", "1")
    .json(#{name: "x"})
    .send()
    .await?;
reply.text().await?
```

`http::get(url)`, `http::Client::new()` with `.get/.post/.put/.patch/
.delete/.head(url)`, the request builder's `.header(k, v)`,
`.body_bytes(bytes)` (UTF-8 only), `.body(text)`, `.json(value)` (sets
`Content-Type: application/json` unless the script set one) and
`.send().await` → `Response` with async `.text()`/`.json()`. Every
deviation from `rune-modules` is in the
[script surface's deviation table](script-surface.md#deviations-from-the-rune-modules-io-apis);
the module exists only when the `http` tool is registered
(`ToolExecutorBuilder::http_gate`).

Each `send` is one `http` tool call: permission argument
`"{METHOD} {url}"` (normalized as sent) — `http(GET https://api.github.com/*)`
allows reads only, `http(* https://api.github.com/*)` every method. A
mode's class rules see each call by its method (`HttpTool::call_grading`):
`GET`/`HEAD` with the direct `web_fetch` tool's capabilities
(`http_tool::FETCH_CAPABILITIES`, `exec` — `skutter`'s `WebFetchTool`
declares the same constant), every other method as a **write**
([ADR-0273](../../adr/0273-read-graded-script-launch-and-model-only-repeat.md),
amending ADR-0269 §12, which graded a `GET` as a read). Whatever a mode
does to `web_fetch` it does to a script's `GET`: `build` and `auto` allow
both, `research`/`plan` ask for both (a fetch is egress — a `GET`'s URL,
query string included, and headers can carry data out — so no read-only
mode lets one out with no card); a `read` allow no longer covers it, and
a `POST` needs a `write` allow. A `GET`/`HEAD` takes **no body**, as
`web_fetch` sends none: one set on the builder makes `send()` an `Err`
with code `invalid`, and the `http` tool itself refuses such an input. An
embedder's test run (read-only, #1042) refuses every `http` call. The builder keeps
its url, headers and body as script values (under the run's memory limit)
and copies them into the tool input only at `send()`. The
`with_hop_check` and `with_max_bytes` semantics (ADR-0268) are unchanged. It rides
`web_fetch`'s SSRF-guarded client (`WebFetcher::request`); every redirect
hop is graded as a fresh `http` call (ADR-0225's `check_hop`), `Ask` stops
it. The body is cut at `HttpGate::max_bytes` (default
`DEFAULT_HTTP_MAX_BYTES`, 256 KiB, at most 10 MiB). That cap is the `http`
tool's alone: no script string cap follows it, and a larger body is bounded
by the run's memory limit like any other value
([ADR-0269](../../adr/0269-rune-script-engine.md) §9 — supersedes
ADR-0268 §5; `HttpGate::longest_result` is removed). A non-2xx status is an
`Err` from `send`. The embedder's optional `HttpGate::with_hop_check`
([ADR-0268](../../adr/0268-http-gate-hop-check-and-body-cap.md)) always
comes last — redirects: SSRF URL check → grading → embedder check; hop 0:
grading (by the dispatcher) → SSRF URL check → embedder check — so it only
ever sees a hop the other two passed and can refuse but never allow; its
refusal is a plain `Err` naming the embedder's policy, never a card
([embedding §4](../../embedding/tool-execution.md#tightening-http--hop-check-and-body-cap)).

### Hidden credentials — `config.yml` `http_auth:`

The plain `http_auth::HttpAuth` the embedder hands `http_gate::HttpGate`;
`skutter` reads it from `config.yml` (`skutter::config::http_auth`): host →
`headers:`/`cookies:`, values held as `SecretString` (#997, `Debug` shows
names only), with `${VAR}` resolved at send time through the secret lookup
the embedder hands `HttpGate::new` — the library never reads the process env
for it (#976); `skutter`'s lookup is the process env, where the managed
`.env` lands at startup. **User layer only** — a project layer's is dropped
before the merge with a warning. Matched on host only (exact or
dot-boundary suffix, longest key wins), injected per hop over https to the
original host only — a redirect elsewhere goes bare — each injected value
marked sensitive (never HPACK-indexed or `Debug`-printed). A
script-supplied `Authorization`/`Cookie`/`Proxy-Authorization`/`Host`/
`X-Forwarded-Host` header or URL userinfo is refused; response headers
never reach the script; error text is scrubbed of every expanded `${VAR}`,
cookie value and whole header value (a token echoed in a successful body is
out of reach — accepted). Every referenced `${VAR}` is scrubbed from every
child's environment (`secret_env`, hidden when the gate is built: `bash`,
MCP stdio, hooks, status line, editor/clipboard/browser), since `skutter`'s
managed `.env` exports it into this process. The managed `.env` file and the
parent's `/proc/<pid>/environ` remain readable by the exec tools — an
accepted risk shared with provider keys, tracked in #832.

A credentialed call **forces one approval per host per session** regardless
of the mode grade (card: `authenticated for <host>`; approving it also earns
the script cache entry and any wider grant); in an unattended mode it is
refused unless an explicit, argument-scoped `http(...)` rule allows it
(`mode::rules::scoped_grade`), provenance tracked per mode: a rule only a
project layer declares grades but never unlocks (load warning); the same
rule in the user config does. `ToolExecutorBuilder::http_gate` registers
the `http` tool over the same gate the seam checks — one source. `http_auth`
is read at startup only (not live-reloaded); a key with a scheme, port, path
or wildcard warns at load. `web_fetch` never injects.

---

Previous: [§8 — Script libraries](script-libraries.md) · Next: [§8 — Script launch, trust & background runs](script-launch.md)
