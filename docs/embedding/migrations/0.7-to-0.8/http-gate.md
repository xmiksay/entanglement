# Migration notes — 0.7 → 0.8: `http()` hop check and body cap (#1000)

> Part of the [0.7 → 0.8 migration notes](../0.7-to-0.8.md) of the [embedding guide](../../../embedding.md).

## `HttpGate` hop check and body cap (#1000)

Additive — no existing signature changes; a gate built as before behaves as
before (256 KiB body cap, no extra check).

- **New API (`entanglement_runtime::http_gate`):**
  `HttpGate::with_hop_check(self, impl Fn(&HttpHop<'_>) -> Result<(), String>
  + Send + Sync + 'static) -> Self`, `HttpGate::with_max_bytes(self, usize)
  -> Self`, `HttpGate::max_bytes(&self) -> usize`,
  `HttpGate::longest_result(&self) -> usize` (the cap plus room for the cut
  note and a failed call's error wrapping), the `#[non_exhaustive]`
  (`Clone`, `Debug`) `HttpHop<'a> { method, url, index,
  session }` with `HttpHop::new(method, url, index, session)` (to unit-test
  a closure) and `DEFAULT_HTTP_MAX_BYTES` (256 KiB).
- **Changed behaviour (runtime):** a `rhai` run that can call `http()` sets
  its engine's string cap to the gate's `longest_result()`, never below
  256 KiB — with any `http` tool registered, 256 KiB plus room for the cut
  note by default — so a body under the cap reaches the script and a cut
  body's note always fits.
- **New API (`entanglement_provider::web_fetch`, re-exported by core):**
  `validate_target(raw) -> Result<String>` — the SSRF guard's URL check,
  returning the normalized URL.
- **Changed behaviour (provider):** `WebFetcher::request` now runs the SSRF
  guard's URL check on a redirect target *before* calling `check_hop`, so a
  `check_hop` never sees a target the guard refuses (before, the guard ran
  right after it; the request was refused either way). A redirect past the
  fifth now fails before the guard or `check_hop` sees its target.
- **The `web_fetch` tool (`fetch_checked`) rides the same reorder:** a
  redirect to a private address now gets the SSRF error instead of a
  grading/approval error, and a 6th redirect is no longer graded.
- **Instead of** registering your own `http` tool on `WebFetcher::request`
  just to add a host policy or a larger cap, set `with_hop_check` /
  `with_max_bytes`; replacing the tool stays the route for an async policy —
  see [embedding §4](../../tool-execution.md#tightening-http--hop-check-and-body-cap).

Why: [ADR-0268](../../../adr/0268-http-gate-hop-check-and-body-cap.md).
