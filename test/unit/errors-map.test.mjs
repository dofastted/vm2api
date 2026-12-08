import test from 'node:test'
import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import {
  mapUpstreamError,
  passthroughUpstreamError,
  rewriteClient503To429,
  rewritePoolErrorForClient,
  classify503Subcategory,
  poolErrorKind,
  retryAfterSeconds,
  isWrapConnectionError,
  isUsagePolicyErrorMessage,
  isThirdPartyClientMessage,
  makePolicyBlockError,
  makeDistillBlockError,
  makeRefusalGuardError,
  POLICY_BLOCK_STATUS,
  isAssistantMessageBody,
  isCompleteAssistantMessage,
  isIncompleteAssistantMessage,
  finalizeAssembledAssistantHop,
  mergeAssembledAssistantHop,
  sanitizeErrorToken,
  sanitizeErrorDetailsForLog,
  resolveLoggedErrorCode,
  extractErrorLogFields,
  extractCragLicenseCode,
  isCragLicenseInvalidResult,
  sanitizeClientLicenseInvalidError,
  sanitizeUpstreamTransportErrorMessage,
  CLIENT_OVERLOAD_429_MESSAGE,
  CLIENT_POOL_BUSY_MESSAGE,
  CLIENT_POOL_UNAVAILABLE_MESSAGE,
} from '../../src/lib/core/errors.mjs'

test('an empty pool is a 503 "no available account", never a load message', () => {
  const mapped = mapUpstreamError(503, {
    error: { type: 'api_error', code: 'account_pool_exhausted', message: 'No eligible Claude accounts remain' },
  })
  assert.equal(mapped.status, 503)
  assert.equal(mapped.body.error.code, 'pool_unavailable')
  assert.equal(mapped.body.error.message, CLIENT_POOL_UNAVAILABLE_MESSAGE)
  assert.equal(mapped.body.error.details, undefined)
})

test('CRAG host quota rejections stay distinct permission errors', () => {
  for (const code of ['license_crag_host_over_quota', 'license_crag_host_usage_unverified']) {
    const error = { type: 'permission_error', code, message: 'CRAG host capacity check failed' }
    const result = rewritePoolErrorForClient(mapUpstreamError(403, { error }))
    assert.equal(result.status, 403)
    assert.deepEqual(result.body.error, error)
  }
})

test('real capacity exhaustion and queue timeout are a 529 overloaded_error with retry-after', () => {
  for (const code of ['pool_overloaded', 'pool_wait_queue_full', 'pool_queue_timeout']) {
    const mapped = mapUpstreamError(529, { error: { type: 'overloaded_error', code, message: 'busy' } })
    assert.equal(mapped.status, 529, code)
    assert.equal(mapped.body.error.type, 'overloaded_error', code)
    assert.equal(mapped.body.error.code, 'pool_overloaded', code)
    assert.equal(mapped.body.error.message, CLIENT_POOL_BUSY_MESSAGE, code)
    assert.ok(mapped.retryAfterSec >= 1, code)
    assert.equal(poolErrorKind(code), 'overloaded', code)
  }
})

test('api pool empty message is not leaked to the client', () => {
  const mapped = mapUpstreamError(503, {
    error: { type: 'api_error', code: 'api_pool_exhausted', message: 'no ready api key for this model' },
  })
  assert.equal(mapped.body.error.code, 'pool_unavailable')
  assert.doesNotMatch(mapped.body.error.message, /no ready api|eligible/i)
})

test('rewritePoolErrorForClient strips leftover pool details', () => {
  const rewritten = rewritePoolErrorForClient({
    status: 503,
    body: {
      error: {
        type: 'api_error',
        code: 'account_pool_exhausted',
        message: 'No eligible Claude accounts remain',
        details: { excluded_accounts: ['acc-1'], reason: 'no_eligible_accounts' },
      },
    },
  })
  assert.equal(rewritten.body.error.code, 'pool_unavailable')
  assert.equal(rewritten.body.error.details, undefined)
})

test('fable_requires_max remains a dedicated HTTP 429', () => {
  const mapped = mapUpstreamError(429, {
    type: 'error',
    error: {
      type: 'rate_limit_error',
      code: 'fable_requires_max',
      message: 'Fable requires an available Max account',
    },
  })
  const rewritten = rewritePoolErrorForClient(mapped)
  assert.equal(rewritten.status, 429)
  assert.equal(rewritten.body.error.type, 'rate_limit_error')
  assert.equal(rewritten.body.error.code, 'fable_requires_max')
  assert.equal(rewritten.body.error.message, 'Fable requires an available Max account')
})

test('daily_session_limit remains a dedicated HTTP 429 without upstream_* details', () => {
  const rawBody = {
    type: 'error',
    error: {
      type: 'rate_limit_error',
      code: 'daily_session_limit',
      message: 'Anthropic accounts have reached their daily new session limit; resets at 2026-12-02T00:00:00.000Z',
    },
  }
  const mapped = mapUpstreamError(429, rawBody, { 'retry-after': '120' })
  const rewritten = rewritePoolErrorForClient(mapped, rawBody)
  assert.equal(rewritten.status, 429)
  assert.equal(rewritten.retryAfterSec, 120)
  assert.equal(rewritten.body.error.type, 'rate_limit_error')
  assert.equal(rewritten.body.error.code, 'daily_session_limit')
  assert.equal(rewritten.body.error.message, rawBody.error.message)
  assert.equal(rewritten.body.error.details, undefined)

  const withoutRetryAfter = mapUpstreamError(429, rawBody)
  assert.equal(withoutRetryAfter.status, 429)
  assert.equal(withoutRetryAfter.retryAfterSec, undefined)
  assert.equal(withoutRetryAfter.body.error.code, 'daily_session_limit')
  assert.equal(withoutRetryAfter.body.error.details, undefined)

  const strict = passthroughUpstreamError(429, rawBody, { 'retry-after': '90' })
  assert.equal(strict.status, 429)
  assert.equal(strict.retryAfterSec, 90)
  assert.equal(strict.body.error.code, 'daily_session_limit')
  assert.equal(strict.body.error.details, undefined)
})

test('incomplete upstream stream maps to 502, not api_error 500', () => {
  const mapped = mapUpstreamError(200, {
    type: 'error',
    error: {
      type: 'api_error',
      message: 'Upstream stream ended before a valid terminal event',
    },
  })
  assert.equal(mapped.status, 502)
  assert.equal(mapped.body.error.type, 'upstream_error')
  assert.match(mapped.body.error.message, /valid terminal event/)
})

test('successful Messages payload is not classified as Upstream error: message', () => {
  const body = { type: 'message', role: 'assistant', content: [] }
  assert.equal(isAssistantMessageBody(body), true)
  const mapped = mapUpstreamError(200, body)
  assert.doesNotMatch(String(mapped.body.error.message), /Upstream error: message/)
  assert.notEqual(mapped.body.error.details?.upstream_type, 'message')
})

test('thinking-only assistant is an envelope but not a complete message', () => {
  const thinkingOnly = {
    ok: true,
    terminalState: 'verified',
    body: {
      type: 'message',
      role: 'assistant',
      content: [{ type: 'thinking', thinking: '', signature: 'sig' }],
      stop_reason: null,
    },
  }
  assert.equal(isAssistantMessageBody(thinkingOnly.body), true)
  assert.equal(isCompleteAssistantMessage(thinkingOnly), false)
  assert.equal(isIncompleteAssistantMessage(thinkingOnly), true)
  const finalized = finalizeAssembledAssistantHop(thinkingOnly)
  assert.equal(finalized.ok, false)
  assert.equal(finalized.committed, false)
  assert.equal(finalized.terminalState, 'incomplete')
})

test('message_stop completes a hop that has no visible text', () => {
  const stopped = {
    ok: false,
    sawMessageStop: true,
    body: { type: 'message', role: 'assistant', content: [], stop_reason: null },
  }
  assert.equal(isCompleteAssistantMessage(stopped), true)
  assert.equal(finalizeAssembledAssistantHop(stopped).ok, true)
})

test('server_tool_use plus stop_reason is a complete assistant hop', () => {
  const complete = {
    ok: false,
    body: {
      type: 'message',
      role: 'assistant',
      content: [{ type: 'server_tool_use', id: 'srvtoolu_1', name: 'web_search', input: { query: 'news' } }],
      stop_reason: 'tool_use',
    },
  }
  assert.equal(isCompleteAssistantMessage(complete), true)
  assert.equal(finalizeAssembledAssistantHop(complete).ok, true)
})

