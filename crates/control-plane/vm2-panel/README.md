# vm2-panel

HTTP foundation of the Rust panel API (`/api/panel/*`, `/admin/*`) for the existing React console.
Package P1/P2 of the vm2 Rust rewrite: framework, auth, RBAC, SSE/WS plumbing. Business handlers are
added per group in later packages (`src/handlers/<group>.rs` + `.done()` in `src/routes/<group>.rs`).

## Layout

| Module | Node source it ports |
|---|---|
| `routes/*` | route table: 388 `keep` endpoints of `inventory/panel-api.json` + 2 missed pool routes; unported -> 501 |
| `app` | `server.mjs:2443,2707-2809` + `panel-routes.mjs:2756-3290,12209` (gate order, hooks) |
| `acl` | `panel-acl.mjs` (whole file) |
| `auth`, `session` | `server.mjs:1444-1723`, `security.mjs` (PG tier), `crag-shop.mjs:175-192` |
| `twofa`, `totp`, `password` | `panel-2fa.mjs`, `totp.mjs`, `panel-users.mjs:61-87`, `db/secure.mjs` |
| `limits` | `login-guard.mjs`, `security.mjs:63-96` |
| `origin`, `security`, `node_headers` | `crag-shop.mjs:194` (`sameOriginPost`), `cors.mjs`, `client-ip.mjs`, `respond.mjs:289`, token/cookie helpers |
| `mutation` | `panel-routes.mjs:2428-2640` (post-write hooks) |
| `sse`, `streams`, `streams/pool` | `server.mjs:2589-2600,2756` (PanelStreams), `pool-seat-stream.mjs` (hub), `scheduler-pools-routes.mjs:2353-2470` |
| `ws`, `ws/shell`, `ws/desktop`, `ws/node`, `handlers/tickets` | tickets + `slot-shell.mjs`, `slot-desktop.mjs:338-506`, `cluster-routes.mjs:337-405`; backends behind `ws/console.rs` traits (`SlotConsole`, `DesktopConsole`, `NodeConsole`) |
| `services`, `store` | service-layer ports (handlers never touch tables) and PG/in-memory stores |
| `handlers/users`, `onboarding`, `keys`, `keyscope`, `integration`, `jsval` | P3: `panel-routes.mjs:3350-4194`, `panel-users.mjs`, `onboarding.mjs`, `user-vm-directory.mjs`, `api-keys.mjs`, `key-scope.mjs`, `key-models.mjs`, `integration-routes.mjs:775`, `integration-tokens.mjs`; data through `services::PanelData` (vm2-store) |
| `jscompat_local` | JS/Node string semantics; merges into the shared `vm2-jscompat` crate |
| `usage`, `logview`, `live_logs`, `swr`, `tz`, `pgrow`, `aggregator` | P4 shared parts: `UsageDeps` (store, muted classes, price engine), usage-log row shaping (`usage-logs-view.mjs`), in-process live-log cache, SWR/snapshot cache + ETag, report time zones, node-postgres row decoding, dashboard aggregator (vm2-jobs task) |
| `handlers/{logs,usage_logs,request_logs,statistics,pricing,dbmetrics,release}` | P4 routes: usage-logs list + side panels, /request-logs (incl. streamed export, stats), statistics / leaderboard / billing, pricing/reprice, database/metrics, version / changelog / update |

