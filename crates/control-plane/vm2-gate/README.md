# vm2-gate

The review gate (plan.md R5): Node's `runProtocolIntercept` (protocol/intercept-gate.mjs:971) over
`evaluateProtocolInterceptRaw` (:500-833), wired from vm2-review (documents, distill, hard rules,
sensitive scanners, JEV client) and vm2-risk (stored refusals, device bans, cooldowns,
`commitProtocolBlock`). A separate crate because vm2-risk already depends on vm2-review.

## Stage order (must not change)

`evaluate::prepare` (synchronous, on the review pool, one regex step budget) then the judge:

| | Node | Rust |
|---|---|---|
| S0 population egress guard (off in production) | :533 | `prepare` |
| S1 third-party capture guard (off in production) | :535-560 | `prepare` |
| S2 trusted pool (`jev_profile = bypass_trusted`) | :565 | `GateRequest::trusted_pool` |
| S3 account scope of the selected account (`scope`); differs from Node, which also looks at the model name | :571-584 | `prepare` → vm2-review `jev_account_in_scope` |
| S4 auto-mode classifier: running cooldown / device ban only | :588-597 | vm2-risk `classifier_hold` |
| S5 distill, legacy whole-conversation scan (+ projected v2 inputs, deferred tool review) | :599-633 | `prepare` |
| S6 running device cooldown (enforce) | :635 | vm2-risk `active_cooldown_block` |
| S7 hard regex on the prepared document | :637-690 | `prepare` (compiled once per `GateConfig`) |
| S8 stored refusal / device ban (own JEV/regex memories ignored) | :702-717 | vm2-risk `stored_refusal_stage` |
| S9 JEV (`classifyJev`), review_incomplete, unavailable, borderline | :719-829 | `Judge::classify` + `evaluate::after_judge` |
| S10 pass (`regex` / `unchecked`) | :831 | `prepare` |

Around it (`run.rs`): the policy mode (`off` / `shadow` / `enforce`), `withJudgeRetry` (:935,
3 retries then 529 `policy_judge_busy`), `commitAndStamp` (:417 → vm2-risk
`commit_protocol_block`), `settleJevStrike` (:121, only with `KIN_JEV_PENALTY=1`),
`candidateContext` (:890, v2 document + projected distill inputs), `auditComparison` (:862) and
the enforce audit object, `passedAsks` (:61, `passed.rs`). `toGateDecision` /
`clientBlockErrorOf` (unified-pre-dispatch.mjs) are `decision::to_gate_decision` /
`client_block_error`.

**Penalties**: with `KIN_JEV_PENALTY` off (production) a JEV or JEV hard-rule finding blocks and
writes nothing against the device or person (disposition `strike_exempt: operator_no_penalty`);
distill blocks and stored-refusal hits keep their Node penalties/counters. The L2 test asserts
zero penalty writes on JEV/hard-rule findings with the switch off.

**Gemini**: `gemini_skips_review(model)` is `geminiSkipsPreDispatch` (gemini/pre-dispatch-bypass.mjs:18):
Google Gemini series ids skip the gate; `ag-*` third-party models and every Claude model are
reviewed.

## API for the data plane (D1 entry, D3 failover re-review points)