test('text plus stop_reason is a complete assistant hop', () => {
  const complete = {
    ok: false,
    body: {
      type: 'message',
      role: 'assistant',
      content: [{ type: 'text', text: 'done' }],
      stop_reason: 'end_turn',
    },
  }
  assert.equal(isCompleteAssistantMessage(complete), true)
  assert.equal(finalizeAssembledAssistantHop(complete).ok, true)
})

test('ok text without stop_reason is finalized as incomplete', () => {
  const finalized = finalizeAssembledAssistantHop({
    ok: true,
    terminalState: 'verified',
    body: {
      type: 'message',
      role: 'assistant',
      content: [{ type: 'text', text: 'partial' }],
    },
  })
  assert.equal(finalized.ok, false)
  assert.equal(finalized.terminalState, 'incomplete')
})

test('finalize does not clear a committed partial hop', () => {
  const finalized = finalizeAssembledAssistantHop({
    ok: true,
    committed: true,
    terminalState: 'verified',
    body: {
      type: 'message',
      role: 'assistant',
      content: [{ type: 'text', text: 'partial' }],
    },
  })
  assert.equal(finalized.ok, false)
  assert.equal(finalized.committed, true)
  assert.equal(finalized.terminalState, 'incomplete')
})

test('client cancel is not rewritten when message_stop is missing', () => {
  const finalized = finalizeAssembledAssistantHop({
    ok: false,
    clientCancelled: true,
    terminalState: 'cancelled',
    committed: true,
    body: { type: 'message', role: 'assistant', content: [{ type: 'text', text: 'partial' }] },
  })
  assert.equal(finalized.clientCancelled, true)
  assert.equal(finalized.terminalState, 'cancelled')
  assert.equal(finalized.committed, true)
})

test('ok non-assistant envelope is finalized as incomplete', () => {
  const finalized = finalizeAssembledAssistantHop({
    ok: true,
    terminalState: 'verified',
    body: { output_text: 'assembled over an error', error: { message: 'upstream failed' } },
  })
  assert.equal(finalized.ok, false)
  assert.equal(finalized.terminalState, 'incomplete')
})

test('assembled message never overwrites a real SSE error', () => {
  const upstream = {
    ok: false,
    status: 200,
    terminalState: 'incomplete',
    body: {
      type: 'error',
      error: { type: 'api_error', message: 'provider error: API Error: 400 invalid cache ttl order' },
    },
  }
  const assembled = { type: 'message', role: 'assistant', content: [] }
  assert.equal(mergeAssembledAssistantHop(upstream, assembled), upstream)
})

test('incomplete_response maps to HTTP 502', () => {
  const mapped = mapUpstreamError(502, {
    error: {
      type: 'api_error',
      code: 'incomplete_response',
      message: 'Assistant hop ended without visible output or stop_reason',
    },
  })
  assert.equal(mapped.status, 502)
  assert.equal(mapped.body.error.code, 'incomplete_response')
})

test('kernel-reported failure codes reach the client as themselves', () => {
  for (const [code, status] of [
    ['upstream_network_error', 502],
    ['upstream_stream_interrupted', 502],
    ['upstream_empty_stream', 502],
    ['cli_error', 502],
    ['kernel_unavailable', 503],
    ['upstream_error', 502],
  ]) {
    const mapped = mapUpstreamError(200, { error: { type: 'api_error', code, message: 'cause' } })
    assert.equal(mapped.status, status, code)
    assert.equal(mapped.body.error.code, code)
  }
})

test('structured upstream causes outrank text heuristics and preserve actual HTTP status', () => {
  for (const [status, code, message] of [
    [502, 'upstream_network_error', 'Connection error.'],
    [500, 'upstream_error', 'fixture server failure'],
    [404, 'upstream_invalid_request', 'fixture missing model'],
    [504, 'upstream_timeout', 'upstream body read failed'],
  ]) {
    const mapped = mapUpstreamError(status, { error: { type: 'api_error', code, message } })
    assert.equal(mapped.status, status)
    assert.equal(mapped.body.error.code, code)
  }
})

test('wrap Connection error is not upstream', () => {
  assert.equal(isWrapConnectionError('provider error: provider error: Connection error.'), true)
  const mapped = mapUpstreamError(200, {
    type: 'error',
    error: { type: 'api_error', message: 'provider error: provider error: Connection error.' },
  })
  assert.equal(mapped.status, 503)
  assert.equal(mapped.body.error.code, 'wrap_connection_error')
  assert.notEqual(mapped.body.error.type, 'upstream_error')
})

test('Claude Code AUP API Error is a non-retryable 400 policy rejection, not a login error', () => {
  const msg =
    'provider error: provider error: API Error: Claude Code is unable to respond to this request, which appears to violate our Usage Policy (https://www.anthropic.com/legal/aup). Try rephrasing the request'
  assert.equal(isUsagePolicyErrorMessage(msg), true)
  for (const status of [400, 502]) {
    const mapped = mapUpstreamError(status, {
      type: 'error',
      error: { type: 'api_error', message: msg },
    })
    assert.equal(mapped.status, 400)
    assert.equal(mapped.body.error.code, 'refusal_guard')
    assert.equal(mapped.body.error.type, 'policy_blocked')
    assert.notEqual(mapped.body.error.code, 'content_filter_refusal')
    assert.notEqual(mapped.body.error.code, 'upstream_invalid_request')
  }
})

test('third-party extra-usage 400 and 503 are non-retryable third_party_client errors, not refusals', () => {
  const msg =
    'HTTP 400: Third-party apps now draw from your extra usage, not your plan limits. Claim it at claude.ai/settings/usage.'
  assert.equal(isUsagePolicyErrorMessage(msg), false)
  assert.equal(isThirdPartyClientMessage(msg), true)
  assert.equal(isThirdPartyClientMessage('400 no third-party apps allowed on subscription'), true)
  assert.equal(isThirdPartyClientMessage('Extra usage required for this model'), false)
  assert.equal(isUsagePolicyErrorMessage('Extra usage required for this model'), false)
  for (const status of [400, 503]) {
    const mapped = mapUpstreamError(status, {
      type: 'error',
      error: { type: 'invalid_request_error', code: 'upstream_invalid_request', message: msg },
    })
    assert.equal(mapped.status, 400)
    assert.equal(mapped.body.error.code, 'third_party_client')
    assert.equal(mapped.body.error.type, 'invalid_request_error')
    assert.equal(mapped.body.error.details.retryable, false)
    assert.equal(mapped.body.error.details.upstream_status, status)
    assert.match(mapped.body.error.details.upstream_message, /Third-party apps now draw from/)
    assert.match(mapped.body.error.message, /第三方客户端/)
    assert.doesNotMatch(mapped.body.error.message, /改用|换用|渠道/)
    assert.doesNotMatch(mapped.body.error.message, /usage policy/i)
  }
})

test('real authentication failures keep their HTTP status and are not policy refusals', () => {
  const policyText =
    'Claude Code is unable to respond to this request, which appears to violate our Usage Policy (https://www.anthropic.com/legal/aup).'
  for (const status of [401, 403]) {
    const mapped = mapUpstreamError(status, {
      error: { type: 'authentication_error', message: status === 401 ? policyText : 'Expired OAuth credentials' },
    })
    assert.equal(mapped.status, status)
    assert.equal(mapped.body.error.code, 'upstream_auth_error')
    assert.notEqual(mapped.body.error.code, 'refusal_guard')
  }
})

test('mapping an existing refusal error retains its block kind and safe device source', () => {
  for (const blockedBy of ['exact', 'similar', 'device']) {
    const original = makeRefusalGuardError({
      requestId: 'current',
      blockedBy,
      sourceRequestId: '36e239bf-7e70-4a79-80fd-c8a717ff464b',
    })
    assert.deepEqual(mapUpstreamError(original.status, original.body), original)
  }
})

test('kernel slot_busy on the last hop is pool capacity: 529 with Retry-After', () => {
  const mapped = mapUpstreamError(503, {
    type: 'error',
    error: { type: 'worker_error', code: 'slot_busy', message: 'rust kernel has no free slot' },
  })
  assert.equal(mapped.status, 529)
  assert.equal(mapped.body.error.type, 'overloaded_error')
  assert.equal(mapped.body.error.code, 'pool_overloaded')
  assert.ok(mapped.retryAfterSec >= 1)
})

test('managed CRAG queue rejections stay 529 but name the local kernel queue (#1213)', () => {
  for (const [message, reason] of [
    ['runtime queue timeout', 'runtime_queue_timeout'],
    ['runtime queue is full', 'runtime_queue_full'],
  ]) {
    const mapped = mapUpstreamError(504, {
      type: 'error',
      error: { type: 'timeout_error', code: 'slot_busy', message },
    })
    assert.equal(mapped.status, 529)
    assert.equal(mapped.body.error.code, 'pool_overloaded')
    assert.deepEqual(mapped.body.error.details, { source: 'local_kernel_queue', reason })
  }
  const plain = mapUpstreamError(503, {
    type: 'error',
    error: { type: 'worker_error', code: 'slot_busy', message: 'rust kernel has no free slot' },
  })
  assert.equal(plain.body.error.details, undefined)
})

