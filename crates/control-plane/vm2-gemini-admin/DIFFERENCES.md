# vm2-gemini-admin: deliberate differences from Node (G4)

Everything not listed here is field-equal to Node and covered by the golden samples in
`tests/golden/` (recorded by `tests/golden/gen/record_panel.mjs`, which runs the real
`createGeminiPanelHandler` of this worktree against a scripted fake host). Each entry: Node
location, Node behaviour, Rust behaviour, why.

## Structure

1. **No HTTP plumbing.** routes.mjs handlers write to `res`; here a handler returns a
   `PanelAnswer` (status, body, the headers the handler sets: `Cache-Control`, `ETag`,
   `X-Snapshot-Cache`). CORS / security headers and JSON serialization are the panel package's
   (they are outside `createGeminiPanelHandler` in Node too). The request body arrives buffered;
   `readBody(req, limit)` limits are applied per route exactly as Node does (413 over the limit,
   `{}` for an empty body, 400 for bad JSON).
2. **Per-environment write serialization** (`environmentMutations`, routes.mjs:3946-3977): Node
   chains promises per environment id; Rust uses one FIFO `tokio::sync::Mutex` per id, removed
   when nobody waits. Same order, same set of serialized routes.
3. **Unported endpoints answer `None`** (the panel answers 501) while the port is in progress;
   the final 404 (`not_found`) is kept for paths this handler does not own.

## Not ported (with reason)

4. **AFO Gemini mock panel** (`afoConfig().gemini_mock === true` → `createGeminiMockPanelHandler`,
   routes.mjs:3987-3992, afo/gemini-mock.mjs). Demo/dev mode only; not wired.

## Edge cases not reproduced

5. `readBody` parses with `JSON.parse`; Rust with serde_json (lone-surrogate escapes and numbers
   beyond f64 range are rejected / parsed differently). The 400 message text differs (the panel
   catch block only keeps the status: `invalid_json`).
6. `String#slice` on UTF-16 units: a cut through a surrogate pair keeps a lone surrogate in
   Node (serialized as `\udXXX`); Rust drops the half (`jsv::slice16`). Only `text()` limits on
   host strings reach this.
7. `Date.parse`: Rust parses the ECMAScript date-time format (date-only = UTC) and V8's
   `YYYY-MM-DD HH:mm[:ss]` space form; a date-time without offset is taken as UTC (Node: local
   time; the gateway runs with TZ=UTC and golden samples are recorded with TZ=UTC). V8's legacy
   free-form parser (`"Dec 10 2026"`) is not reproduced; host timestamps are ISO.
8. JS `/i` regexes without `u` fold ASCII only; Rust regexes for them are written with explicit
   `[aA]` classes so `ſ`/`K` (Unicode folds) do not match either. `\s` uses the JS whitespace set.

## Collaborators from other packages (ports with Node-absent defaults, see src/collab.rs)

9. Model catalog / policy projection (`collapseEnvModelList`, G2), `summarizeGeminiQuota` (G3),
   `sanitizeComputerProfileForApi` (identity) are ports. The golden replay feeds them from
   oracles the recorder computes with the same Node functions on the same inputs, so the
   environment view around them is compared field by field; their own equivalence belongs to
   their packages. Until integration wires them, `UnportedCatalog` passes model ids through and
   reports quota `unknown`, `UnportedProfiles` drops `computer_profile` — **must be replaced
   before the panel goes live**.
10. `syncEnvsForRead` / `syncGeminiSlotAndLifecycle` (slot registry + lifecycle tracker) are a
    port (`SlotSync`, default no-op = Node with neither wired).

## Background tasks (src/background.rs, src/usage_probe.rs)

