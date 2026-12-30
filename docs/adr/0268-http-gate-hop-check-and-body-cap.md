# 0268. `HttpGate` takes an embedder hop check and a body cap
- Status: Proposed — Amended by ADR-0269
- Date: 2026-12-29

Amends [ADR-0260](0260-native-sandboxed-rhai-scripting.md) §4 (`http()`
with user-layer-only `http_auth` credentials) and the redirect order of
[ADR-0263](0263-skutter-host-tools-containment-hooks-undo.md) §6 (`web_fetch`
grades every redirect hop), first set by the archived
[ADR-0225](archive/0225-web-fetch-grades-redirect-hops.md).

## Context

The script `http()` binding runs over `HttpGate`, which covers credentials
and the once-per-host approval only. An embedder with its own outbound
policy (an allowlist of hosts, at most 5 redirects, a 5 MiB body) had no way
to add a per-hop check — `check_hop` is private — and the body cap was a
fixed 256 KiB, the script engine's string cap. The one route was to replace
the `http` tool with its own on `WebFetcher::request`, and with it the
credential injection, scrubbing and approval the gate gives `HttpTool`
(#1000).

Inside `WebFetcher::request` a redirect target was graded (`check_hop`)
before the SSRF guard's URL check ran on it, and the redirect limit was
checked only after a sixth target had been graded.

## Decision

1. **A public, tighten-only seam.** `HttpGate::with_hop_check(impl
   Fn(&HttpHop<'_>) -> Result<(), String> + Send + Sync + 'static)` sets a
   synchronous per-hop check. `HttpHop` (`#[non_exhaustive]`, built with
   `HttpHop::new` so an embedder can unit-test its closure) carries the
   hop's `method`, normalized `url`, `index` (0 = the script's request,
   `n` = the n-th redirect) and the calling `session` when there is one.
2. **The embedder check always comes last.** Redirects: SSRF URL check →
   grading → embedder check. Hop 0: grading (by the dispatcher, before the
   tool runs) → SSRF URL check (`web_fetch::validate_target`, returning the
   normalized URL) → embedder check. A redirect hop is guarded by the
   provider, graded as a fresh `http` call, then checked. The embedder
   check only ever sees a hop the other two passed, so it can refuse but
   never allow. Its `Err(reason)` is a plain tool error naming the
   embedder's http policy — the script can `catch` it; it is never a card.
3. **The vetted URL is the one used.** Credentials lookup, the origin
   host for redirect credentials and the request sent all key on the
   normalized URL `validate_target` returned, not the raw script argument.
4. **`with_max_bytes` clamps, never rejects.** The cap is clamped to
   `1..=web_fetch::HARD_MAX_BYTES` (10 MiB); `max_bytes()` reads the
   effective value. `DEFAULT_HTTP_MAX_BYTES` (256 KiB) is the script
   string cap, one constant. Every body-derived string the tool returns — a cut body
   with its note, a non-2xx error (cut to fit and marked `[error cut]`,
   its body scrubbed of `http_auth` secrets before any cut, so a cut never
   leaves a secret's prefix) — stays within cap + 64 bytes of note room;
   `longest_result()` adds the dispatch path's wrapping of a failed call
   (the ``tool `http` failed:`` prefix and the loop breaker's note), so
   the string a script catches fits too. Refusal messages (embedder,
   grading, provider) repeat the hop URL and reason uncut and are not
   bounded by this cap.
5. **The run's string cap follows the gate.** A `rhai` run whose `http`
   tool is registered sets its engine's string cap to
   `max(256 KiB, longest_result())`, so a body under a larger cap reaches
   the script. The cap is per run and per value, and applies to every
   string that run builds, not only `http()` results.
6. **The provider guards and counts before `check_hop`.**
   `WebFetcher::request` refuses a redirect past the fifth, then runs the
   SSRF URL check on the target, and only then calls `check_hop`. This
   applies to every caller, the `web_fetch` tool (`fetch_checked`)
   included: a redirect to a private address now gets the SSRF error
   instead of a grading or approval error, and a sixth redirect is never
   graded. The request was refused either way before.

## Consequences

- An embedder adds a host policy and a larger cap with two setters and
  keeps the gate's credentials, scrubbing and approval.
- **Accepted trade-off: hop 0 can be refused after an approval.** The
  dispatcher grades the call before the tool runs, so in a mode that asks
  a user may approve a card for a request the embedder check then refuses.
  For a credentialed host the gate's once-per-host approval is recorded on
  that approval but stays inert: every later call to the host still meets
  the check. An embedder mirrors its policy in the session's rules (an
  `http(...)` deny) when users should never see such a card. Moving the
  check before grading was rejected: it would show the embedder's policy a
  hop the session's own rules deny, and split the order between hop 0 and
  redirects.
- A larger cap raises the memory a script may hold per string, in every
  string it builds, not only in `http()` results.
- The end-to-end redirect path through the runtime has no loopback test
  (the SSRF guard's loopback switch is provider-`cfg(test)`-only, by
  design); it is covered by the provider's redirect-order tests plus the
  runtime's unit tests of the seam (`redirect_hop`, `embedder_check`).
- New public API and the provider reorder are listed in the 0.7→0.8
  migration notes.

## Alternatives considered

- **Replace the `http` tool** (register a tool named `http` on
  `WebFetcher::request`). Kept as the route for a policy that needs more
  than a sync yes/no per hop — async lookups, its own DNS pinning,
  response headers — but rejected as the only route: the embedder then
  re-implements credential injection, scrubbing and the per-host approval,
  and its engine's string cap stays the default gate's, 256 KiB plus room
  for the cut note.
- **An async hop check.** Rejected for now: the check runs inline on the
  request path, and a sync closure over an `Arc` covers the allowlist case
  that motivated it; the replace-the-tool route stays for async policy.
- **Reject an out-of-range `max_bytes`.** Rejected: a builder setter that
  can fail forces a `Result` on every caller for a value whose safe meaning
  (the nearest bound) is unambiguous.
