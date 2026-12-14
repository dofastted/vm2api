# vm2-review: intended differences from the Node fork

Every deviation from Node (2.0.148.2, worktree `src/`) is listed here with where it is, what Node
does, what Rust does and why. Golden cases that exercise a deviation carry `allowed: "<id>"`;
`tests/golden_review.rs` compares them against Node run on the input the Rust port actually reads
and counts how many would differ on the original input.

## D1 — OpenAI request shapes are not read (user decision 12-10, plan.md §6.1)

Only Anthropic `/v1/messages` and Gemini native bodies are reviewed; `/v1/chat/completions`,
`/v1/responses` and responses-ws are removed from vm2. The Responses-only fields and item types are
therefore not read anywhere in this crate:

| Node location | Node behaviour | Rust |
|---|---|---|
| policy-document.mjs:83, policy-document-v2.mjs:553 | `instructions` string → client instructions | ignored |
| policy-document.mjs:39-40, :137-154; policy-document-v2.mjs:587-605 | `input` string/array counts as an envelope and becomes user turns (`input_text`, roleless items, nested message items) | ignored (`messages`, `contents`, `prompt`, `query`, `q`, `queries` still decide the envelope) |
| distill-detect.mjs:107-110 (`systemText`) | `instructions` is the system text when there is no `system` | ignored |
| distill-detect.mjs:124-147 (`responsesInputTexts`, `userTexts`) | `input` items are user texts for distill and the refusal fingerprint | ignored |
| distill-detect.mjs:169 (`messageCount`) | `input != null` counts as one message | not counted |
| refusal-guard.mjs:332 (`refusalAttachments`) | walks `input` items for attachments | walks `messages` only |
| refusal-similarity.mjs:160 (`userTexts`) | adds `responsesInputTexts(body.input)` | ignored |
| shadow-distill-source.mjs:34-38, :48-51, :97-101 | `input` user items, `instructions`, `input` items projected | ignored (OpenAI Chat `tool_calls` / `role:"tool"` inside `messages` are still projected exactly like Node) |

Kept on purpose:

- `isOpenaiPlatformModel` (distill-detect.mjs:183) is unchanged: it only looks at the model name,
  and with GPT gone it simply never matches a served model.
- The two sensitive-data scanners (`scanPopulationRequest`, `scanCaptureRequest`) walk the whole
  body generically, including any `input` / `instructions` a client sends; a guard must not get
  narrower.
- Session-title recognition keeps its "`input`/`instructions`/`prompt`/`suffix` present ⇒ not a
  title request" check.

R1b additions with the same rule (not read): policy-shadow-context.mjs:52 `shadowToolOrigins` over
`source.input` items; case-features.mjs:29 `TEST14_OPENAI_INBOUND` (the OpenAI Chat fixture of a
test-only module) is not ported. `extractCaseFeatures` still reads `tool_choice.function.name` /
`tools[].function.name` generically, like Node.

Effect: a Claude or Gemini request that also carries Responses fields gets the document,
fingerprint and distill verdict of the same request without those fields. In the committed
goldens 120 such cases (480 in the 4× fuzz run) all differ from Node-on-the-original and all
equal Node-on-the-stripped-body.

## D2 — JEV verdict cache: in-flight merging and a long pass cache (user-approved 12-10)

`jev::cache` (Node jev-intercept.mjs:377-402 `storeCachedVerdict`, :1256 `cachedVerdict`,
:1452-1461 key + replay, :1525 store):

| | Node | Rust |
|---|---|---|
| concurrent identical calls (same lane, same full key) | each calls the judge | one shared call; followers await it (`Source::Merged`) |
| a client aborts | its own call is cancelled | the shared call keeps running for the others; cancelled only when every waiter has left |
| judge failure / unavailable / parse failure / review_incomplete | not cached | not cached; delivered to every current waiter |
| pass verdict | cached `dedup_sec` (default 60 s) in a 1024-entry LRU | cached 3600 s (configurable, independent of `dedup_sec`) in a 20,000-entry LRU |
| block verdict | `dedup_sec`, 1024 LRU, rows reaped after 1 h | unchanged |
| lanes | `verdictCache` / `shadowVerdictCache` | `LaneCaches::{authoritative, observation}`; never merged |
| stored key | full key string (incl. document text) | SHA-256 of the key; no document text |