11. **Timers are vm2-jobs loops, not `setInterval`/`setTimeout`.** Subscription maintenance
    (15 s) and the account check (60 s) are plain leader-only jobs. Node runs
    `maintainGeminiSub()` once right at activation: integration triggers
    `background::ACTIVATION_JOBS` from its activation hook (`JobRunner::trigger`). Node's
    `checkGemini` has no activation run (first after 60 s): `initial_delay = 60 s`. Prewarm
    (`warmGemini` at activation and every 30 s + `runStartupGeminiWarm` retries after 5/10/20 s
    while the host lists no environment) and the usage-probe timer (`start({ immediate: false })`,
    re-armed after each run and on routing changes) are 1 s leader-only drivers that keep the
    same timeline per leadership term; a gap of more than 3 s between ticks counts as a new term.
    Tested: `tests/golden_background.rs::jobs_follow_node_cadence_and_leadership`.
12. **Usage-probe reconfigure.** Node re-arms the probe timer when routing.json changes
    (`routing-runtime.mjs` → `reconfigure()`); the 1 s driver notices an interval change on its
    next tick and re-arms from then (same effect, ≤1 s later).
13. **Per-probe timeout.** Node races the probe against a `setTimeout` and aborts the signal; Rust
    uses `tokio::time::timeout` and drops the future (the host call is cancelled with it). The
    outcome (`gemini_usage_probe_timeout`, backoff) is the same.
14. **Account check token-refresh stagger** (250 ms between proactive token refreshes) is kept;
    golden replays run with 0 like the recorder.
15. **Startup warm vs. scheduler cache.** `syncGeminiEnvsToScheduler` calls
    `slotRegistry.backfillSlots` / `lifecycleTracker.backfillExistingSlots` /
    `schedulerRuntime.invalidateGeminiEnvsCache` / `pushTelemetryNow`; Rust routes them through
    the `SlotSync` / `SchedulerView` ports (`sync_for_read`, `sync_config_now`).

## Terminal (src/terminal.rs, src/terminal_ws.rs)

16. **Tickets.** Node keeps the terminal's own ticket map inside the bridge; on the panel the
    ticket is minted into and burned by vm2-panel's shared `TicketStore` (kind `GeminiTerminal`,
    same 30 s TTL, 64 outstanding, single use) via `PanelTerminalTickets`, and the bridge keeps
    only the capacity checks (`check_ticket` before minting, `claim_session` at upgrade). Bridge
    tickets (`issue_ticket` / `admit`) remain for a standalone transport and the golden replay.
    A bad ticket is the panel's 401 (`ws_ticket_rejected`), a full house 429, as in Node.
17. **Message ordering.** Node's `ws` delivers browser frames between host round trips; Rust
    drains frames already received before building the next `terminal-io` request, and selects on
    socket / heartbeat / host reply otherwise. A disconnect waits for an in-flight
    `terminal-start` / `terminal-io` to settle before `terminal-stop` (Node: same, via the
    `finally` after the awaited call).
18. **`ws.terminate()`** (missed pong): Rust drops the socket without a close frame.
29. **Login terminal (`login: true`) — same as Node.** `POST /:id/terminal-ticket` reads
    `{ login }` (4 KiB, empty or bad body = `false`); `resolveTarget(id, { login })` lets any OAuth
    environment open a login terminal (checks `oauth_runtime_issue`), adds `proxy_sha256` and the
    bound `request_ip_address`; the ticket metadata (`PanelTerminalTickets` /
    `StateTerminalTickets` / bridge tickets) carries `{ login: true }` to `run_session`, which sends
    `login: true` to `terminal-start`. A `terminal-io` reply with `login_complete: true` forwards the
    last valid output frame, runs the login hook, then sends `{"t":"login","ok":true,
    "environment":...}` and closes 1000. Authorization-stage codes keep the host stage message.
30. **Login hook = onboarding, not release (deliberate, Rust only).** Node's `setOnLoginComplete`
    releases the environment to scheduling right away. Here it starts the post-login onboarding
    (src/onboarding.rs) and the environment stays unschedulable until `init` → `probe_models` →
    `smoke_chat` passed; only then are the auto-stop / `unschedulable` / slot / catalog / scheduler
    syncs of the Node hook run (`sync_config_now("gemini_onboarding_complete")`).