| `p5`, `handlers/{risk,backups,settings}` | P5 risk audit (refusal guards, device / session bans, policy cooldowns — Sub2 lift —, JEV config / usage / per-key health, distill rules, evidence), backup / restore, `GET`/`PUT /routing`, notify |
| `routing/*` | routing.json view and save: validation (`validate.rs`), section normalizers / mergers (`config.rs`), atomic write + hot-apply through `RoutingHooks` (`mod.rs`) |
| `backup` | `pg_dump` (custom) / NDJSON backups, restore with the inference gate, schedule — Node's archive format both ways |
| `notify` | `NotifyService` (config, channel readiness, dispatch, audit reads) and `JevAlertNotifier` (JEV judge failure alert → `routing.notify`) |
| `p10/*` | P10 remaining routes: `admin` (17 legacy `/admin/*` + debug/cpu-profile 410), `preview` (persona preview-vars, brand-sanitizer preview over vm2-dataplane's sanitiser), `catalog` (models, model-policy ×5, pricing GET / overrides / sync), `pools` (GET/POST /pools, GET/PATCH /pools/:id, PUT members: validation, conflicts, fallback chains, live member view, SWR + derived ETags), `scheduler` (explain, node unrest), `dashboard` (`/dashboard`, `/usage`); ports in `p10/mod.rs` |

Deliberate differences from Node: `DIFFERENCES.md`.

## Tests

- `tests/acl_golden.rs` — 151 800 `authorizePanelRoute` cases + role tables + `mePayload`.
- `tests/http_golden.rs`, `tests/auth_golden.rs` — tokens, cookies, CORS, sameOriginPost, client IP,
  login guard, rate limiter, URL normalization, header folding, TOTP, scrypt, AES-GCM, 2FA flow,
  PG session write-through, post-write hooks.
- `tests/router.rs`, `tests/streams.rs`, `tests/no_stray_401.rs` — end-to-end gate, 401 rule, SSE/WS.
- `tests/streams_golden.rs` — pool hub (6 scenarios / 94 frames, mocked timers) and scheduler/events
  (9 cases) against Node; `tests/ws_golden.rs` — 45 WebSocket cases (tickets, slot shell incl. login,
  desktop, node shell) against the real Node handlers, plus handover close.
- `tests/pool_hub_load.rs` (ignored) — 1000 SSE viewers, `--release -- --ignored --nocapture`.
- `tests/pg_store.rs` — real PostgreSQL (needs `VM2API_TEST_PG_URL`; creates/drops its own schema).
- `tests/p4_golden.rs` — 280 record/replay cases of the P4 routes against the real Node panel handler
  (gen/p4.mjs on a PG schema seeded by gen/p4_seed.mjs; every role, export bodies byte for byte,
  statistics before/after aggregation, reprice + cost-column dump). `tests/p4_aggregator.rs` — rollup
  tables equal Node's aggregator over 4 passes (gen/p4_agg.mjs). `tests/p4_release.rs` — release.mjs
  (gen/p4_release.mjs). `tests/p4_perf.rs` (ignored) — 1M rows, release p50/p95. All need
  `VM2API_TEST_PG_URL` (schemas prefixed `p4_`, dropped at the end).
- `tests/p3_golden.rs` — P3 route replays (users/tenants, onboarding, API keys, integration): the
  real Node `createPanelHandler` was recorded step by step on a fresh PG schema; the Rust app replays
  every step on a Rust-migrated `p3_*` schema with the Node-minted session tokens and compares status,
  body, cache headers and table rows (needs `VM2API_TEST_PG_URL`).
- `tests/p8_crag_golden.rs` — 92 record/replay cases of the CRAG shop / subscription / slot-license
  routes against the real Node panel + shop handlers (gen/p8_crag.mjs: fake supplier, scripted host
  subscription and license layer, `p8_crag_*` PG schema): status, headers incl. CORS on the 304,
  body, subscription/license calls, supplier request bytes, `crag_shop_orders` rows.
  `tests/p8_kernels_golden.rs` — 80 cases of the kernel routes (gen/p8_kernels.mjs: real route
  bodies, every heavy helper scripted and recorded). `tests/p8_wiring_golden.rs` — the vm2d wiring
  adapters (observeWatchdogContainer, publishedConfig, isCragShopAdmin).

- `tests/p5_golden.rs` — risk audit / JEV / distill / evidence / backup routes against the real Node
  handler (gen/p5.mjs, synthetic JEV texts = vm2-review SYNTH_BUILTINS, synthetic distill factory):
  status, body, headers and DB rows after every write, every role. `tests/p5_routing.rs` — `GET`/`PUT
  /routing` + notify against Node's real routing runtime (gen/p5_routing.mjs): body, routing.json
  bytes, ordered hot-apply log per subsystem, request-log state; plus the JEV alert → notify wiring.
  `tests/p5_backup.rs` — Node backup → Rust restore and Rust backup → Node restore (pg_dump custom via
  the test container and NDJSON), every table's rows, slot/config files, the inference gate. All need
  `VM2API_TEST_PG_URL` (schemas prefixed `p5_`, dropped at the end).
- P10 (record/replay against the real Node panel handler, every case × role: status, kept headers,
  body, scripted calls with arguments, plus rows / files where the route writes):
  `tests/p10_admin_golden.rs` (147 cases / 870 comparisons: legacy `/admin/*`, GET /admin/routing,
  preview-vars, brand preview; active slot + intercept rules file bytes), `tests/p10_admin_routing.rs`
  (P5's Node routing golden replayed through `PUT`/`POST /admin/routing`: legacy shape, routing.json
  bytes, hot-apply log), `tests/p10_catalog_golden.rs` (71 cases / 264 comparisons + the
  `unpricedModels` SQL on PG), `tests/p10_pools_golden.rs` (pools: 95 steps / 475 comparisons incl.
  table rows, SWR / ETag / 304; explain + unrest: 34 steps / 164 comparisons; PG schema `p10_pools_*`),
  `tests/p10_dash_golden.rs` (dashboard + usage: 17 cases / 68 comparisons). Allowed differences are
  printed as `allowed difference:` (DIFFERENCES P10-03, P10-07, harness 404).
- P6b `tests/p6b_golden.rs` — the 10 credential-writing / seed slot routes against the real Node
  routes, the real import commit and the real credential writers (gen/p6b.mjs + p6b-hooks.mjs; both
  sides run the same fake kin-worker `gen/p6b-fake-kin-worker.sh`, never the network): 107 steps ×
  status / body / vm.json / credential files (bytes, mode, link) / calls, 67 PG `vms` rows (schema
  `p6b_*`, needs `VM2API_TEST_PG_URL`, dropped at the end), tenant isolation. Regenerate with
  `P6_NODE_MODULES=<.cache/vm2-merge-201201/node_modules> P6_SCRATCH=<scratch> bash
  scheduler/crates/vm2-panel/tests/golden/gen/run-p6.sh p6b`.

Regenerate goldens (Node runtime, worktree root, `node_modules` symlinked from `.cache/vm2-merge-201201`):

```
node scheduler/crates/vm2-panel/tests/golden/gen/acl.mjs  <inventory/panel-api.json> > scheduler/crates/vm2-panel/tests/golden/acl.json
node scheduler/crates/vm2-panel/tests/golden/gen/http.mjs > scheduler/crates/vm2-panel/tests/golden/http.json
node scheduler/crates/vm2-panel/tests/golden/gen/auth.mjs <inventory/panel-api.json> > scheduler/crates/vm2-panel/tests/golden/auth.json
node scheduler/crates/vm2-panel/tests/golden/gen/streams.mjs > scheduler/crates/vm2-panel/tests/golden/streams.json
node --experimental-test-module-mocks scheduler/crates/vm2-panel/tests/golden/gen/ws.mjs > scheduler/crates/vm2-panel/tests/golden/ws.json
TZ=UTC node scheduler/crates/vm2-panel/tests/golden/gen/p4.mjs "$PWD" "$PG_URL" > scheduler/crates/vm2-panel/tests/golden/p4_routes.json
TZ=UTC node scheduler/crates/vm2-panel/tests/golden/gen/p4_agg.mjs "$PWD" "$PG_URL" > scheduler/crates/vm2-panel/tests/golden/p4_aggregator.json
node scheduler/crates/vm2-panel/tests/golden/gen/p4_release.mjs "$PWD" > scheduler/crates/vm2-panel/tests/golden/p4_release.json
for g in users onboarding keys integration; do
  VM2API_TEST_PG_URL=... node scheduler/crates/vm2-panel/tests/golden/gen/p3_routes.mjs $g > scheduler/crates/vm2-panel/tests/golden/p3_$g.json
done
# P8 (VM2_NODE_MODULES=<.cache/vm2-merge-201201/node_modules>, a scratch dir outside the repo):
TZ=UTC node scheduler/crates/vm2-panel/tests/golden/gen/p8_crag.mjs "$PWD" "$TMP" "$PG_URL" scheduler/crates/vm2-panel/tests/golden/p8_crag.json
TZ=UTC node scheduler/crates/vm2-panel/tests/golden/gen/p8_kernels.mjs "$PWD" "$TMP" scheduler/crates/vm2-panel/tests/golden/p8_kernels.json
node scheduler/crates/vm2-panel/tests/golden/gen/p8_wiring.mjs "$PWD" "$TMP" scheduler/crates/vm2-panel/tests/golden/p8_wiring.json

LANG=C TZ=UTC P5_TMP=<tmp> node scheduler/crates/vm2-panel/tests/golden/gen/p5.mjs "$PWD" "$PG_URL" > scheduler/crates/vm2-panel/tests/golden/p5_routes.json
LANG=C TZ=UTC P5_TMP=<tmp> node --experimental-test-module-mocks scheduler/crates/vm2-panel/tests/golden/gen/p5_routing.mjs "$PWD" "$PG_URL" > scheduler/crates/vm2-panel/tests/golden/p5_routing.json
node scheduler/crates/vm2-panel/tests/golden/gen/p5_catalogs.mjs "$PWD" > scheduler/crates/vm2-panel/src/routing/catalogs.json
# P10 (VM2_NODE_MODULES=<.cache/vm2-merge-201201/node_modules>, $TMP a scratch dir per run):
G=scheduler/crates/vm2-panel/tests/golden
TZ=UTC node $G/gen/p10_admin.mjs "$PWD" "$TMP" $G/p10_admin.json
TZ=UTC node --experimental-test-module-mocks $G/gen/p10_catalog.mjs "$PWD" "$TMP" $G/p10_catalog.json
TZ=UTC VM2API_TEST_PG_URL=$PG_URL node $G/gen/p10_pools.mjs "$PWD" "$TMP" $G/p10_pools.json
TZ=UTC VM2API_TEST_PG_URL=$PG_URL node --experimental-test-module-mocks $G/gen/p10_pools.mjs "$PWD" "$TMP" $G/p10_sched.json sched
TZ=UTC node $G/gen/p10_dash.mjs "$PWD" "$TMP" $G/p10_dash.json
```

## P8 wiring (vm2d)

`PanelStateBuilder::p8(P8Deps)` enables the 64 CRAG / kernel routes (without it they answer 503
`crag_unconfigured`). `src/p8/wiring.rs` has what vm2d assembles at startup:

1. `FsPackageTrust::new(PackageEnv::from_process(project_root))` (vm2-crag `package`) as the
   `PackageTrust` of `FsLicense`; `FsLicense` + `KvmProjection(DockerGuestTransport)` +
   `RuntimeInventory(DockerInventoryProbe)` + the vm2-cluster `crag_publish` publisher behind the
   `SubscriptionHost` of `HostSubscription`.
2. `ShopService::new(ShopConfig::crag(data, base_url, shop_activation_enabled(env)), …,
   Arc::new(PanelShopAuth { … }))`, the same for `ShopConfig::gemini`.
3. `boot(&CragBoot { … }, &job_runner)`: `recover(false)` once, then the shop jobs and the 15 s
   subscription refresh (leader-only).
4. `P8Deps { slots, subscription, shop, gemini_shop, licenses: FsSlotLicenses, kernels:
   KernelDeps::new(SlotKernelOps { lifecycle, catalog, trust, fetch, installer, … }) }`.
5. Outside the panel: wrap slot start in `HostSubscription::with_runtime_admission`, call
   `admit_inference` before a CRAG hop and `resync_slot_binding` on `license_invalid`; slot delete /
   traits reset call `teardown(vm, destroy)` with `teardown_confirmed` only on an Engine 404 (H2).


P5 integration (vm2d): build `P5Deps` with the shared `RiskWriter`, `JevBuiltins` loaded from the
exported builtins file (`vm2-review/tests/golden/gen/export_jev_builtins.mjs`, deploy it next to
routing.json as `config/jev-builtins.json`, mode 0600), the `JevClient` (`JevRuntime`), the
`RoutingRuntime` (+ `RoutingHooks` over scheduler / kernels / monitors, `usage` = P4 `UsageDeps`),
`NotifyService` (+ `NotifyBackend`) and `BackupService` (share `restoring` with `app.restoring`,
register a `RestoreHook` that reloads routing, risk index, stores and reconciles slots). Wire the JEV
failure alert: `client.usage().alerts().set_notifier(Some(Arc::new(JevAlertNotifier { notify, rt })))`
(the same `FailureWatch` the `JevClient` was built with).

## P6b wiring (vm2d)

`SlotsService::with_cred_runtime(rt, oauth)` (without it the 10 routes answer 503
`slot_credential_unavailable`; they also need `with_lifecycle`):

- `oauth`: the process's single `vm2_oauth::refresh::RefreshCoordinator` (the same one the refresh
  monitor uses; `with_parts` with vm2-slot's `SlotSerial` and vm2-store's `OauthStore`), its
  `executor.publisher` = the slot projection (`slotHost.syncCredentials`). The routes write
  `credentials.json` only through `import_credential` / `refresh_for_vm_with`.