```rust
// once per process
let gate: Arc<dyn vm2_gate::ReviewGate> = Arc::new(vm2_gate::Gate::new(
    jev_client,                       // Arc<JevClient> (vm2-review), usage sink = StoreUsageSink
    Arc::new(RiskBackend::new(risk_writer)), // vm2-risk: reads RiskIndex, writes via RiskWriter
    review_pool,                      // impl CpuRunner (vm2d's rayon review pool)
    std::env::var("KIN_JEV_PENALTY").as_deref() == Ok("1"),
));
// whenever settings change (jev_intercept, distill rules, refusal guard settings)
let cfg: Arc<GateConfig> = GateConfig::new(&builtins, stored_jev, distill_raw, &factory, policy,
                                           std::env::var("VM2_POLICY_MODE").ok().as_deref());
jev_client.configure(&cfg.jev, api_keys_changed);

// per review point
let mut req = GateRequest::new(inbound_js_value, request_id);
req.body = converted_body;            // Some(..) only when it is a different object
req.policy_body = classifier_or_title_copy;
req.headers = Some(lowercased_headers_js);
req.official = official_traffic; req.classifier = purpose; req.zero_inject = zero;
req.refusal_fp = Some(log_bag_refusal_fingerprint);
req.trusted_pool = key_pool_is_bypass_trusted;
req.account = scope_account;          // the 4th call site: the scheduled slot's scope account
let out: GateOutcome = gate.review(&cfg, &Arc::new(req)).await;
if let Some((status, body)) = out.client_error() { /* reply, never hop */ }
// logBag: out.decision.{via, final_state, error_message, intercept, error_details, policy_audit,
//          policy_document}; to_gate_decision(&out.decision, request_id, "oauth") for Gemini routes.
```

The native Gemini route (G8) reviews every non-Gemini-series model (`ag-*`) through
`pre_dispatch` — Node's `runUnifiedPreDispatch` as gemini/routes.mjs calls it — over the same
`Gate`:

```rust
let req = vm2_gate::pre_dispatch::gemini_gate_request(GeminiPreDispatchInput {
    inbound, target_model, headers, request_id, zero_inject });
let pd = vm2_gate::pre_dispatch::run_unified_pre_dispatch(gate, &cfg, req, "oauth").await;
if let Some(c) = pd.client_block_error() { /* protocolErrorBody('gemini', c.status, c.code, c.message, c.details) */ }
```

What the Node entry really reads (its `channel` / `enforceHardAndJev` change nothing) is
DIFFERENCES.md D15.

Node's four call sites of `applyProtocolIntercept` (handle-protocol.mjs): the early gate
(:2248, `scopeMatched` = API risk review), the Codex account gate (:2287, not used: no GPT),
the main pre-hop gate (:2567) and the per-attempt re-review inside the failover loop when the
JEV scope waits for an account (:3899, `claudeScopePending()` → `jev_scope_waits(&cfg.jev,
"claude")`). The decision is final: committed, stamped and stripped; re-running it for the next
candidate is just another `review` call with `account` set.

The JEV usage writer is `usage_sink::StoreUsageSink` (vm2-store `JevUsageRepo`, one statement per
event; `tests/usage_sink_pg.rs` shows its tables equal Node's). The admission health-probe shape
is gateway-proto `health_probe::is_health_shape` with `officialTraffic` from
`vm2_admission::system::official_traffic` (`tests/admission_health_shape.rs`: 2,098 cases, the
264 Node-true ones included, 0 differ).

## Tests

- `tests/gate_l2.rs` — L2 verdict-level differential: `gen_gate.mjs` (in
  `vm2-review/tests/golden/gen/`) runs Node's real `runProtocolIntercept` with stateful fake risk
  repos and a deterministic fake judge `fetch`; the test replays every scenario through `Gate` +
  the real `JevClient` over the same judge and fakes. Committed golden: 1,500 scenarios,
  5,090 gate runs, 32,270 checks, 0 differences. Local seed-7 run: 20,000 scenarios,
  67,072 gate runs (32,983 blocks, 3,004 Gemini skipped), 425,436 checks, 0 differences.
  Local production-rule run (rules from the local safe-view copy, never committed): 8,000
  scenarios, 26,913 gate runs, 170,720 checks, 0 differences. `GATE_L2_GOLDEN=<file>` points
  at a larger local run.
- `tests/gate_basics.rs` — stage order (hard rule before the judge), zero penalty writes with
  the switch off, distill still penalized, step-limit trip → unavailable → 529 and no penalty,
  3 judge retries, Gemini / `ag-*` routing.
- `tests/admission_health_shape.rs`, `tests/usage_sink_pg.rs` (needs `VM2API_TEST_PG_URL`).

See `DIFFERENCES.md` (D10–D14).