test('upstream 429 / 529 hand their Retry-After to the client; 529 always has one', () => {
  const limited = mapUpstreamError(
    429,
    { type: 'error', error: { type: 'rate_limit_error', message: 'slow down' } },
    { 'retry-after': '17' },
  )
  assert.equal(limited.status, 429)
  assert.equal(limited.retryAfterSec, 17)
  const bare = mapUpstreamError(429, { type: 'error', error: { type: 'rate_limit_error', message: 'slow down' } })
  assert.equal(bare.retryAfterSec, undefined)
  const overloaded = mapUpstreamError(529, { type: 'error', error: { type: 'overloaded_error', message: 'busy' } })
  assert.equal(overloaded.status, 529)
  assert.equal(overloaded.retryAfterSec, 1)
})

test('tool continuation conflicts and expiry retain their native client status', () => {
  for (const [status, message] of [
    [409, 'tool_result replayed'],
    [410, 'tool continuation expired'],
  ]) {
    const mapped = mapUpstreamError(status, { error: { type: 'invalid_request_error', message } })
    assert.equal(mapped.status, status)
    assert.equal(mapped.body.error.type, 'invalid_request_error')
    assert.equal(mapped.body.error.details.upstream_status, status)
  }
})

test('a terminal upstream verdict survives the relay so clients stop retrying (#1215)', () => {
  // respond.mjs turns `details.retryable === false` into `x-should-retry: false`.
  // The relay used to rebuild `details` from scratch, so the kernel's own verdict
  // never reached the client and SDKs retried an expired continuation for hours.
  const flagged = mapUpstreamError(410, {
    error: {
      type: 'invalid_request_error',
      code: 'tool_turn_expired',
      message: 'tool turn expired',
      details: { retryable: false },
    },
  })
  assert.equal(flagged.status, 410)
  assert.equal(flagged.body.error.details.retryable, false)
  assert.equal(flagged.body.error.details.upstream_status, 410)

  // 410 Gone is terminal on its own: a continuation the kernel reports as gone
  // never comes back, so the hint holds even when the body omits the flag.
  for (const body of [
    { error: { type: 'invalid_request_error', message: 'MCP continuation is no longer available' } },
    { error: { message: 'MCP continuation is no longer available' } },
  ]) {
    const bare = mapUpstreamError(410, body)
    assert.equal(bare.status, 410)
    assert.equal(bare.body.error.details.retryable, false)
  }

  // A 409 conflict is not declared terminal by the panel, but an explicit
  // upstream flag on one is still carried through.
  const conflict = mapUpstreamError(409, { error: { type: 'invalid_request_error', message: 'tool_result replayed' } })
  assert.equal(conflict.status, 409)
  assert.equal(conflict.body.error.details.retryable, undefined)
  const flaggedConflict = mapUpstreamError(409, {
    error: { type: 'invalid_request_error', message: 'tool_result replayed', details: { retryable: false } },
  })
  assert.equal(flaggedConflict.body.error.details.retryable, false)

  // The one 409 that is terminal on its own: CRAG says this submission's partial
  // output cannot be replayed. The type alone carries the verdict, so the hint
  // holds without a message or an explicit flag (#1518).
  for (const body of [
    {
      error: {
        type: 'partial_provider_output_nonretryable',
        message: 'Provider output for this continuation was interrupted and cannot be replayed.',
      },
    },
    { error: { type: 'partial_provider_output_nonretryable' } },
    {
      error: {
        type: 'refused_continuation_conflict',
        message:
          'This tool continuation received a refusal. Repeat the exact submission to retrieve it, or include the refusal as an assistant message and ask a separate user turn.',
      },
    },
    {
      error: {
        type: 'tool_continuation_account_changed',
        message: 'This tool continuation was already submitted under a different provider account',
      },
    },
  ]) {
    const nonretryable = mapUpstreamError(409, body)
    assert.equal(nonretryable.status, 409)
    assert.equal(nonretryable.body.error.details.retryable, false)
  }

  // Safe diagnostic metadata from CRAG's partial-continuation 409 is preserved
  // while unknown/nested fields are dropped and retryable stays false.
  const detailedPartial = mapUpstreamError(409, {
    error: {
      type: 'partial_provider_output_nonretryable',
      message:
        'Provider output for this continuation was interrupted and cannot be replayed immediately. Wait 20s before retrying.',
      details: {
        retryable: true,
        prior_reason: 'client_cancelled',
        interrupted_at: 1795495209,
        retry_after_sec: 20,
        recovery_attempts: 1,
        max_recoveries: 2,
        recovery_exhausted: false,
        internal_secret: 'must_not_leak',
        nested: { nope: true },
      },
    },
  })
  assert.equal(detailedPartial.status, 409)
  assert.equal(detailedPartial.body.error.details.retryable, false)
  assert.equal(detailedPartial.body.error.details.prior_reason, 'client_cancelled')
  assert.equal(detailedPartial.body.error.details.interrupted_at, 1795495209)
  assert.equal(detailedPartial.body.error.details.retry_after_sec, 20)
  assert.equal(detailedPartial.body.error.details.recovery_attempts, 1)
  assert.equal(detailedPartial.body.error.details.max_recoveries, 2)
  assert.equal(detailedPartial.body.error.details.recovery_exhausted, false)
  assert.equal(detailedPartial.body.error.details.internal_secret, undefined)
  assert.equal(detailedPartial.body.error.details.nested, undefined)

  // Capacity errors keep the panel's own Retry-After policy: a client must still
  // retry a 429/529, so no terminal hint is attached there.
  const limited = mapUpstreamError(429, {
    error: { type: 'rate_limit_error', message: 'slow down', details: { retryable: false } },
  })
  assert.equal(limited.status, 429)
  assert.equal(limited.body.error.details.retryable, undefined)
  const overloaded = mapUpstreamError(529, {
    error: { type: 'overloaded_error', message: 'busy', details: { retryable: false } },
  })
  assert.equal(overloaded.body.error.details.retryable, undefined)
})

test('retryAfterSeconds reads delta seconds and HTTP dates', () => {
  const now = Date.parse('2026-10-06T00:00:00Z')
  assert.equal(retryAfterSeconds('2.2', now), 3)
  assert.equal(retryAfterSeconds('Tue, 06 Oct 2026 00:00:30 GMT', now), 30)
  assert.equal(retryAfterSeconds('0', now), null)
  assert.equal(retryAfterSeconds('', now), null)
  assert.equal(retryAfterSeconds('soon', now), null)
})

test('pool-wide cooldowns: 529 overload cooldown is capacity, 429 cooldown is a 429', () => {
  const capacity = rewritePoolErrorForClient(null, { error: { code: 'pool_overload_cooldown' } })
  assert.equal(capacity.status, 529)
  assert.equal(capacity.body.error.code, 'pool_overloaded')
  const limited = rewritePoolErrorForClient(null, { error: { code: 'pool_rate_limited' } })
  assert.equal(limited.status, 429)
  assert.equal(limited.body.error.type, 'rate_limit_error')
  assert.equal(limited.body.error.code, 'upstream_rate_limit')
  assert.ok(limited.retryAfterSec >= 1)
})

test('Fable pool quota keeps its 429 and model-specific message at the client boundary', () => {
  const limited = rewritePoolErrorForClient(null, { error: { code: 'pool_fable_rate_limited' } })
  assert.equal(limited.status, 429)
  assert.equal(limited.body.error.type, 'rate_limit_error')
  assert.equal(limited.body.error.code, 'upstream_rate_limit')
  assert.match(limited.body.error.message, /Fable/)
  assert.ok(limited.retryAfterSec >= 1)
})

test('poolErrorKind separates capacity from nothing-eligible and leaves upstream errors alone', () => {
  assert.equal(poolErrorKind('pool_overloaded'), 'overloaded')
  assert.equal(poolErrorKind('pool_exhausted'), 'unavailable')
  assert.equal(poolErrorKind('account_pool_exhausted'), 'unavailable')
  assert.equal(poolErrorKind('api_pool_exhausted'), 'unavailable')
  assert.equal(poolErrorKind('upstream_error', 'No eligible Claude accounts remain'), 'unavailable')
  assert.equal(poolErrorKind('upstream_rate_limit', 'Rate limit exceeded'), null)
  assert.equal(poolErrorKind('incomplete_response'), null)
})

