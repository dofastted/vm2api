# Gemini panel evidence and scheduling status

The account view separates authorization/account checks, quota admission, recent inference evidence, and request counts. A successful account check or model discovery is not an inference test. This feature makes no additional model calls and does not change scheduling policy or operator switches.

## Status priority

Manual off takes precedence, followed by authorization/license/proxy/configuration blockers, all-model quota exhaustion, health cooldown/circuit restrictions, then inference evidence. Partial model exhaustion is a secondary notice; other models remain usable. A quota group has its own filter/count and does not count as a permanent credential failure.

`quota_status` evaluates policy-enabled account models with the same resolver, catalog and `evaluateGeminiQuota` used for inference. Disabled third-party models are excluded. This is an account-level view; per-request API Key/tenant/model scopes still apply independently. A refresh or elapsed reset restores the projected state without toggling `schedulable`.

Unknown values and expired windows are not zero balances. Every supplied applicable window must be current and known before a model is advertised as having available quota; one known window cannot hide another unknown window. Unknown quota does not itself block admission. Snapshot timestamps older than one hour (the maximum configured check interval), or a failed account check, are marked stale; stale positive readings are not advertised as fresh available quota. An existing zero restriction still follows the scheduler's last-known admission rule until its reset or a new reading, and is explicitly marked as stale. The 5H/7D bars show the most constrained current window's *used* fraction, not account-wide exhaustion. Expired windows and explicitly stale/unknown snapshots do not draw percentage bars. Other current windows remain visible when only part of the account data is unknown; partial/unknown/stale notices appear in the visible card body at every card size.

## Completion evidence

The scheduler records a business completion only after protocol/tool validation and normal terminal output. It excludes errors, cancellations, incomplete output, known plan-limit messages and local tool drain. Nonzero usage and HTTP 200 alone are insufficient. The evidence means a protocol-valid inference completed; it cannot establish that arbitrary text or tool arguments solved the user's task.

Native completion requires the protocol's successful terminal event: Anthropic needs a normal stop reason and `message_stop`; Responses needs `response.completed` with completed status; Chat needs a normal finish reason; Gemini needs `STOP`. A bare `[DONE]`, truncated stream or incomplete response does not establish success. This additional evidence state stays private and does not change the business response or scheduling decision.

SettingsRepo stores one latest success per environment under `gemini_inference_evidence:<id>`; SQLite and PostgreSQL use the existing settings schema, with no migration. The record contains model, source, completion time and an internal binding digest, never text, tool arguments, tokens or credentials. Failures do not erase prior successes. Settings failures do not fail or retry the business request.

Business evidence is valid for 24 hours. An expired record remains available as explicitly historical evidence. The binding includes a separately persisted host business-evidence generation, authorization identity, payload version, environment, owner, and actual proxy endpoint. Ordinary account refresh, model discovery and concurrency changes do not rotate that generation; reauthorization and identity or proxy changes do. Random generations invalidate even same-second changes. Existing environments receive a generation once during loading; restart alone does not invalidate it. Binding changes hide the old identity's evidence; in-flight requests retain their original binding. Only model/source/timestamps/validity are projected to the panel. Existing host-test evidence stays separate and retains its existing host lifecycle rules.

The host persists only the last egress fingerprint, never its URL or credentials, alongside that generation. The shared runtime-proxy update path detects same-ID endpoint or egress-option changes across restarts, including changes observed by refresh and inference. Returning to an earlier endpoint cannot revive old evidence; stale in-flight snapshots cannot overwrite a newer authorization binding.

Deploy the Python host with the control-plane/frontend changes. An older host without `inference_binding` cannot produce persistent business evidence; it continues to show existing host evidence or pending. Do not fabricate proofs from historical billing.

## Counters

Daemon physical slot statistics prefer worker 0.5.7 `total_active_slots`/`total_idle_slots` and fall back to legacy names only when the new fields are absent. Zero is valid; missing, boolean, negative or malformed readings remain unknown. An unknown shard makes the corresponding total unknown.

Account cards show active control-plane inference requests versus the configured account concurrency limit. This includes native direct-worker and host fallback requests and bounded retries, not external direct-worker calls, physical worker slots or queue lengths. The separate worker maintenance view shows physical busy/idle slots. Claude seat-stream updates cannot zero Gemini counts; missing counts/queue information render as unknown.

## Verification

Regression fixtures cover modern/legacy worker health, explicit zero/unknown totals, unrelated seat streams, quota model-policy filtering and refresh, private panel projection, identity/proxy/owner changes, same-second and cross-restart proxy round trips, expiry, SQLite store restart, native/host-path business completion, incomplete native terminals, mixed known/unknown quota windows, visible notices at medium/large card sizes, and failure cleanup. The worker-field and seat-stream regressions fail on the original implementation. No production deployment or billable probe is part of these checks.