- `rt: SlotCredRuntime` (credw/port.rs), one method per Node call: exit gate
  (`requireSlotProxy`, `EgressView`), OAuth helpers (vm2-oauth `AuthUrlSessions`, kin-oauth-auth
  exchange / sessionKey / setup-token completion, `enrich_oauth_identity`, attempt telemetry), identity
  (`ensureVmSlotMachineProfile`, `.claude.json` profile, machine-profile kernel check, guest machine id,
  official fingerprint, identity timezone sync — S2b), slot host / kernel (`slotHost` native/kind/
  official_cc, wipe / syncCredentials / syncClaudeProfile / seedFiles / syncSeed, kernel health /
  reachable / busy, start/reload with `allowMissingCredential`, kernel config, slot reset, restart,
  reload-when-idle, wrap-hop inflight, custom-KVM sync, `syncClaudeClientCredentials`,
  `writeSlotSeedFiles`, telemetry readers, `applyNativeTelemetry`, proxy timezone), scheduler / quota /
  registry (cooldown clears, account rebind / rpm, `ensureSlot`, `syncSlotMetadata`, sticky delete,
  session-state reset, `syncConfigNow`, `unrestNode`, account repo email clear, official-CC bootstrap
  scheduling, usage probe) and the lifecycle tracker (vm2-oauth `LifecycleTracker`).