test('#1215: 410 Gone forwards allowlisted continuation expiration reason and drops unknown fields', () => {
  for (const reason of ['waiting_expired', 'handoff_expired', 'receipt_expired', 'cancelled']) {
    const mapped = mapUpstreamError(410, {
      error: {
        type: 'invalid_request_error',
        message: 'MCP continuation is no longer available',
        details: { retryable: false, reason, internal_secret: 'must_not_leak' },
      },
    })
    assert.equal(mapped.status, 410)
    assert.equal(mapped.body.error.details.retryable, false)
    assert.equal(mapped.body.error.details.reason, reason)
    assert.equal(mapped.body.error.details.internal_secret, undefined)
  }

  const unknownReason = mapUpstreamError(410, {
    error: {
      type: 'invalid_request_error',
      message: 'gone',
      details: { retryable: false, reason: 'arbitrary_untrusted_text' },
    },
  })
  assert.equal(unknownReason.status, 410)
  assert.equal(unknownReason.body.error.details.retryable, false)
  assert.equal(unknownReason.body.error.details.reason, undefined)
})

test('#1845: sanitizeErrorDetailsForLog, extractErrorLogFields, and resolveLoggedErrorCode preserve safe #1705/410 diagnostics without leaking secrets', () => {
  assert.equal(sanitizeErrorToken('partial_provider_output_nonretryable'), 'partial_provider_output_nonretryable')
  assert.equal(sanitizeErrorToken('sk-ant-oat01-ABCDEFGH12345678'), null)
  assert.equal(sanitizeErrorToken('Bearer secret'), null)
  assert.equal(sanitizeErrorToken('has spaces'), null)

  // CRAG 409 partial_provider_output_nonretryable without body.error.code
  const raw409 = {
    status: 409,
    body: {
      error: {
        type: 'partial_provider_output_nonretryable',
        message: 'Provider output interrupted',
        details: {
          retryable: true,
          prior_reason: 'client_cancelled',
          interrupted_at: 1795495209,
          retry_after_sec: 20,
          recovery_attempts: 1,
          max_recoveries: 2,
          recovery_exhausted: false,
          internal_secret: 'sk-ant-oat01-must-not-leak',
          nested: { prompt: 'secret' },
        },
      },
    },
  }
  const mapped409 = mapUpstreamError(raw409.status, raw409.body)
  const fields409 = extractErrorLogFields(raw409, mapped409)
  assert.equal(fields409.upstream_type, 'partial_provider_output_nonretryable')
  assert.deepEqual(fields409.error_details, {
    upstream_type: 'partial_provider_output_nonretryable',
    retryable: false,
    prior_reason: 'client_cancelled',
    interrupted_at: 1795495209,
    retry_after_sec: 20,
    recovery_attempts: 1,
    max_recoveries: 2,
    recovery_exhausted: false,
  })
  assert.equal(
    resolveLoggedErrorCode({
      explicitCode: raw409.body.error.code || null,
      mappedCode: mapped409.body.error.code,
      upstreamType: fields409.upstream_type,
      fallbackCode: 'upstream_error',
    }),
    'partial_provider_output_nonretryable',
  )

  // ISO-8601 interrupted_at is also accepted while arbitrary strings are rejected.
  const isoDetails = sanitizeErrorDetailsForLog({
    interrupted_at: '2026-11-26T00:00:00.000Z',
    prior_reason: 'upstream_timeout',
  })
  assert.deepEqual(isoDetails, {
    prior_reason: 'upstream_timeout',
    interrupted_at: '2026-11-26T00:00:00.000Z',
  })
  assert.equal(sanitizeErrorDetailsForLog({ interrupted_at: 'not-a-timestamp' }), null)

  // 410 Gone enforces CONTINUATION_GONE_REASONS allowlist.
  const raw410 = {
    status: 410,
    body: {
      error: {
        type: 'invalid_request_error',
        message: 'gone',
        details: { retryable: false, reason: 'handoff_expired', raw_prompt: 'secret' },
      },
    },
  }
  const mapped410 = mapUpstreamError(410, raw410.body)
  const fields410 = extractErrorLogFields(raw410, mapped410)
  assert.equal(fields410.upstream_type, 'invalid_request_error')
  assert.deepEqual(fields410.error_details, {
    upstream_type: 'invalid_request_error',
    retryable: false,
    reason: 'handoff_expired',
  })
  assert.equal(
    sanitizeErrorDetailsForLog({ reason: 'untrusted_reason', retryable: false }, { status: 410 }).reason,
    undefined,
  )

  // Generic 'upstream_error' fallback does not clobber mappedCode or specific upstream_type.
  assert.equal(
    resolveLoggedErrorCode({
      explicitCode: null,
      mappedCode: 'upstream_rate_limit',
      upstreamType: 'rate_limit_error',
      fallbackCode: 'upstream_error',
    }),
    'upstream_rate_limit',
  )
  assert.equal(
    resolveLoggedErrorCode({
      explicitCode: null,
      mappedCode: 'upstream_error',
      upstreamType: 'partial_provider_output_nonretryable',
      fallbackCode: 'upstream_error',
    }),
    'partial_provider_output_nonretryable',
  )
  assert.equal(
    resolveLoggedErrorCode({
      explicitCode: 'tool_turn_expired',
      mappedCode: 'upstream_invalid_request',
      upstreamType: 'invalid_request_error',
      fallbackCode: 'upstream_error',
    }),
    'tool_turn_expired',
  )
})