## Post-login onboarding (src/onboarding.rs; Rust-only, no Node counterpart)

31. **State lives on the host** (`onboarding` in environments.json, no secrets; `attempt` binds a
    step result to the authorization it started under and is never exposed). The host raises the
    gate at `terminal-start(login)`, completes `token_exchange` at `commit_login_terminal` (no more
    silent `_schedule_provision_locked`), runs one step per `onboarding-step` call outside its global
    lock, and turns a `running` onboarding into `gemini_onboarding_interrupted` on restart. An
    environment without `onboarding` (authorized before this) is never gated.
32. **Gate.** `vm2_schedcfg::gemini_envs::onboarding_gate` makes a gated environment
    `healthy: false` with `onboarding_in_progress` / `onboarding_failed` (scheduler snapshot and
    telemetry); the panel view sets `schedulable: false`, adds the reason to
    `unavailable_reasons`, and exposes the sanitized `onboarding` + `onboarding_gate`.
33. **Smoke turn bypasses the gate by construction.** `smoke_chat` runs on the host against the
    environment's own native session (bound proxy, digest-checked), not through the gateway
    loopback, so it does not depend on the scheduler admitting the gated node.
34. **Routes.** `GET /:id/onboarding` (view + sanitized onboarding) and
    `POST /:id/onboarding/retry` `{ from_failed = true }` (409 `gemini_oauth_required` without a
    usable credential, 409 `gemini_operation_busy` while a driver runs). Read-only `get`,
    `onboarding-get` and the final Worker admission check `infer-admit` use only the environment
    id. Login `terminal-start`, `onboarding-reset` and `onboarding-step` require `proxy_id`,
    `proxy_url` and `proxy_sha256` of the bound proxy. The host checks the digest in constant
    time and rejects missing or mismatched values. A public `run_id` derived from the private
    attempt lets clients discard stale progress after login or reset.

## Identity and geo (ports)

19. `syncUnifiedIdentityNetwork` / `createUnifiedComputerIdentity` / `readComputerProfile` and
    `canBuildNativeIdentity` / `shouldRequireNativeIdentity` (identity/unified-identity.mjs,
    S2) are the `IdentityPort`; `pool.detectGeo` (S5) is `GeoDetect`. The golden replay checks
    the arguments the route passes to the identity sync and uses the recorded real result.
    Without an identity port the routes behave like Node with a mock host (no native identity).
    **G6:** the production port is `slot_identity::SlotComputerIdentity` with
    `.with_computer(KinComputer::from_env(env, repo_root), env)` (= `computerBin()`): it builds
    the native identity (`createUnifiedComputerIdentity` over kin-computer) and runs
    `syncUnifiedIdentityNetwork` itself; `can_build` / `must_build` follow routes.mjs:3599-3617
    for the production handler (real host, `requireComputerProfile: null`). Equal to Node in
    `tests/golden_native.rs` (`panel_native.json`, 9 scenarios / 22 steps: answers, host calls
    with `computer_profile` / `system_files`, kin-computer argv, RNG draws, every file under
    the computers dir). `computer: None` keeps the mock-host behaviour above.
28. **G6 fix: `telemetryMode` of the proxy / refresh backfill.** `PUT /:id/proxy` and
    `POST /:id/refresh` now pass `telemetryMode: telemetryModeOf(pref.telemetry_enabled)` to the
    backfilled native identity like Node (routes.mjs:6227, :6775); it was dropped (unreachable
    before G6, the backfill needs a buildable identity).

## Create / import

20. AFO backend mode (`afoBackendModeStore`: `allow_platform_proxy_fallback`,
    `allow_external_owner_ids`, `afo` supplier source) is not wired (see 4): automatic proxy
    allocation happens only with `auto_allocate_proxy: true`, owner ids are checked against
    `PanelUsers` when wired, the supplier default source is `manual`.
21. Import's slot migration (`slotRegistry.migrateGeminiSlot` + `lifecycleTracker.onGeminiMigrated`)
    goes through `SlotSync::lifecycle_event` (`fn: migrateGeminiSlot`); the slot code/seq the
    registry assigns there is the slot package's (S2) to write back into the prefs.