- `adopt_pool_proxy` re-asserts the slot's own recorded exit through the exit controller; it must never
  pick another exit.
- The integration router inserts `vm2_panel::IntegrationTokenId(token_id)` with `IntegrationDelegated`
  (credential clear ownership, DIFFERENCES P6-18).
- vm.json writes reach PG through the store's write hook (vm2-slot `PgVmMirror`).

## P10 wiring (vm2d)

`PanelStateBuilder::p10(Arc<P10Deps>)` (without it the P10 routes answer Node's generic 500;
the pool / explain routes also need `p7(...)` for the store). Start from `P10Deps::new(project_root)`
(intercept rules = `<root>/config/intercept-rules.json`, every other port a Node-without-subsystem
default) and set:

- `routing`: the same `Arc<RoutingRuntime>` as P5 (`/admin/routing`, brand preview, pool views).
- `accounts: AccountQuota` — data plane quota tracker: `snapshot`, `ensure`, `quota_view`
  (`quotaFromAccount`), `near_limit` (`accountQuota.nearLimit`).
- `slots: LegacySlots` — slot registry (`listVms`, `summarizeVm`, `getVm`, active pointer + PG mirror).
- `probe: UsageProbe` (`buildProbeOne`, quota monitor), `oauth: OauthWorker` (worker health /
  credential refresh), `scheduler: SchedulerView` (pool snapshot, account runtime rows).