test('Step 4 ERR-* matrix: Antigravity V2 worker error taxonomy, failoverable honors, and 404 conversation_not_found', async () => {
  const { createGeminiPublicHandler } = await import('../../src/lib/gemini/routes.mjs')
  const { createGeminiScheduler } = await import('../../src/lib/gemini/scheduler.mjs')
  const { createMockSchedulerRuntime } = await import('../helpers/mock-scheduler-runtime.mjs')
  const { FULL_GEMINI_CAPABILITIES } = await import('../../src/lib/protocol/gemini-convert.mjs')

  let envBehavior = () => ({ status: 200 })
  const circuitFailures = []
  const switchCalls = []
  const baseRt = createMockSchedulerRuntime()
  const runtime = {
    ...baseRt,
    async acquireNode(params) {
      return {
        lease_id: `lease_${Date.now()}_${Math.random()}`,
        selected_node: { node_type: 'gemini_env', node_id: 'env-err-a', node_key: 'gemini_env:env-err-a' },
        explain: { affinity: { why: params.sessionId ? 'session_sticky' : 'score' } },
      }
    },
    async switchNode(leaseId, payload) {
      switchCalls.push(payload)
      return {
        lease_id: `${leaseId}_sw`,
        selected_node: { node_type: 'gemini_env', node_id: 'env-err-b', node_key: 'gemini_env:env-err-b' },
        explain: { affinity: { why: 'failover' } },
      }
    },
  }

  const directCalls = []
  const directClient = {
    async resolveTarget({ id }) {
      return {
        kind: 'session',
        socketPath: `/tmp/${id}.sock`,
        token: 't'.repeat(32),
        envId: id,
        accountRoute: true,
        capabilities: [
          ...FULL_GEMINI_CAPABILITIES,
          'acp_admission_v1',
          'error_failoverable_v1',
          'provider_result_v2',
          'internal_openai_chat_wire_v1',
          'internal_openai_responses_wire_v1',
        ],
        protocolCapabilities: {
          internal_wire_protocols: ['raw', 'gemini', 'anthropic', 'openai-responses', 'openai-chat'],
          acp_admission_v1: true,
          error_failoverable_v1: true,
          provider_result_v2: true,
        },
      }
    },
    async openDirectStream(target, opts) {
      directCalls.push({ envId: target.envId, opts })
      return envBehavior(target.envId, opts)
    },
    async cancelDirectTurn() {},
    invalidate() {},
  }

  const makeOkChatRes = (text = 'recovered-on-b') => ({
    ok: true,
    res: {
      statusCode: 200,
      headers: { 'content-type': 'text/event-stream' },
      async *[Symbol.asyncIterator]() {
        yield Buffer.from(
          `data: ${JSON.stringify({ id: 'cmpl_1', object: 'chat.completion.chunk', model: 'gemini-4-neon', choices: [{ index: 0, delta: { role: 'assistant', content: text }, finish_reason: 'stop' }] })}\n\ndata: [DONE]\n\nevent: kin_provider_result\ndata: ${JSON.stringify({ visible_output: true, provider_complete: true, finish_reason: 'stop', usage: { input_tokens: 8, output_tokens: 3 } })}\n\n`,
        )
      },
      destroy() {},
    },
  })

  const scheduler = createGeminiScheduler({
    schedulerRuntime: runtime,
    poolScheduler: {
      unitCircuit: {
        stateOf: () => ({ state: 'closed' }),
        recordFailure: (k) => circuitFailures.push(k),
        recordSuccess: () => {},
        releaseProbe: () => {},
      },
    },
    callHost: async (op, payload) => {
      if (op === 'list') {
        return {
          payload_state: 'installed',
          environments: ['env-err-a', 'env-err-b'].map((id) => ({
            id,
            proxy_id: `px-${id}`,
            auth_state: 'authorized',
            auth_method: 'oauth',
            models_discovered: true,
            models: ['gemini-4-neon'],
            capabilities: [...FULL_GEMINI_CAPABILITIES],
          })),
        }
      }
      if (op === 'get') return { id: payload.id, proxy_id: `px-${payload.id}`, auth_method: 'oauth' }
      throw new Error(`unexpected ${op}`)
    },
    callHostStream: async () => {
      throw new Error('should use directClient')
    },
    resolveProxy: () => 'socks5h://127.0.0.1:1080',
    directClient,
  })

  const handler = createGeminiPublicHandler({
    json: (res, status, body) => {
      res.statusCode = status
      res.payload = body
    },
    readBody: async (req) => req.body,
    scheduler,
  })

  const invoke = async (url, body) => {
    const res = {
      statusCode: 200,
      headers: {},
      payload: null,
      setHeader(k, v) {
        this.headers[k.toLowerCase()] = v
      },
      writeHead(s) {
        this.statusCode = s
      },
      write() {},
      end() {},
      once() {},
    }
    await handler(
      {
        method: 'POST',
        url,
        headers: {},
        apiKeyKind: 'managed',
        apiKeyRecord: { id: 'key-err-v2', group_type: 'gemini' },
        body,
        once() {},
      },
      res,
    )
    return res
  }

  // ERR-01: Pre-dispatch 400 (unsupported PDF media) -> 0 directCalls, 0 circuitFailures
  directCalls.length = 0
  circuitFailures.length = 0
  const rPdf = await invoke('/v1/chat/completions', {
    model: 'gemini-4-neon',
    stream: false,
    messages: [
      {
        role: 'user',
        content: [{ type: 'file', file: { file_data: 'data:application/pdf;base64,JVBERi0xLjQK' } }],
      },
    ],
  })
  assert.equal(rPdf.statusCode, 400)
  assert.equal(directCalls.length, 0)
  assert.equal(circuitFailures.length, 0)

  // ERR-02: Missing previous_response_id delta -> 404 conversation_not_found, x-should-retry: false, 0 directCalls
  const rNotFound = await invoke('/v1/responses', {
    model: 'gemini-4-neon',
    stream: false,
    previous_response_id: 'resp_missing_999',
    input: 'delta turn only',
  })
  assert.equal(rNotFound.statusCode, 404)
  assert.equal(rNotFound.payload?.error?.code, 'conversation_not_found')
  assert.equal(rNotFound.headers['x-should-retry'], 'false')
  assert.equal(directCalls.length, 0)
  assert.equal(circuitFailures.length, 0)

  // ERR-03: acp_models_uninitialized (503, failoverable: true) -> switches to env-err-b without tripping circuit
  switchCalls.length = 0
  envBehavior = (envId) => {
    if (envId === 'env-err-a') {
      const err = new Error('ACP model catalog still warming up')
      err.status = 503
      err.upstreamStatus = 503
      err.code = 'gemini_upstream_unavailable'
      err.workerCode = 'acp_models_uninitialized'
      err.retryable = true
      err.failoverable = true
      return { ok: false, fallback: false, error: err }
    }
    return makeOkChatRes('from-b-after-warmup')
  }
  const rWarmup = await invoke('/v1/chat/completions', {
    model: 'gemini-4-neon',
    stream: false,
    messages: [{ role: 'user', content: 'hello' }],
  })
  assert.equal(rWarmup.statusCode, 200)
  assert.equal(rWarmup.payload.choices[0].message.content, 'from-b-after-warmup')
  assert.equal(switchCalls.length, 1)
  assert.equal(circuitFailures.length, 0)

  // ERR-04: acp_builtin_tool_denied (502, failoverable: false, tripCircuit: false) -> stops after 1 attempt, 0 switches, 0 circuitFailures, returns HTTP 400 "上游不支持"
  directCalls.length = 0
  switchCalls.length = 0
  envBehavior = () => {
    const err = new Error('ACP built-in host tool denied')
    err.status = 502
    err.upstreamStatus = 502
    err.code = 'gemini_inference_invalid_output'
    err.workerCode = 'acp_builtin_tool_denied'
    err.retryable = false
    err.failoverable = false
    err.tripCircuit = false
    return { ok: false, fallback: false, error: err }
  }
  const rDenied = await invoke('/v1/chat/completions', {
    model: 'gemini-4-neon',
    stream: false,
    messages: [{ role: 'user', content: 'hello' }],
  })
  assert.equal(rDenied.statusCode, 400)
  assert.equal(rDenied.headers['x-should-retry'], 'false')
  assert.equal(rDenied.payload?.error?.type, 'policy_blocked')
  assert.equal(rDenied.payload?.error?.code, 'refusal_guard')
  assert.match(rDenied.payload?.error?.message, /^上游不支持（上游拒绝内置工具调用）/)
  assert.equal(directCalls.length, 1)
  assert.equal(switchCalls.length, 0)
  assert.equal(circuitFailures.length, 0)

  // ERR-04b: bridge_disconnected (502, failoverable: true) -> switches to env-err-b without tripping circuit
  directCalls.length = 0
  switchCalls.length = 0
  envBehavior = (envId) => {
    if (envId === 'env-err-a') {
      const err = new Error('ACP stdio bridge disconnected')
      err.status = 502
      err.upstreamStatus = 502
      err.code = 'gemini_inference_failed'
      err.workerCode = 'bridge_disconnected'
      err.bridgeDisconnected = true
      err.retryable = false
      err.failoverable = true
      err.tripCircuit = false
      return { ok: false, fallback: false, error: err }
    }
    return makeOkChatRes('from-b-after-bridge-disconnect')
  }
  const rBridge = await invoke('/v1/chat/completions', {
    model: 'gemini-4-neon',
    stream: false,
    messages: [{ role: 'user', content: 'hello' }],
  })
  assert.equal(rBridge.statusCode, 200)
  assert.equal(rBridge.payload.choices[0].message.content, 'from-b-after-bridge-disconnect')
  assert.equal(switchCalls.length, 1)
  assert.equal(circuitFailures.length, 0)

  // ERR-05: partial_output_nonretryable (409/502, retryable: false, failoverable: false) -> stops immediately after 1 attempt
  directCalls.length = 0
  switchCalls.length = 0
  envBehavior = () => {
    const err = new Error('Partial provider output interrupted')
    err.status = 502
    err.upstreamStatus = 409
    err.code = 'gemini_inference_invalid_output'
    err.workerCode = 'partial_output_nonretryable'
    err.retryable = false
    err.failoverable = false
    err.tripCircuit = false
    return { ok: false, fallback: false, error: err }
  }
  const rPartial = await invoke('/v1/chat/completions', {
    model: 'gemini-4-neon',
    stream: false,
    messages: [{ role: 'user', content: 'hello' }],
  })
  assert.equal(rPartial.statusCode, 502)
  assert.equal(directCalls.length, 1)
  assert.equal(switchCalls.length, 0)
  assert.equal(circuitFailures.length, 0)
})

