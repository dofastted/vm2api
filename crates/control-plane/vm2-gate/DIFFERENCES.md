# vm2-gate: intended differences from the Node fork (2.0.148.2)

Numbering continues vm2-review's D1–D9. Everything not listed here is ported to give the same
decision as Node's `runProtocolIntercept` (intercept-gate.mjs:971): the L2 differential test
(`tests/gate_l2.rs`, generator `vm2-review/tests/golden/gen/gen_gate.mjs`) compares the decision,
the sealed `GateDecision`, every risk write, every judge request and every usage row per request,
with 0 differences on the committed golden and on a 67,072-run local corpus.

## D10 — Regex step budget answers "review unavailable" (vm2-review D5, wired here)

| | Node | Rust |
|---|---|---|
| a hard rule / distill pattern / scanner regex backtracks catastrophically | the single Node thread runs it to the end (minutes), stalling every request | the synchronous part of one evaluation (documents, distill, hard rules, scanners, fingerprints, the v2 candidate document) runs inside one `with_step_limit(RULE_STEP_LIMIT, …)` on the `CpuRunner`; a trip returns `unavailablePrimary` (403 `policy_blocked`, category `unavailable`) for that attempt |

Consequences, all Node's own handling of an unavailable verdict: `withJudgeRetry` re-runs the
evaluation three more times (each trips again on the same input) and then answers the retryable
529 `policy_judge_busy`; nothing is passed, nothing is written to the risk tables except what
Node's `commitProtocolBlock` does for an unavailable JEV block (no strike, no ban; the device id is
only reported). `GateOutcome::step_limit_tripped` tells the caller it happened. The budget never
trips on the synthetic corpus or with the production rules (vm2-review regex_steps).

## D11 — Hit counters are queued, not awaited (vm2-risk R3-6, unchanged)

`cooldowns.hit` / `devices.hit` / `repo.hit` go to the subject's RiskWriter lane; the response
does not wait. Same final table state; the L2 test records the call order, which is Node's.

## D12 — Judge single flight and pass cache (vm2-review D2/D8, unchanged)

The gate calls `JevClient::classify_raw`; identical concurrent reviews share one judge call and a
pass is replayed for an hour. In the L2 corpus requests of one scenario run one after another, so
the requests, cache replays and usage rows equal Node's there; under real concurrency the number
of judge calls and usage rows can be lower than Node's (D8).

## D13 — Settings read once per snapshot

| Node | Rust |
|---|---|
| `readJevConfig`, `refusalGuardPolicy`, `normalizeDistillRules(cfg.distill)` and every hard-rule `new RegExp` on each request | `GateConfig` (built when settings change) holds the normalized JEV config, distill rules, policy and the compiled hard rules for both answers of `hardRulesFor` (distill rules on / off); same values, compiled once |
| `process.env.VM2_POLICY_MODE` / `KIN_JEV_PENALTY` read on every call | read once at startup (`GateConfig::new(.., env_policy_mode)`, `Gate::jev_penalty`); a change needs a restart, as with any process env |

## D14 — The v2 document is prepared from its object (perf, no output change)

`candidateContext` builds `policyDocumentV2(...)` and the gate's hard-rule stage then runs
`prepareInterceptText(JSON.parse(..))` on it. Rust keeps the object `policy_document_v2_object`
returned and prepares it directly (`prepare_policy_document`); the JSON text is still built once
for the judge. `regex_steps::document_1mb` asserts both paths give the same text; the L2 test
covers it end to end.

## D15 — `runUnifiedPreDispatch` for the Gemini route (G8, `pre_dispatch.rs`): no deviation

unified-pre-dispatch.mjs:221 as gemini/routes.mjs:8284-8313 calls it for every model that is not a
Google Gemini series id (`ag-*` third-party models; unprefixed non-Gemini names on Gemini-group
keys). What it actually does in 2.0.148.2 (read from the source, confirmed by the G8 golden):

| step | Node | Rust |
|---|---|---|
| config | `readRuntimeJevConfig(settings)` (= `readJevConfig` of `jev_intercept`), `readRuntimeRefusalPolicy(settings)` — the same reads as the Claude gate | the process `GateConfig` snapshot |
| repositories | `resolveRiskRepos`: `new RefusalGuardsRepo()`, `new RefusalDeviceBlocksRepo()`, `new RefusalSessionBlocksRepo()` (unused); **no** `cooldowns`, so `runProtocolIntercept` constructs the default `PolicyDeviceCooldownsRepo` — the same tables | the one `RiskBackend` (`repo_present = true`) |
| review input | `inbound` = client body, `body` = `{ ...body, model: targetModel }` when the body is a plain object without a truthy `model`, `headers` = `req.headers`, `requestId` = request-log id, `zeroInject` = CRAG Gemini persona preset `zero` | `gemini_gate_request` (same) |
| left at defaults | `official` false, `classifier` null, `account` null, `scopeMatched` false, `refusalFp` null, `policyBody` undefined, **`trustedPool` false** | same |
| passed but never read | `channel: 'gemini'` and the derived `enforceHardAndJev: true` / `skipDistill: false`, `preDispatch`, `jevProfile` (incl. `bypass_trusted`), `backend`, `openaiPlatform: false`, `identity`, `sessions`, `candidateAccounts`, `bodyCtx`, `interceptSession`, `mandatoryOnly`, `skipMandatory` | not modelled |
| review | `runProtocolIntercept` (mode, retries, commit, strike settlement) | `Gate::run`, unchanged |
| result | `toGateDecision` → `clientBlockErrorOf` | `to_gate_decision` → `client_block_error_of` |

Consequences (all Node's own behaviour, kept): hard rules and JEV run exactly as configured
(`hard_regex_enabled`, `jev.enabled`), they are **not** forced on; distill detection runs; a pool
with `jev_profile = bypass_trusted` is still reviewed on this route; the JEV scope
(`account_ids` / `account_platform_plans`) answers `pass('scope-wait')` because no account is
passed and the route never re-reviews; `ag-gpt-oss-*` is not an OpenAI-platform model
(`detectInboundPlatform` needs a bare GPT id), so it is reviewed like `ag-claude-*`; penalties follow
`KIN_JEV_PENALTY` (off in production: a JEV or hard-rule finding only blocks; distill blocks and
stored-refusal hits keep their device ban / counters). The gate's error constructors never set
`retryAfterSec`, so the route never sends `Retry-After` for a pre-dispatch block
(`PreDispatch::retry_after` keeps the read).

## Not ported on purpose

- `ctx.requestPurpose`, `ctx.sessions`, `ctx.candidateAccounts`, `ctx.bodyCtx`,
  `ctx.interceptSession`, `ctx.identity`, `ctx.preDispatch`, `ctx.skipDistill`,
  `ctx.enforceHardAndJev`, `ctx.mandatoryOnly`, `ctx.skipMandatory`, `ctx.backend`,
  `ctx.openaiPlatform`, `ctx.now`: passed by Node's callers but never read by
  `evaluateProtocolInterceptRaw` / `runProtocolIntercept` in 2.0.148.2 (for the Gemini route's
  `channel` / `enforceHardAndJev` see D15: the entry exists, the flags change nothing).
- `invalidateRiskBanCache` (:1044): a resolved no-op in the fork; the RiskIndex is updated on write.
- OpenAI-only paths (`openai_platform_enabled`, GPT scope pairs) are kept in the decision logic
  (they depend only on the model name), but no OpenAI-shaped request reaches the gate (vm2-review D1).
