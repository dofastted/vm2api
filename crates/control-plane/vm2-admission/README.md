# vm2-admission

Claude client admission for the vm2 Rust rewrite (plan R6). Separate crate for now; to be folded into
`vm2-review::admission`. Only the Anthropic Messages entry (`/v1/messages`, `/v1/messages/count_tokens`).

| Module | Node source it ports |
|---|---|
| `classify` | `identity/claude-code-only.mjs` (whole file except the error/policy helpers) |
| `system` | `identity/crs-persona.mjs` `eachSystemText`, `systemToText`, `hasOhMyPiIdentity`, `looksLikeOhMyPiSystem`, `looksLikeOfficialClaudeSystem`, `inboundHasOpenAIToolShape`, `isOfficialClaudeCodeTraffic`, `isProxiedOfficialClaudeCode`, security-monitor prompt; `identity/official-claude-ua.mjs` |
| `user_id` | `identity/identity-rewrite.mjs` `parseUserId`; `identity/official-cc-verifier.mjs` `parseStrictOfficialUserId` |
| `relay` | `identity/client-admission-relay.mjs` (HMAC, 180 s window, nonce store) |
| `policy` | `claudeClientPolicy`, `routingWithPoolClientPolicy`, `admin/key-scope.mjs` `poolClientPolicyFromRequest` (snapshot trait) |
| `blocked` | `identity/blocked-clients.mjs` |
| `errors` | `claudeCodeOnlyError`, `blockedClientError` (`core/errors.mjs` `makeError` shape) |
| `gate` | `admitClaudeClient`; call sites `protocol/handle-protocol.mjs:1826-1900`, `protocol/user-count-tokens.mjs:450-505`; `detectInboundPlatform`, `pinnedVmIdFromRequest` |
| `headers`, `js`, `patterns` | Node header folding; the JS string/regex semantics the checks rely on |

## Wiring (data plane)

1. Read the raw body; `relay::body_digest(&bytes)` before parsing.
2. `NodeHeaders::from_header_map(&parts.headers)`.
3. Routing snapshot -> `AdmissionRouting::from_routing`; pool override via `policy::pool_client_policy(is_master, key.vm_pool_id, &snapshot)`.
4. Messages: `MessagesAdmission::evaluate(..)` -> `log()` into the access log -> `desktop_probe_ack()` (reply `gate::desktop_probe_response`) -> key model check -> `claude_code_only_rejection(request_id, || is_health_shape(..))` -> `gate::blocked_client_rejection`.
5. count_tokens (after body/model/Gemini checks): `gate::count_tokens_rejection` -> `gate::blocked_client_rejection`.

One `RelayVerifier` per process (shared by both endpoints); secret from `relay::secret_from_env()` at startup.

## Golden tests

Generators in `tests/golden/gen/*.mjs` call the Node functions on synthetic inputs (the shared Sub2/vm2
fixtures `test/fixtures/client-admission*.json` plus generated mutations); see each file's header for the
command. `e2e.mjs` drives Node's real `handleProtocol` / `handleUserCountTokens` with pool policies in a
throw-away PostgreSQL schema (`VM2API_TEST_PG_URL`). Differences: `DIFFERENCES.md`.