test('Requirement 4: 503 sub-categorization, log field sanitization, and client 429 rewrite vs panel diagnostics', () => {
  const contErr = mapUpstreamError(503, {
    type: 'error',
    error: {
      type: 'continuation_storage_error',
      message:
        'write /var/lib/kin-slot/continuations.db failed: ENOSPC: no space left on device (Bearer sk-ant-secret123)',
    },
  })
  assert.equal(contErr.status, 503)
  assert.equal(contErr.body.error.code, 'continuation_storage_error')
  assert.equal(contErr.body.error.details.sub_category, 'continuation_storage_error')
  assert.equal(contErr.body.error.details.source, 'local_slot_storage')
  assert.match(contErr.body.error.details.root_cause, /continuation storage unavailable/i)
  assert.doesNotMatch(contErr.body.error.details.root_cause, /sk-ant-secret123/)

  // ph24 case: crag-v2 tool grant WAL failure returned as 503 overloaded_error must NOT map to 529 upstream_overloaded
  const walErr = mapUpstreamError(503, {
    type: 'error',
    error: {
      type: 'overloaded_error',
      message: 'failed to append tool grant WAL: No space left on device',
    },
  })
  assert.equal(walErr.status, 503)
  assert.equal(walErr.body.error.code, 'tool_grant_storage_error')
  assert.equal(walErr.body.error.details.sub_category, 'tool_grant_storage_error')
  assert.equal(walErr.body.error.details.source, 'local_slot_storage')

  const queueErr = mapUpstreamError(503, {
    type: 'error',
    error: { type: 'overloaded_error', message: 'runtime queue is full' },
  })
  assert.equal(queueErr.status, 503)
  assert.equal(queueErr.body.error.code, 'runtime_queue_full')
  assert.equal(queueErr.body.error.details.source, 'local_kernel_queue')

  const procExit = mapUpstreamError(503, {
    type: 'error',
    error: { type: 'process_error', message: 'crag-v2 exited with code 137' },
  })
  assert.equal(procExit.status, 503)
  assert.equal(procExit.body.error.code, 'worker_process_exit')
  assert.equal(procExit.body.error.details.sub_category, 'worker_process_exit')
  const procExitSub = classify503Subcategory({
    status: 503,
    body: { error: { type: 'process_error', message: 'crag-v2 exited with code 137' } },
  })
  assert.equal(procExitSub.subCategory, 'worker_process_exit')
  assert.equal(procExitSub.circuit, false)

  const provOverloaded = mapUpstreamError(503, {
    type: 'error',
    error: { type: 'overloaded_error', message: 'upstream provider overloaded' },
  })
  assert.equal(provOverloaded.status, 503)
  assert.equal(provOverloaded.body.error.code, 'provider_overloaded')
  assert.equal(provOverloaded.body.error.details.sub_category, 'provider_overloaded')

  const upstream503 = mapUpstreamError(503, {
    type: 'error',
    error: { type: 'api_error', message: 'backend temporary unavailable' },
  })
  assert.equal(upstream503.status, 503)
  assert.equal(upstream503.body.error.code, 'upstream_server_error')
  assert.equal(upstream503.body.error.details.sub_category, 'upstream_server_error')

  const noAccount = classify503Subcategory({
    status: 503,
    code: 'no_available_account',
    message: 'No eligible Claude accounts remain',
  })
  assert.equal(noAccount.subCategory, 'no_available_account')

  // Strict passthrough treats slot storage/WAL faults as local gateway errors
  const strictCont = passthroughUpstreamError(503, {
    type: 'error',
    error: { type: 'continuation_storage_error', message: 'ENOSPC' },
  })
  assert.equal(strictCont.status, 503)
  assert.equal(strictCont.body.error.code, 'continuation_storage_error')

  // Diagnostic vs client inference rewrite
  const diagnostic = rewriteClient503To429(contErr, { panelDiagnostics: true })
  assert.equal(diagnostic.status, 503)
  assert.equal(diagnostic.body.error.code, 'continuation_storage_error')

  const clientMapped = rewriteClient503To429(contErr, { panelDiagnostics: false })
  assert.equal(clientMapped.status, 429)
  assert.equal(clientMapped.body.error.type, 'overloaded_error')
  assert.equal(clientMapped.body.error.code, 'continuation_storage_error')
  assert.equal(clientMapped.body.error.message, CLIENT_OVERLOAD_429_MESSAGE)
  assert.equal(clientMapped.body.error.details, undefined)
  assert.ok(clientMapped.retryAfterSec >= 1)

  // Non-503 contracts (e.g. 529 pool_overloaded) remain intact
  const native529 = mapUpstreamError(529, { error: { type: 'overloaded_error', message: 'busy' } })
  assert.equal(rewriteClient503To429(native529, { panelDiagnostics: false }).status, 529)

  // Log extractor and resolver preserve specific sub-category instead of generic overloaded_error/upstream_error
  const walLog = extractErrorLogFields({
    status: 503,
    body: { type: 'error', error: { type: 'overloaded_error', message: 'failed to append tool grant WAL: ENOSPC' } },
  })
  assert.equal(walLog.error_details.sub_category, 'tool_grant_storage_error')
  assert.equal(
    resolveLoggedErrorCode({
      explicitCode: null,
      mappedCode: 'tool_grant_storage_error',
      upstreamType: walLog.upstream_type,
      subCategory: walLog.error_details.sub_category,
      fallbackCode: 'upstream_error',
    }),
    'tool_grant_storage_error',
  )
})

test('CRAG license_invalid is recognized from error.type/message, preserved locally, and masked for end users (including strictPassthrough and SSE)', async () => {
  const { createAnthropicSseErrorRemapper } = await import('../../src/lib/protocol/stream-truncation.mjs')
  const rawBody = {
    type: 'error',
    error: {
      type: 'license_invalid',
      message: 'The license or encrypted package is invalid. Obtain an authentic replacement.',
    },
  }
  assert.equal(extractCragLicenseCode(rawBody), 'license_invalid')
  assert.equal(isCragLicenseInvalidResult({ ok: false, status: 403, body: rawBody }), true)
  assert.equal(isCragLicenseInvalidResult({ ok: true, status: 200, body: rawBody }), false)
  assert.equal(
    extractCragLicenseCode({
      error: {
        type: 'api_error',
        message: 'The license or encrypted package is invalid. Obtain an authentic replacement.',
      },
    }),
    'license_invalid',
  )

  // Internal mapping preserves license_invalid (403) so local logs/usage_logs record the exact cause.
  const mapped = mapUpstreamError(403, rawBody)
  assert.equal(mapped.status, 403)
  assert.equal(mapped.body.error.code, 'license_invalid')
  assert.match(mapped.body.error.message, /license or encrypted package is invalid/i)

  const strictMapped = passthroughUpstreamError(403, rawBody)
  assert.equal(strictMapped.status, 403)
  assert.equal(strictMapped.body.error.code, 'license_invalid')

  // Client boundary masks license_invalid to a generic retryable 429 without leaking raw license text.
  const masked = sanitizeClientLicenseInvalidError(mapped, { panelDiagnostics: false, originalBody: rawBody })
  assert.equal(masked.status, 429)
  assert.equal(masked.body.error.type, 'overloaded_error')
  assert.equal(masked.body.error.code, 'upstream_overloaded')
  assert.equal(masked.body.error.message, CLIENT_OVERLOAD_429_MESSAGE)
  assert.ok(masked.retryAfterSec >= 5)
  assert.doesNotMatch(JSON.stringify(masked.body), /license|encrypted package|authentic replacement/i)

  // Admin panelDiagnostics retains the real 403 diagnostic error.
  const diag = sanitizeClientLicenseInvalidError(mapped, { panelDiagnostics: true, originalBody: rawBody })
  assert.equal(diag.status, 403)
  assert.equal(diag.body.error.code, 'license_invalid')

  // Non-license_invalid permission errors remain untouched.
  const quotaErr = mapUpstreamError(403, {
    error: { type: 'permission_error', code: 'license_crag_host_over_quota', message: 'over quota' },
  })
  assert.equal(sanitizeClientLicenseInvalidError(quotaErr, { panelDiagnostics: false }), quotaErr)

  // SSE error remapper masks license_invalid even under strictPassthrough while invoking callback for local logs.
  let loggedPayload = null
  const remapper = createAnthropicSseErrorRemapper({
    strictPassthrough: true,
    panelDiagnostics: false,
    onRetryableTruncation: (payload) => {
      loggedPayload = payload
    },
  })
  assert.equal(remapper.remapLine('event: error\n'), 'event: error\n')
  const outLine = remapper.remapLine(`data: ${JSON.stringify(rawBody)}\n`)
  assert.equal(loggedPayload?.error?.type, 'license_invalid')
  assert.doesNotMatch(outLine, /license|encrypted package|authentic replacement/i)
  assert.match(outLine, new RegExp(CLIENT_OVERLOAD_429_MESSAGE))
})

// #2343 follow-up: the retry backoff is awaited inside a request, so it must keep the event loop
// alive. With an unref()'d timer, `await sleepWithAbort()` never settled when nothing else held the
// process open (as in a bare `node --test` file in CI), and the awaiting test was cancelled.
test('sleepWithAbort settles even when nothing else keeps the event loop alive', () => {
  const errorsUrl = new URL('../../src/lib/core/errors.mjs', import.meta.url).href
  const script = `
    import { sleepWithAbort } from ${JSON.stringify(errorsUrl)}
    const started = Date.now()
    const waited = await sleepWithAbort(40)
    console.log(JSON.stringify({ waited, elapsed: Date.now() - started }))
  `
  const run = spawnSync(process.execPath, ['--input-type=module', '-e', script], {
    encoding: 'utf8',
    timeout: 10_000,
  })
  assert.equal(run.status, 0, run.stderr)
  assert.doesNotMatch(run.stderr, /unsettled top-level await/i)
  const out = JSON.parse(run.stdout.trim().split('\n').pop())
  assert.equal(out.waited, true)
  assert.ok(out.elapsed >= 30, `expected to wait for the delay, waited ${out.elapsed}ms`)
})