The key string itself is Node's (`jev::verdict_cache_key`, golden `cache_keys`). Tests:
`tests/jev_cache_health.rs`.

Consequence: a pass is replayed for up to an hour instead of a minute, so a change to the
judge's answer for the same document and questions takes up to an hour to show for passes (a
config change that alters questions, threshold, model or URL changes the key and is immediate).

## D3 — Per-judge-key health statistics (new, user-approved 12-10)

`jev::health::JudgeHealth`: per configured target (Node `jevKeyId` = `url\0key`), masked label
(host + at most the last 4 key characters) and the 12-hex key fingerprint Node already logs; state
`ok | retired | host_error_recent`, retired reason/time, last success, last error time + class
(`http_<status>` / `network` / `timeout` / `parse`), rolling 15/60-minute success/failure counts
with p50/p90 latency (nearest rank, bounded ring of 4096 attempts), in-flight count. Memory only.

Retirement keeps Node's semantics exactly: 401/429/529 on a key-bearing target in the
authoritative lane retires it; only a config save that touches `api_keys`/`api_key` re-arms
(`configure(…, api_keys_changed = true)` ↔ `rearmJevKeys`); no automatic recovery. Nothing in Node
corresponds to the statistics; they change no decision.

## D4 — Malformed classifier tool schemas do not throw (request-purpose.mjs:29-38)

`isClassifyResultContract` (inside `classifyClaudeRequestPurpose`) reads `body.tools?.find(…)` and
`schema.required?.includes(…)`. When a client sends a truthy non-array `tools` or a `required` that
is neither array nor string, Node throws a `TypeError`, which handle-protocol.mjs:2238 does not
catch (the request fails with a 500). `request_purpose::classify_claude_request_purpose` treats
such a body as "not the classify_result contract" (no auto-mode context), so it is reviewed like
any other request. Well-formed bodies give identical results (golden `r1b_purpose`, 800 cases).

## D5 — Regex step budget (catastrophic backtracking) instead of hanging

V8 has no step limit: a rule such as `(a+)+b` against a long run of `a` keeps the single Node
thread busy for minutes, stalling every request. `vm2-jscompat::regexp` counts steps per search
(executed instructions + characters scanned by single-character loops). Inside
`with_step_limit(RULE_STEP_LIMIT, …)` a search that exceeds
`5,000,000 + 10,000 × input length` steps stops, reports no match, makes every later search in
that scope fail, and the scope returns `StepLimitExceeded`. The orchestrator (R5) must run each
request's regex work (hard rules, distill patterns, sensitive scanners, document construction)
inside one scope and map `Err(StepLimitExceeded)` to Node's "review unavailable" response
(`unavailablePrimary`, intercept-gate.mjs:962): not passed, not punished, retry later.

Why that budget: measured with `tests/regex_steps.rs` (`rule_steps`) over 40 synthetic Claude
Code requests of 1k–1M units (prepared document and raw JSON), the largest single search took
199,020 steps (a distill pattern over 1.5M units, 0.13 steps/unit); the highest rate on inputs of
≥ 1000 units was 31.4 steps/unit (a production hard rule on a 4.3k text) and the most steps on a
short input (< 1000 units) 28,984. Production rules were measured locally (35 sources: 26 hard
rules + 1 custom pattern + 7 distill patterns + contest pattern), counts only. The budget is
173× the largest short search and 319× the highest per-unit rate, and ≥ 25× the largest search
seen even at the 1.5M length (where the per-unit term alone is 15 billion). On the corpus it
never trips (asserted). A 1 MB input gets ~10 billion steps (several seconds) before it trips: the
budget only stops real runaway backtracking.

