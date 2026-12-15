# vm2-review

Pure-computation port of the Node fork's request review (vm2 2.0.148.2, worktree `src/`). No
network, database, file or judge access: everything here is a function of its arguments, so the
orchestration package (`review::run`, plan.md R5) can call it from the review thread pool.
JavaScript semantics (UTF-16 strings, V8 RegExp, `JSON.stringify`, `Number#toString`) come from
`vm2-jscompat`.

## Stage map (architecture.md §7.1) and what this crate provides

| Stage | Node | This crate |
|---|---|---|
| S0 population guard | core/sensitive-population.mjs, population-egress.mjs | `sensitive::population::{scan_population_request, scan_population_text, population_egress_scan, population_block_message, is_valid_chinese_id18, is_chinese_id15}` |
| S1 capture guard | core/sensitive-capture.mjs | `sensitive::capture::{scan_capture_request, scan_capture_text}` |
| S5 distill | core/distill-detect.mjs | `distill::{normalize_distill_rules, detect_distill, extract_prompt, extract_structure, normalize_text, is_negated_extraction, is_openai_platform_model, LEGACY_PROMPT_SCAN}` |
| S5 v2 distill input | protocol/shadow-distill-source.mjs | `shadow_distill::shadow_distill_inputs` |
| S7 hard regex | jev-prepare.mjs, jev-intercept.mjs:1071, policy-document.mjs:205-260/436 | `prepare::{prepare_intercept_text, strip_reminders, strip_environment_section, expand_base64}`, `hard::{match_hard_policy, compile_rules, match_compiled, builtin_hard_rules}`, `document::{hard_policy_views, policy_intent_text, is_negated_policy_match, is_policy_term_discussion}` |
| S8/S9 refusal identity | core/refusal-guard.mjs:301-387/1055, refusal-similarity.mjs | `refusal::{refusal_fingerprint, refusal_preview, refusal_strict_document, refusal_prompt_signature, refusal_ask_turns, refusal_user_document, refusal_signature, ask_grams, gram_similarity, encode_signature, decode_signature, signature_similarity, tool_names_of}` |
| S9 JEV documents | policy-document.mjs, policy-document-v2.mjs, jev-intercept.mjs:1098/1102/1323 | `document::{policy_document, jev_document, jev_model_document, policy_document_v2, source_summary_v2, bounded_policy_document, read_policy_document, map_policy_document, slice_jev_state, condense_client_system, cap_client_authored, needs_assistant_context, POLICY_SOURCE_INSTRUCTION}` |
| title side requests | protocol/session-title-request.mjs | `session_title::{session_title_description, is_session_title_request, session_title_review_source}` |
| S9 JEV cache / keys | jev-intercept.mjs:377-402, :1176, :1256, :1280-1311, :1452-1525 | `jev::verdict_cache_key`, `jev::cache::{VerdictCache, LaneCaches, KeyDigest, Storage, Source, FetchError, CacheConfig}` (single flight, pass/block TTLs — D2), `jev::health::{JudgeHealth, JudgeTarget, ErrorClass, TargetSnapshot}` (retirement as Node + statistics — D3) |
| S9 JEV config (R4) | jev-intercept.mjs:278-371, :446-484, :748-1053, :1106-1211 | `jev::builtins::JevBuiltins` (shipped texts loaded at runtime — D4), `jev::config::{normalize_jev_config, public_jev_config, read_jev_config, validate_jev_patch, apply_jev_patch, JevConfig, questions_for, decision_url, policy_models_url, parse_policy_models, …}` |
| S3 scope (R4) | jev-intercept.mjs:488-746 (+ claude-tier.mjs, crs-usage-probe.mjs) | `jev::scope::{scope_account_from_vm, scope_key_of, build_scope_inventory, jev_scope_configured, jev_scope_waits, jev_account_in_scope, …}` |
| S9 JEV client (R4) | jev-intercept.mjs:1132-1153, :1272, :1336-1538; policy-bounded-review.mjs | `jev::client::{JevClient, PolicyOptions, AbortSignal, jev_targets, split_key_line}`, `jev::http::{JudgeTransport, ReqwestTransport}`, `jev::verdict::{Verdict, parse_policy_decision, policy_scores}`, `document::bounded_active_review` (D5, D6) |
| JEV errors (R4) | intercept-gate.mjs:742-776, :935-962; jev-intercept.mjs:1055 | `jev::errors::{policy_block_error, unavailable_block_error, unavailable_primary, judge_busy_error, review_incomplete_error}` |
| usage / alerts (R4) | jev-usage.mjs, repos/jev-usage-repo.mjs, jev-failure-alert.mjs | `jev::usage::{normalize_jev_usage, JevUsageSink, MemoryUsageSink, UsageRecorder}`, `jev::usage_pg::{PgUsageSink, record_event, prune}` (Node's SQL), `jev::alert::{FailureWatch, FailureNotifier}` |
| strike / rollout (R4) | policy-strike.mjs, intercept-gate.mjs:94, policy-rollout.mjs | `jev::strike::{policy_strike_identity, request_strike_identity, resolve_policy_mode, local_cooldown, UPSTREAM_REFUSAL_COOLDOWN_MS}` |
| Hajimi shadow (R4, off) | policy-shadow-hajimi.mjs | `jev::hajimi::{HajimiShadow, judge_with_hajimi, normalize_hajimi_config, hajimi_sample_kind, …}` (D7) |

| S9 bounded active review | policy-bounded-review.mjs:6 (64000) | `document::{bounded_active_review, ActiveReview, ACTIVE_REVIEW_MAX_CHARS}` |
| incremental / replay windows | policy-incremental.mjs | `incremental::{normalize_incremental_config, customer_system_text, customer_instructions, policy_pieces, shadow_pieces, piece_units, build_review_windows, reviewed_keys, judge_overrides, window_result, judge_windows, summarize_review, conversation_key, sampled, IncrementalMemory, finish_conversation, incremental_report, blocked_units, clip_text, strip_harness_sentences}` |
| shadow source | policy-shadow-context.mjs | `shadow_context::{prepare_shadow_source, shadow_tool_origins, shadow_prepare_options, shadow_policy_identity}` |
| auto-mode classifier side request | request-purpose.mjs:56/:95/:275 | `request_purpose::{classify_claude_request_purpose, classifier_policy_source, classifier_request_summary}` |
| official system texts | identity/crs-persona.mjs | `persona::{system_to_text, each_system_text, find_claude_security_monitor_prompt, has_official_claude_line, is_known_official_system_text, strip_leaky_client_text, parkable_system_texts}` |
| case features (tests/scripts only in Node) | case-features.mjs | `case_features::{extract_case_features, official_system_kinds, matches_test14_features}` |

`node_consts.rs` is generated from the live Node modules (`tests/golden/gen/gen_consts.mjs`): the
exact regex sources/flags and fixed strings, so a change upstream shows up as a diff there.

## Orchestration (R5): see crates/vm2-gate

`vm2-gate` implements `review::run` (`Gate::run`, `GateOutcome`, `ReviewGate`) on top of this
crate and vm2-risk; its README lists the API the data plane calls and its DIFFERENCES continue
this crate's numbering (D10–D14). The notes below are what the gate had to provide.

## Interfaces the orchestration package needs (not in this crate)

The control flow of `evaluateProtocolInterceptRaw` (intercept-gate.mjs:500-833) and everything
with side effects belongs to the next packages. What they must supply or build around this crate:

- **Request input**: the parsed client body as `vm2_jscompat::json::Value` (`inbound`), the
  converted body (`body`) and whether it is the same object (Node's `body = inbound` default;
  `refusal_fingerprint` and `extract_prompt` read the same texts twice in that case, so pass the
  same reference twice), `policyBody` when a title copy is reviewed, `official`, `zeroInject`.
- **Rule snapshot** (settings / file, hot-reloadable): `jev_intercept.rules` → `Vec<HardRule>`
  (compile once with `compile_rules`, reuse with `match_compiled`), `jev_intercept.patterns`,
  `hard_regex_enabled`, `strip_reminders`, `expand_base64`; `distill-rules.json` → factory
  `DistillRules::factory(&json)`, then `normalize_distill_rules(saved, Some(&factory))` (Node
  re-normalizes on every call; doing it once per snapshot is equivalent). `hardRulesFor`
  (intercept-gate.mjs:185: distill-category rules only when distill is on and the model is not
  GPT) is a filter the orchestrator applies before `compile_rules`.
- **Guard switches**: population/capture guards are off in Node (2026-10-22); pass the flag.
- **Error bodies**: `distillBlockError`, `policyBlockError`, the capture/population 400/403 bodies,
  `makeError` shapes and `withPolicyDisposition` live in core/errors.mjs → vm2-core.
- **Stateful pieces**: stored-refusal lookup (`matchStoredRefusal`: fingerprint + MinHash
  similarity over the refusal_guards snapshot, device/session blocks), device cooldowns,
  `commitProtocolBlock`, strike identity (`requestStrikeIdentity`, policy-strike.mjs), JEV client
  (`classifyJev`: config normalization, question bank, `boundedActiveReview` 64k selection
  (policy-bounded-review.mjs), the HTTP walk over targets with timeouts and 529 handling, usage
  records — it must build the key with `jev::verdict_cache_key`, call through
  `LaneCaches::lane(observation_only).get_or_fetch`, mark results `Storage::{Pass, Block, NoStore}`,
  and report every attempt to `JudgeHealth`), shadow/candidate lanes
  (`candidateContext`), audit comparison. This crate gives them the pure inputs: documents,
  prepared text, bounded windows, fingerprints, signatures, previews.
- **Incremental review** (R1b): the live Node user is the upstream-refusal replay
  (refusal-evidence.mjs:116): `customer_instructions` → `prepare_shadow_source` →
  `shadow_pieces` → `build_review_windows` → one JEV call per window with
  `judge_overrides(window, "refusal-replay-context-v2", request_id)` merged into the JEV config →
  `window_result` (or `judge_windows` with a synchronous judge) → `summarize_review`. The
  request-path observer is not wired in Node (DIFFERENCES.md, "Not ported on purpose");
  `IncrementalMemory::plan` + `finish_conversation` reproduce its window/verdict memory if it is
  ever turned back on. `shadow_policy_identity` needs `normalizeJevConfig` + `questionsFor` (R4).
  `refusalUserDocumentCache`'s intercept-session cache is not ported (no effect on outputs).
- **Regex step budget** (DIFFERENCES.md D5): run each request's review regex work inside
  `vm2_jscompat::regexp::with_step_limit(RULE_STEP_LIMIT, || …)` on the review thread and map
  `Err(StepLimitExceeded)` to "review unavailable" (not passed, not punished).
- **Classifier purpose** (R1b): `classify_claude_request_purpose(inbound, official)` and
  `classifier_policy_source(policy_body or inbound, context)` as handle-protocol.mjs:2238-2242
  calls them; `classifier_request_summary` for `logBag.classifier`.

## Wiring the JEV client (R4) — what vm2d must provide

- **Builtins file**: export once per Node version with
  `node tests/golden/gen/export_jev_builtins.mjs <path outside the repo>` (mode 0600, never
  printed, never committed), load with `JevBuiltins::from_value(..).with_process_env()`.
- **One `JevClient` per process**: `JevClient::new(builtins, Arc::new(ReqwestTransport::new()?),
  usage_sink, FailureWatch::new(), Arc::new(SystemClock), ClientOptions::default())`. Call
  `configure(&JevConfig, api_keys_changed)` at start and after every panel save
  (`apply_jev_patch` returns the flag). Set the failure watch's notifier to the panel notify
  channel (`routing.notify`, logged when disabled).
- **Usage sink**: `PgUsageSink::spawn` (Node's SQL) or vm2-store's `repos::jev_usage` (F5, one
  CTE statement) behind `JevUsageSink` — pick one.
- **Gate (R5)**: `client.classify_raw(text, Some(&jev_with_policy_fields), signal)` mirrors
  `classifyJev(text, cfg)`; `verdict.to_value()` is Node's verdict object.

## Tests

- `tests/jev_cache_health.rs` — single flight (one upstream call, leader abort, last-waiter
  cancel), failure sharing and no caching, pass 59/61 min, block 59/61 s, lanes, LRU bounds;
  retirement until key change, window rollover, percentiles, in-flight, masked labels.
- `tests/golden_review.rs` — every function above against Node on synthetic data
  (`tests/golden/*.json.gz`): 2320 whole requests (Claude Code with harness blocks, scenarios for
  continuation/referential/compaction/assistant-context/adoption/skills/CLAUDE.md, Gemini, title
  requests, 120 D1 cases), 4512 texts, 1500 hand-built documents × ~9 budgets, 2000 distill rule
  sets. Long outputs are stored as length + SHA-256 of their JSON.
- R4: `tests/jev_config.rs` (26,161 checks), `tests/jev_verdict.rs` (7,815),
  `tests/jev_client.rs` (44,881: 700 scripted scenarios, 3,361 classifyJev calls),
  `tests/jev_wire.rs` (94: Node's real fetch vs ReqwestTransport against fake judge servers),
  `tests/jev_usage_pg.rs` (462: both tables after Node's JevUsageRepo vs `usage_pg`, needs
  `VM2API_TEST_PG_URL`), `tests/jev_hajimi.rs` (2,385). Generators `gen_jev_*.mjs` load Node
  through `jev_node.mjs`, which swaps every shipped JEV text for a synthetic set.
- Generators: `tests/golden/gen/` (`gen_consts.mjs`, `gen_review.mjs`; `GOLDEN_SCALE`,
  `GOLDEN_SEED`, `GOLDEN_OUT` for larger local runs; `REQUESTS_GOLDEN=…` etc. point the tests at
  them). They load `src/` read-only, with the shipped distill rules replaced by a synthetic set.
- Production rules are never committed; the one-off local Node-vs-Rust check with them reports
  counts only.

- `tests/golden_r1b.rs` — the R1b ports against Node (`tests/golden/r1b_*.json.gz`, generator
  `gen/gen_r1b.mjs`, constants `gen/gen_consts_ext.mjs` → `src/node_consts_ext.rs`): 22,673 checks
  (1200 documents × 4 budgets/index lists for `boundedActiveReview`; 700 whole requests through
  customer instructions → shadow source → pieces → windows → a recorded synthetic judge →
  summary → re-plan with half the units reviewed; 60 multi-turn conversations through the
  verdict memory incl. cached-verdict resends; persona/config/units/keys/identity helpers; 800
  classifier requests; 401 case-feature bodies). 4× fuzz (seed 7): 90,761 checks, 0 differences.
- `tests/regex_steps.rs` (`#[ignore]`, run with `--release -- --ignored --nocapture`): step
  maxima behind `RULE_STEP_LIMIT` (`HARD_RULES_FILE` / `DISTILL_RULES_FILE` add local rule files;
  numbers only) and 1 MB document timings.

### 1 MB document construction (plan R1: ≤ 5 ms on the review pool)

Apple M-series laptop, one thread, `--release`, 8 synthetic Claude Code requests of 0.54–0.85M
UTF-16 units (tool results carry most of it), `document_1mb`:

| step | median | max |
|---|---|---|
| `policy_document_v2` (the R1 "document construction") | 1.8 ms | 14.5 ms (first, cold allocator) |
| `prepare_intercept_text` (parse + strip reminders + base64 + re-serialize) | 7.7 ms | 11.5 ms |
| R5: `prepare_intercept_text` after the no-op prefilters | 4.1 ms | 4.8 ms |
| R5: `policy_document_v2_object` + `prepare_policy_document` (what vm2-gate runs) | 0.36 + 3.5 ms | 0.4 + 3.9 ms |
| `bounded_policy_document` 16k window | 3.4 ms | 4.0 ms |
| builtin hard rules on the prepared document | 1.0 ms | 2.7 ms |

`policyDocumentV2` meets the 5 ms target. R5 (vm2-gate) prepares the v2 document from the object
it was built from (`policy_document_v2_object` → `prepare_policy_document`, no JSON parse),
`map_policy_document` rebuilds the object in one pass, `expand_base64` returns early when no run
could be decoded, and the reminder-tag replace runs only when `system-reminder` occurs. Same
output (asserted in `document_1mb`, all goldens unchanged). The remaining ~2.7 ms is base64
expansion of this corpus's base64-heavy tool output (real decode work, as in Node).

See `DIFFERENCES.md` for the intended deviations (D1 OpenAI shapes, D2 verdict cache, D3 key
health, D4 malformed classifier schemas, D5 regex step budget) and what is deliberately not
ported.

See `DIFFERENCES.md` for the intended deviations (D1 OpenAI shapes, D2 verdict cache, D3 key health,
D4 runtime builtins, D5 transport, D6 shared-call usage rows, D7 Hajimi runner).