test('slot_busy redacts credentials from root cause and log details', () => {
  for (const credential of [
    'Bearer opaque.token~+/value==',
    'bEaReR\tother-token',
    'socks5h://proxy-user:proxy-pass@proxy.example:1080',
    'https://proxy-user:p%40ss@proxy.example:443',
    'api_key=opaque-api-secret',
    'api-key: another-api-secret',
    '"apiKey":"json-api-secret"',
    'x-api-key: header-api-secret',
    'sk-proj-project-secret',
    'sk-ant-api03-anthropic-secret',
    'AIzaGoogle-secret',
  ]) {
    const message = `queue full ${credential}`
    const classified = classify503Subcategory({ status: 503, code: 'slot_busy', message })
    assert.match(classified.rootCause, /queue full/)
    assert.match(classified.rootCause, /\[REDACTED\]/)
    assert.doesNotMatch(
      classified.rootCause,
      /opaque|other-token|proxy-user|proxy-pass|p%40ss|api-secret|project-secret|anthropic-secret|Google-secret/,
    )
    const body = { error: { code: 'slot_busy', message } }
    const mapped = mapUpstreamError(503, body)
    assert.equal(mapped.status, 529)
    assert.equal(mapped.body.error.details, undefined)
    assert.doesNotMatch(JSON.stringify(mapped.body), /opaque|proxy-user|api-secret/)
    const logged = extractErrorLogFields({ status: 503, body }, mapped)
    assert.equal(logged.error_details.root_cause, classified.rootCause)
  }
})

test('CRAGGemini 503/529 queue_full/memory_pressure preserves metadata and worker scheduling scope', async (t) => {
  const { mapCragWorkerError } = await import('../../src/lib/gemini/direct-client.mjs')
  const { createGeminiPublicHandler } = await import('../../src/lib/gemini/routes.mjs')
  const { createGeminiScheduler } = await import('../../src/lib/gemini/scheduler.mjs')
  const { createMockSchedulerRuntime } = await import('../helpers/mock-scheduler-runtime.mjs')
  const { FULL_GEMINI_CAPABILITIES } = await import('../../src/lib/protocol/gemini-convert.mjs')

  // 1. `classify503Subcategory` keeps bare summary when empty and appends safe diagnostic detail when present.
  const bareSlotBusy = classify503Subcategory({ status: 503, code: 'slot_busy', message: '' })
  assert.equal(bareSlotBusy.subCategory, 'slot_busy')
  assert.equal(bareSlotBusy.rootCause, 'Slot worker has no free concurrency seat')

  const detailedSlotBusy = classify503Subcategory({
    status: 503,
    code: 'slot_busy',
    message: 'account reached max_live_acp_sessions_per_account (20) with no idle sessions to evict',
  })
  assert.equal(detailedSlotBusy.subCategory, 'slot_busy')
  assert.match(detailedSlotBusy.rootCause, /Slot worker has no free concurrency seat/)
  assert.match(detailedSlotBusy.rootCause, /max_live_acp_sessions_per_account \(20\)/)

  // Last-hop `slot_busy` stays pool capacity (`529 pool_overloaded`), while HTTP 529 `kernel_unavailable`
  // (`memory_pressure`) maps to local `503 kernel_unavailable` rather than provider 529 overload.
  const mapped529SlotBusy = mapUpstreamError(529, {
    type: 'error',
    error: {
      type: 'overloaded_error',
      code: 'slot_busy',
      message: 'account reached max_live_acp_sessions_per_account (20)',
    },
  })
  assert.equal(mapped529SlotBusy.status, 529)
  assert.equal(mapped529SlotBusy.body.error.code, 'pool_overloaded')

  const mapped529KernelUnavail = mapUpstreamError(529, {
    type: 'error',
    error: {
      type: 'overloaded_error',
      code: 'kernel_unavailable',
      message: 'memory_pressure: rss above high watermark',
    },
  })
  assert.equal(mapped529KernelUnavail.status, 503)
  assert.equal(mapped529KernelUnavail.body.error.code, 'kernel_unavailable')

  // 2. Gemini google.rpc.Status `details[0].metadata.{retryable,failoverable}`, Anthropic overloaded_error wrapper, and `memory_pressure`.
  const grpcQueueFull = mapCragWorkerError(503, {
    error: {
      code: 503,
      message: 'account reached max_live_acp_sessions_per_account (20) with no idle sessions to evict',
      status: 'UNAVAILABLE',
      details: [
        {
          '@type': 'type.googleapis.com/google.rpc.ErrorInfo',
          reason: 'queue_full',
          metadata: { retryable: false, failoverable: true },
        },
      ],
    },
  })
  assert.equal(grpcQueueFull.code, 'gemini_operation_busy')
  assert.equal(grpcQueueFull.workerCode, 'queue_full')
  assert.equal(grpcQueueFull.retryable, false)
  assert.equal(grpcQueueFull.failoverable, true)
  assert.equal(grpcQueueFull.tripCircuit, false)

  const anthropicWrappedQueueFull = mapCragWorkerError(503, {
    type: 'error',
    error: {
      type: 'overloaded_error',
      code: 'queue_full',
      message: 'account concurrency pool busy and queue full',
      details: [{ reason: 'queue_full', metadata: { retryable: 'false', failoverable: 'true' } }],
    },
  })
  assert.equal(anthropicWrappedQueueFull.code, 'gemini_operation_busy')
  assert.equal(anthropicWrappedQueueFull.status, 503)
  assert.equal(anthropicWrappedQueueFull.upstreamStatus, 503, 'local queue_full must not be mislabeled as upstream 529')
  assert.equal(anthropicWrappedQueueFull.retryable, false)
  assert.equal(anthropicWrappedQueueFull.failoverable, true)

  const memPressure = mapCragWorkerError(503, {
    code: 'memory_pressure',
    message: 'insufficient available host memory to allocate new ACP session',
    retryable: false,
    failoverable: false,
  })
  assert.equal(memPressure.code, 'gemini_native_worker_unavailable')
  assert.equal(memPressure.retryable, false)
  assert.equal(memPressure.failoverable, false)

  // Local worker failures must precede generic 503/529 overload policy for both busy and unavailable workers.
  for (const status of [503, 529]) {
    for (const [workerCode, failoverable] of [
      ['queue_full', true],
      ['memory_pressure', true],
      ['memory_pressure', false],
    ]) {
      await t.test(`${status} ${workerCode} failoverable=${failoverable}`, async () => {
        const completedAttempts = []
        const switches = []
        const circuitFailures = []
        const baseRt = createMockSchedulerRuntime()
        const runtime = {
          ...baseRt,
          async acquireNode() {
            return {
              lease_id: 'lease-busy-a',
              selected_node: { node_type: 'gemini_env', node_id: 'env-busy-a', node_key: 'gemini_env:env-busy-a' },
              explain: { affinity: { why: 'score' } },
            }
          },
          async switchNode(payload) {
            switches.push(payload)
            return {
              lease_id: `${payload.release_lease_id}-b`,
              selected_node: { node_type: 'gemini_env', node_id: 'env-busy-b', node_key: 'gemini_env:env-busy-b' },
              explain: { affinity: { why: 'failover' } },
            }
          },
        }
        const directClient = {
          async resolveTarget({ id }) {
            return {
              kind: 'session',
              socketPath: `/tmp/${id}.sock`,
              token: 't'.repeat(32),
              envId: id,
              accountRoute: true,
              capabilities: [...FULL_GEMINI_CAPABILITIES, 'acp_admission_v1', 'error_failoverable_v1'],
              protocolCapabilities: {
                internal_wire_protocols: ['raw', 'gemini', 'anthropic'],
                acp_admission_v1: true,
                error_failoverable_v1: true,
              },
            }
          },
          async openDirectStream() {
            return {
              ok: false,
              fallback: false,
              error: mapCragWorkerError(status, {
                error: {
                  code: status,
                  message: 'account reached max_live_acp_sessions_per_account (20) with no idle sessions to evict',
                  status: 'UNAVAILABLE',
                  details: [
                    {
                      '@type': 'type.googleapis.com/google.rpc.ErrorInfo',
                      reason: workerCode,
                      metadata: { retryable: false, failoverable },
                    },
                  ],
                },
              }),
            }
          },
          async cancelDirectTurn() {},
          invalidate() {},
        }
        const scheduler = createGeminiScheduler({
          schedulerRuntime: runtime,
          poolScheduler: {
            unitCircuit: {
              stateOf: () => ({ state: 'closed' }),
              recordFailure: (key) => circuitFailures.push(key),
              recordSuccess() {},
              releaseProbe() {},
            },
          },
          directClient,
          attemptsRepo: {
            start() {},
            complete(_reqId, attemptNo, res) {
              completedAttempts.push({ attemptNo, ...res })
            },
          },
          callHost: async (op) => {
            if (op === 'list') {
              return {
                payload_state: 'installed',
                environments: ['env-busy-a', 'env-busy-b'].map((id) => ({
                  id,
                  proxy_id: `px-${id}`,
                  auth_state: 'authorized',
                  auth_method: 'oauth',
                  max_concurrency: 2,
                  models_discovered: true,
                  models: ['gemini-4-neon'],
                  capabilities: [...FULL_GEMINI_CAPABILITIES],
                })),
              }
            }
            throw new Error(`unexpected host op: ${op}`)
          },
          callHostStream: async () => {
            throw new Error('should use directClient')
          },
          resolveProxy: (id) => `socks5h://127.0.0.1:1080#${id}`,
        })
        const handler = createGeminiPublicHandler({
          json: (res, status, body) => {
            res.statusCode = status
            res.payload = body
          },
          readBody: async (req) => req.body,
          scheduler,
        })
        const res = {
          statusCode: 200,
          headers: {},
          payload: null,
          setHeader(k, v) {
            this.headers[k.toLowerCase()] = v
          },
          writeHead(s) {
            this.statusCode = s
          },
          write() {},
          end() {},
          once() {},
        }
        await handler(
          {
            method: 'POST',
            url: '/v1beta/models/gemini-4-neon:generateContent',
            headers: {},
            apiKeyKind: 'managed',
            apiKeyRecord: { id: 'key-busy-503', group_type: 'gemini' },
            body: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
            once() {},
          },
          res,
        )
        assert.deepEqual(
          completedAttempts.map((attempt) => attempt.action),
          failoverable ? ['failover', 'stop'] : ['stop'],
        )
        for (const attempt of completedAttempts) {
          assert.equal(attempt.upstreamStatus, status)
          assert.equal(attempt.errorScope, failoverable ? 'worker' : 'request')
          assert.equal(attempt.cooldownUntil, null)
        }
        assert.equal(switches.length, failoverable ? 1 : 0)
        for (const payload of switches) {
          assert.equal(payload.failure.http_status, status)
          assert.equal(payload.failure.error_class, 'server5xx')
          assert.equal(
            payload.failure.error_signature,
            workerCode === 'queue_full' ? 'gemini_operation_busy' : 'gemini_native_worker_unavailable',
          )
        }
        assert.deepEqual(circuitFailures, [])
      })
    }
  }
})