- `persona: PersonaPreview` — identity layer renderer (`personaPreviewVars`).
- `models: ModelCatalog` — policy store + catalogue syncs; `prices: PriceCatalog` — D4.
- `pool_live: PoolLive` (scheduler live / pool snapshots, Gemini envs / prefs, CRAG-manifest slot
  capacity, slot identities, `syncConfigNow`), `pool_cache` = P4's `UsageDeps::cache`.
- `scheduler_control: SchedulerControl` — embedded scheduler (`explainDispatch`, `unrestNode`,
  `configVersion`) + key lookup + vm2-dataplane `pool_access`.
- `usage_totals: dashboard::P4Totals { usage, billing: <D4 billingStatsAsync> }`, `facts:
  DashboardFacts` (P6's slot list item view, host stats, gateway counters, proxy pool snapshot).
- Apply `FileInterceptRules::current` wherever intercept rules are applied (not yet in the data plane).

Frontend contract check: `node scheduler/crates/vm2-panel/tools/frontend_coverage.mjs web/src [--json]`.

## Production implementations (S6c)

`KernelHealth`, `KernelInstaller`, `RemoteGrant` and vm2-crag's `SubscriptionHost` are implemented in `crates/vm2-kernelops` (see its README for the vm2d assembly). vm2-panel itself is unchanged by S6c.

## P9 (contract acceptance, first half)

- `tests/p9_coverage.rs` — machine-checked table: all 392 kept routes registered (panel registry +
  `tests/golden/p9_gemini_registered.txt`, guarded by `vm2-gemini-admin/tests/p9_registered.rs`) and
  each replayed by a record/replay golden (`SOURCES`) or listed in `NO_ROUTE_GOLDEN` with the reason.
  `--nocapture` prints the table; `P9_COVERAGE_JSON=<file>` writes it.
- `tests/p9_routes_golden.rs` (`gen/p9.mjs`) — Node's `readBody` (48 bodies, V8 text byte for byte),
  `json()` / 304 `vary` + CORS + encoding headers through the gate, `/me` + fixed 410 routes, and the
  `/api/integration/*` refusal path without integration settings.
- `tests/p9_schema.rs` — the console's response types (`web/src`, every `api<T>(path)` call site,
  inventory `response_type` as fallback; `tools/ts_schema.mjs` → `tests/golden/p9_frontend_schemas.json`)
  against every recorded 2xx body of the record/replay goldens (= the Rust bodies, which the replay
  tests assert equal). Mismatch groups must be listed in `EXPLAINED` with the reason; new or stale
  groups fail. Regenerate the schemas after a frontend change:
  `node scheduler/crates/vm2-panel/tools/ts_schema.mjs web/src scheduler/crates/vm2-panel/tests/golden/inventory.json scheduler/crates/vm2-panel/tests/golden/p9_frontend_schemas.json`.

```
VM2_NODE_MODULES=<.cache/vm2-merge-201201/node_modules> TZ=UTC \
  node scheduler/crates/vm2-panel/tests/golden/gen/p9.mjs "$PWD" "$TMP" scheduler/crates/vm2-panel/tests/golden/p9_routes.json
```

### P9 wiring (vm2d)

- `/api/integration*`: answer with `vm2_panel::handlers::integration::integration_response(&state,
  &headers, raw_url, peer_ip)` (needs the peer address; ignores proxy headers like Node) instead of a
  fixed 404 — identical to Node while the settings have no integration config / tokens, and also when
  someone sets `VM2API_INTEGRATION_*` or creates a token (then Node's 503 / 403 / 401 answers, and 501
  `integration_not_ported` where Node would delegate).
- `/api/panel/me` now fills `version` and `backend_mode` / `afo_mode` by itself (from `ReleaseDeps`
  and the slot ops runtime); once vm2d sets `SlotsService::with_ops_runtime`, nothing else is needed.
  Until then `afo_mode` is absent (the console treats that as standalone).