## Test chat

22. The loopback HTTP call is the `LoopbackPost` port (Node: `fetchImpl` or `http.request` on
    the gateway's own address); model resolution and the request payload
    (`resolveUpstreamModel`, model policy, `buildGeminiLoopbackPayload` / `buildThinkingConfig`)
    are the `TestChatModels` port (G2). The run state machine, SSE splitting, chunk parsing,
    usage and error mapping are ported and replayed. The 180 s run timeout is a
    `tokio::time::timeout` around the run (Node: abort signal); same outcome
    (`gemini_inference_timeout`).
    **Wired (GEMTEST, 12-13)**: production `TestChatModels` = `testchat::PolicyTestChatModels`
    (vm2-gemini `loopback`: routes.mjs:6318-6362 + `buildGeminiLoopbackPayload`, over the live
    model policy); `LoopbackPost` = vm2d's in-process `/v1beta` entry
    (`wire::gemini_loopback`, vm2d DIFFERENCES GEMTEST); `loopback` = master key or `None`
    (503 `gemini_loopback_unavailable`, as Node). `resolve` derives `model_efforts` from the raw
    host value with the same `collapseEnvModelList` functions instead of reading the projected
    view (whose catalog port is still `UnportedCatalog`, entry 9) — same answer, see
    `tests/golden_testchat_route.rs` (the real Node route, 25 cases: answers, host calls, loopback
    requests byte for byte, run results).

## CRAG subscription

23. **Ports.** `resolveAuthority` / `readCragGeminiPackageAuthority` (package trust root, S6b) is
    the `PackageTrust` port, `probeCapabilities` its `supports_wrap_v2`; the Authority transport
    is vm2-crag's `Fetch` (10 s timeout, same as Node's abort). Random host ids / credentials
    (rebuild, collision recovery, missing machine id) come from the OS RNG on both sides; the
    golden replay masks them.
24. **`crag-subscription*` / `crag-license*` routes.** `req.apiKeyKind === 'master'` is
    `AuthKind::Master | AuthKind::Integration` of the panel's `AuthContext`; `sameOriginPost(req,
    publicBaseUrl)` is evaluated by the axum adapter with vm2-panel's `origin::same_origin_post`
    and `GeminiPanelDeps::public_base_url` (Node: the handler's `publicBaseUrl` option). The
    handler takes the subscription twice: `deps.crag` (routes, inventory recover / seat
    reconcile / status) and `deps.subscription` (the seat hooks of create / import / delete /
    authorization); integration passes the same `Arc` to both.

## Package export / import

25. **Gemini package only.** `buildGeminiPackage`, `unwrapPackageEnvelope` and the Gemini branch
    of `parseVmPackage` are ported here (`package.rs`); the Claude / Codex package is vm2-slot's
    (S6b). A non-Gemini package answers 409 `credential_kind_mismatch` ("该 JSON 包不是
    Gemini 环境包") like Node, but a *malformed* Claude / Codex package also gets that 409 here
    where Node would first report the Claude validation error (e.g. `invalid_kernel`).
26. **Ports.** `pool.findSocks` / `ensureSocks` / `update` / `remove` / `labelOf` are default
    methods of `ProxyPoolView` (absent = Node without them); `collectComputerSystemFiles` /
    `readComputerIdentityJson` are `ComputerDirs`; `materializeUnifiedComputerIdentity` is
    `IdentityPort::materialize` (S2; a package without a computer profile gets the native
    identity through `IdentityPort::create`, G6). Without an identity port, a package that carries a
    computer profile fails with `gemini_computer_unavailable` (Node would materialize it with
    its built-in identity module). The replay hands the recorded Node results back.
27. **AFO fallback.** `afoConfig().allow_platform_proxy_fallback` is false (see 20): a package
    with no proxy and no `proxy_id` only auto-allocates with `auto_allocate_proxy: true`.