test('makePolicyBlockError and makeDistillBlockError share the non-retryable 400 policy_blocked SSOT contract', () => {
  assert.equal(POLICY_BLOCK_STATUS, 400)
  const policyErr = makePolicyBlockError({ requestId: 'req-pol', details: { reason: 'hard_regex:crack' } })
  assert.equal(policyErr.status, 400)
  assert.equal(policyErr.body.error.type, 'policy_blocked')
  assert.equal(policyErr.body.error.code, 'policy_blocked')
  assert.equal(policyErr.body.error.request_id, 'req-pol')
  assert.deepEqual(policyErr.body.error.details, { reason: 'hard_regex:crack', retryable: false })

  const distillDef = makeDistillBlockError({ requestId: 'req-dist-1', message: '不允许蒸馏' })
  assert.equal(distillDef.status, 400)
  assert.equal(distillDef.body.error.type, 'policy_blocked')
  assert.equal(distillDef.body.error.code, 'distill_blocked')
  assert.equal(distillDef.body.error.message, '不允许蒸馏')
  assert.deepEqual(distillDef.body.error.details, { retryable: false })

  const distillCustom = makeDistillBlockError({
    requestId: 'req-dist-2',
    status: 403,
    type: 'permission_error',
    code: 'custom_distill',
    message: 'custom msg',
  })
  assert.equal(distillCustom.status, 403)
  assert.equal(distillCustom.body.error.type, 'permission_error')
  assert.equal(distillCustom.body.error.code, 'custom_distill')
  assert.equal(distillCustom.body.error.message, 'custom msg')
  assert.deepEqual(distillCustom.body.error.details, { retryable: false })
})

test('P1-1: sanitizeUpstreamTransportErrorMessage and mapUpstreamError strip Bun/fetch verbose diagnostics and raw socket noise', () => {
  const bunReset =
    'ECONNRESET: The socket connection was closed unexpectedly. For more information, pass `verbose: true` in the second argument to fetch()'
  assert.equal(sanitizeUpstreamTransportErrorMessage(bunReset), 'Upstream connection was interrupted; please retry')

  const bunNetHint =
    'Unable to connect. Is the computer able to access the url? For more information, pass `verbose: true` in the second argument to fetch()'
  assert.equal(sanitizeUpstreamTransportErrorMessage(bunNetHint), 'Upstream connection was interrupted; please retry')

  const bunCustom = 'TLS handshake failed. For more information, pass `verbose: true` in the second argument to fetch()'
  assert.equal(sanitizeUpstreamTransportErrorMessage(bunCustom), 'TLS handshake failed.')

  assert.equal(sanitizeUpstreamTransportErrorMessage('Overloaded'), 'Overloaded')

  const mapped = mapUpstreamError(502, { error: { type: 'api_error', message: bunReset } })
  assert.ok(!/verbose:\s*true/i.test(mapped.body.error.message))
  assert.ok(!/ECONNRESET/i.test(mapped.body.error.message))
  assert.match(mapped.body.error.message, /interrupted|retry/i)
})

test('Rust scheduler 503 pool_exhausted maps to local 503 pool_unavailable across mapUpstreamError, passthroughUpstreamError, and classify503Subcategory', async () => {
  const { classify503Subcategory } = await import('../../src/lib/core/errors.mjs')
  const schedulerExhausted = {
    type: 'error',
    error: {
      type: 'overloaded_error',
      code: 'pool_exhausted',
      message: 'No healthy slots',
    },
  }
  const mapped = mapUpstreamError(503, schedulerExhausted)
  assert.equal(mapped.status, 503)
  assert.equal(mapped.body.error.code, 'pool_unavailable')
  assert.equal(mapped.body.error.message, CLIENT_POOL_UNAVAILABLE_MESSAGE)

  const strictMapped = passthroughUpstreamError(503, schedulerExhausted)
  assert.equal(strictMapped.status, 503)
  assert.equal(strictMapped.body.error.code, 'pool_unavailable')
  assert.equal(strictMapped.body.error.message, CLIENT_POOL_UNAVAILABLE_MESSAGE)

  const countTokensFallback = rewritePoolErrorForClient({
    status: 503,
    body: {
      type: 'error',
      error: { type: 'overloaded_error', code: 'pool_exhausted', message: 'pool_exhausted' },
    },
  })
  assert.equal(countTokensFallback.status, 503)
  assert.equal(countTokensFallback.body.error.code, 'pool_unavailable')
  assert.equal(countTokensFallback.body.error.message, CLIENT_POOL_UNAVAILABLE_MESSAGE)

  // E3 single-rule counterexample: code='pool_exhausted' alone (neutral message) must classify as pool_unavailable.
  const codeOnlySub = classify503Subcategory({
    status: 503,
    code: 'pool_exhausted',
    message: 'upstream generic 503',
  })
  assert.equal(codeOnlySub.subCategory, 'pool_unavailable')
  assert.equal(codeOnlySub.source, 'pool_scheduler')
  assert.equal(codeOnlySub.scope, 'pool')
  assert.equal(codeOnlySub.circuit, false)

  // E4 single-rule counterexample: 'no eligible available node in pool' message alone (neutral code) must classify as pool_unavailable.
  const msgOnlySub = classify503Subcategory({
    status: 503,
    code: 'upstream_error',
    message: 'no eligible available node in pool',
  })
  assert.equal(msgOnlySub.subCategory, 'pool_unavailable')
  assert.equal(msgOnlySub.source, 'pool_scheduler')
  assert.equal(msgOnlySub.scope, 'pool')
  assert.equal(msgOnlySub.circuit, false)

  // Negative control: neither code nor message matches -> remains upstream_provider.
  const controlSub = classify503Subcategory({
    status: 503,
    code: 'upstream_error',
    message: 'upstream generic 503',
  })
  assert.notEqual(controlSub.subCategory, 'pool_unavailable')
  assert.equal(controlSub.source, 'upstream_provider')
})