Without a scope there is no limit (V8 behaviour); `Regex::try_exec_at` / `try_find_all` take an
explicit budget for callers outside the review.

## D6 — Shipped JEV texts are loaded at runtime, `VM2_POLICY_MODE` is read once (R4)

`jev::builtins::JevBuiltins` (jev-intercept.mjs:105-276 `HARD_POLICY_RULES`, `SAFETY_INSTRUCTION`,
`LEGACY_*`, `POLICY_QUESTION_BANK`, :1371 tool-evidence question, :1409 window notice;
policy-document.mjs `POLICY_SOURCE_INSTRUCTION`; policy-shadow-hajimi.mjs `SYSTEM_PROMPT`):

| | Node | Rust |
|---|---|---|
| where the question bank and safety sentences live | string literals in the module | a JSON file read at startup (`JevBuiltins::from_value`); nothing compiled in |
| `process.env.VM2_POLICY_MODE` in `normalizeJevConfig` | read on every call | read once (`with_process_env`); a change needs a restart (Node only changes it on restart too, since it is a process env) |

Same bytes on the wire and in the panel for the same texts (goldens `jev_config` use a synthetic
builtins file and Node with the same texts swapped in by a load hook, `tests/golden/gen/jev_node.mjs`).
Integration must export the live texts once (never committed) and point the binary at the file.

`readJevConfig` cannot fall back to the raw defaults on a throwing reader (a Rust reader returns a
value); `normalizeJevConfig(null)` is identical to `normalizeJevConfig(defaultJevConfig())`, the
only difference being Node's catch path returning the *un-normalized* defaults (no `questions`),
which no caller relies on.

## D7 — Judge HTTP transport details (R4, `jev::http::ReqwestTransport`)

Node calls the judge with the global `fetch` (undici). Same request line, same body bytes, same
`content-type` / `authorization` / `accept` / `accept-language` / `sec-fetch-mode` /
`user-agent` headers and `content-length` (wire golden `jev_wire`, 14 scenarios against a fake
server). Differences that cannot be seen in a decision:

| | Node (undici) | Rust (reqwest) |
|---|---|---|
| `accept-encoding` | `gzip, deflate` (undici decodes) | not sent (no decompression compiled in; the judge answers identity) |
| redirects | followed | not followed (the judge never redirects; a 3xx is a non-2xx answer → host skipped) |
| connection | keep-alive pool per origin | keep-alive pool, HTTP/1.1 only, no env proxy (undici's `fetch` ignores `HTTP_PROXY` too) |
| timeout | `AbortSignal.timeout(timeout_ms)` over the call and `response.json()` | `timeout_at` over headers, then over the body, from the same deadline |
| body read failing after 2xx headers | `response.json()` rejects → host error (key kept) | `JudgeReply::BodyFailed` → host error (key kept); usage row keeps the 2xx status and outcome `invalid_response`, as Node |

## D8 — One shared judge call per identical review, and its usage rows (R4)

Single flight (D2) means a review that N clients request at the same moment makes one judge call:
**one** `jev_usage_events` row per HTTP attempt instead of N, and the key cursor advances once
instead of N times. Everything else per caller is Node's: each caller gets its own verdict
object built from the shared answer (its own `fail_open`, `policyAudit`, `reviewedDocument`).
A call carrying an abort signal (`policy_signal`: the shadow/background lanes) never joins or
leads a shared flight, so its abort cannot end another caller's review.

When every waiter of a shared call has gone, the call is dropped mid-request; its usage row is
still written once, with outcome `aborted` (Node writes `aborted` only when its own parent signal
fired; a dropped Rust future is the same situation).

Retirement keeps Node's process-wide `retiredJevKeys` semantics exactly, including that ids of
targets no longer configured stay retired until a key save lists them again (`rearmJevKeys`
only clears ids still configured). There is no time-based or success-based recovery (user
12-10: not approved).

## D9 — Hajimi shadow runner (R4, `jev::hajimi`; off on live)

Request body, result objects, sampling and the jsonl line are Node's (golden `jev_hajimi`). The
runner is a counter pair instead of Node's promise queue: at most `max_concurrency` judge calls
run and `max_queue` wait, a job beyond that is dropped with a `shadow_busy` line exactly like
Node; a waiting job polls every 20 ms for a free slot instead of being woken by a finishing one,
so queued work may start up to 20 ms later. Hajimi is off in production (intercept-gate.mjs:1025;
only refusal-evidence.mjs replays still call `judgeWithHajimi` when `hajimi.json` enables it).

## No other deviations

Everything else is ported to produce the same bytes as Node, including V8 quirks:

- V8 RegExp semantics are reproduced by `vm2-jscompat::regexp` (Annex B syntax, UTF-16 code-unit
  matching, JS `\s`/`\w`/`\b`, spec case folding, variable-length lookbehind, `(?i:)` modifiers,
  V8's `u`-mode search that can stop inside a surrogate pair, V8's search-based `split`).
- `Buffer.from(s, 'base64')` reads each UTF-16 unit as its low byte (so `中` is `-`).
- `refusalFingerprint` hashes the doubled prompt text when Node passes the same object as
  `inbound` and `body` (callers must pass the same `Option<&Value>` twice in that case).
- `boundedPolicyDocument` keeps the 2.0.148.2 incremental length bookkeeping, which is
  byte-identical to the older re-serializing version.

## Not ported on purpose (no live caller, no output)

- policy-incremental.mjs `observeIncrementalShadow` (request-path observer: queue, runner,
  sampling, jsonl writing) has had no caller since 1.4.236.1 ("remove shadow review"). Its
  window/memory algorithm is ported (`incremental::IncrementalMemory`, golden
  `r1b_conversations`), the background job and the jsonl line are not.
- `readIncrementalConfig` / `appendShadowLine` (file I/O, mtime cache, 0600 files, pruning): left
  to the orchestrator; `normalize_incremental_config` gives the same config object.
- refusal-similarity.mjs `refusalUserDocumentCache` / `historyPrefixIntact` (the "session-prefix
  cache"): only fed by `peekInterceptSession` (cache-prefix.mjs:559), whose `intercept` snapshot is
  written by `prepareCachePrefix` but read only through `runProtocolIntercept({interceptSession})`,
  and intercept-gate.mjs never reads `interceptSession`. It cannot change an output in 2.0.148.2
  and is pure memoization when it is used (prefix parts are the same normalized texts the uncached
  walk produces). Not implemented.
- request-purpose.mjs `prepareClassifierBody` (:208): outbound body transform (model policy,
  Messages normalisation, cache-control validation) — dataplane package (D2).

## Known V8 anomaly not reproduced (not a Rust choice)

Second shape (12-11, seed-33 regex fuzz): V8 (Node 24.22.3, fresh process) treats a lazy optional
case-folded class inside an `(?i:…)` modifier group as if the `i` did not apply to the class:
`/(?i:[A-Z]??)$/` on `"a"` matches the empty string at 1 (spec and this engine: `"a"` at 0),
`/(?i:[A-Z]??)?/g` on `"ia"` yields only empty matches, while `/(?:[A-Z]??)$/i` behaves per spec.
Same scope as below (modifier groups, absent from review code and all 35 production rule sources);
12 of 131,597 checks in that run, identical before and after the R1b engine changes.

First shape:

In one 488k-check regex fuzz run V8 returned a different first match for
`/\s?(?i:x|[a-]{0,2}?b)?|/` on `"Babc"` (`""` at 0 instead of `"B"`) after thousands of other
regexes had been compiled in the same process (bisection: ≥ ~4000 unrelated `new RegExp` calls
trigger it, 2000 do not). In a fresh process V8 (interpreter, native, tier-up off) returns `"B"`,
which is what the spec and this engine give. It needs an ES2025 `(?i:…)` modifier group around an
alternation in a non-`i` regex; neither the review code nor the 35 production rule sources use
modifier groups. Not reproduced on purpose.
