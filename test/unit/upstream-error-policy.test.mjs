import test from 'node:test'
import assert from 'node:assert/strict'
import {
  BARE_429_COOLDOWN_MS,
  CREDENTIAL_ENSURE_COOLDOWN_MS,
  classifyUpstreamResult,
  isPreFirstFrameTransportFailure,
  repairAnthropicRequest,
  shouldContinue,
} from '../../src/lib/pool/upstream-error-policy.mjs'
import { normalizeCredentialRefreshConfig } from '../../src/lib/oauth/credential-refresh-monitor.mjs'
import { classifyErrorClass, vmProxyReady } from '../../src/lib/scheduler/scheduler-runtime.mjs'

test('scheduler classifies only a full runtime queue as kernel_busy', () => {
  assert.equal(classifyErrorClass({ status: 503, errorCode: 'runtime_queue_full' }), 'kernel_busy')
  assert.equal(
    classifyErrorClass({ status: 503, errorCode: 'runtime_queue_full', upstreamType: 'overloaded_error' }),
    'kernel_busy',
  )
  assert.equal(classifyErrorClass({ status: 503, errorCode: 'provider_error' }), 'server5xx')
  assert.equal(classifyErrorClass({ status: 503, errorCode: 'slot_busy' }), 'server5xx')
  assert.equal(classifyErrorClass({ status: 504, errorCode: 'runtime_queue_timeout' }), 'timeout')
  assert.equal(classifyErrorClass({ status: 503, errorCode: 'overloaded' }), 'overloaded529')
})

test('broken native handoff contracts stop without replaying or cooling an account', () => {
  for (const code of [
    'native_handoff_missing',
    'native_handoff_invalid',
    'native_handoff_conflict',
    'native_handoff_incomplete',
  ]) {
    for (const committed of [false, true]) {
      const policy = classifyUpstreamResult({
        ok: false,
        status: 502,
        nativeHandoff: true,
        terminalState: 'incomplete',
        committed,
        body: { type: 'error', error: { type: 'api_error', code, message: 'Provider terminal proof is unavailable' } },
      })
      assert.equal(policy.action, 'stop')
      assert.equal(policy.retrySameAccount, false)
      assert.equal(policy.cooldownUntil, null)
      assert.equal(policy.scope, 'request')
    }
  }
})

test('CRAG host capacity rejections stop without an account or egress cooldown', () => {
  for (const code of ['license_crag_host_over_quota', 'license_crag_host_usage_unverified']) {
    const policy = classifyUpstreamResult({
      ok: false,
      status: 403,
      terminalState: 'rejected',
      body: { type: 'error', error: { type: 'permission_error', code } },
    })
    assert.equal(policy.reason, code)
    assert.equal(policy.scope, 'request')
    assert.equal(policy.action, 'stop')
    assert.equal(policy.retrySameAccount, false)
    assert.equal(policy.cooldownUntil, null)
  }
})

test('a locally rejected CRAG quota hop can move to another slot without cooling down', () => {
  for (const code of ['license_crag_host_over_quota', 'license_crag_host_usage_unverified']) {
    const rejected = {
      ok: false,
      status: 403,
      terminalState: 'rejected',
      upstreamExecutions: 0,
      body: { type: 'error', error: { type: 'permission_error', code } },
    }
    const policy = classifyUpstreamResult(rejected)
    assert.equal(policy.reason, code)
    assert.equal(policy.scope, 'worker')
    assert.equal(policy.action, 'continue')
    assert.equal(policy.retrySameAccount, false)
    assert.equal(policy.cooldownUntil, null)
    assert.equal(classifyUpstreamResult({ ...rejected, committed: true }).action, 'stop')
    assert.equal(classifyUpstreamResult({ ...rejected, upstreamExecutions: 1 }).action, 'stop')
    // Rust gets the same verdict: no node cooldown, not an auth_dead slot.
    assert.equal(
      classifyErrorClass({ status: 403, errorCode: code, reason: policy.reason, upstreamType: 'permission_error' }),
      'kernel_busy',
    )
  }
  // A real 403 from the provider is still a credential answer.
  assert.equal(
    classifyErrorClass({ status: 403, errorCode: 'permission_error', reason: 'permission_denied' }),
    'auth_error',
  )
})

test('unified account 429 without reset header uses usage window then 30 minutes', () => {
  const now = 1_700_000_000_000
  const usageReset = now + 3_600_000
  const fromUsage = classifyUpstreamResult(
    {
      status: 429,
      body: { type: 'error', error: { type: 'rate_limit_error', message: 'limited' } },
      headers: {
        'anthropic-ratelimit-unified-5h-status': 'rejected',
      },
    },
    { model: 'claude-opus-test', now, usage: { reset_5h: new Date(usageReset).toISOString() } },
  )
  assert.equal(fromUsage.reason, 'account_quota_exhausted')
  assert.equal(fromUsage.cooldownUntil, usageReset)
  const fallback = classifyUpstreamResult(
    {
      status: 429,
      body: { type: 'error', error: { type: 'rate_limit_error', message: 'limited' } },
      headers: {
        'anthropic-ratelimit-unified-5h-status': 'rejected',
      },
    },
    { model: 'claude-opus-test', now },
  )
  assert.equal(fallback.cooldownUntil, now + 30 * 60_000)
})

test('unified account 429 cools account until authoritative reset', () => {
  const now = 1_700_000_000_000
  const reset = now + 120_000
  const policy = classifyUpstreamResult(
    {
      status: 429,
      body: { type: 'error', error: { type: 'rate_limit_error', message: 'limited' } },
      headers: {
        'anthropic-ratelimit-unified-5h-status': 'rejected',
        'anthropic-ratelimit-unified-5h-reset': String(reset),
      },
    },
    { model: 'claude-opus-test', now },
  )
  assert.equal(policy.scope, 'account')
  assert.equal(policy.action, 'continue-and-cooldown')
  assert.equal(policy.cooldownUntil, reset)
  assert.equal(shouldContinue(policy), true)
})

test('#163: a bare 429 is unknown for every model; the model name never decides scope', () => {
  for (const model of [
    'claude-sonnet-4-5-20250929',
    'claude-haiku-4-5',
    'claude-opus-4-6',
    'claude-fable-5-2',
    'unknown-model',
  ]) {
    const policy = classifyUpstreamResult(
      { status: 429, body: { error: { type: 'rate_limit_error', message: 'Rate limited' } }, headers: {} },
      { model, now: 1000 },
    )
    assert.equal(policy.reason, 'rate_limited_unknown', model)
    assert.equal(policy.scope, 'account', model)
    assert.equal(policy.action, 'continue-and-cooldown', model)
    assert.equal(policy.cooldownUntil, 1000 + BARE_429_COOLDOWN_MS, model)
    assert.equal(policy.circuit, undefined, model)
  }
})

test('a long Retry-After alone never parks an account or model beyond the bounded bare-429 cooldown', () => {
  for (const model of ['claude-fable-5-2', 'claude-opus-5-5']) {
    const policy = classifyUpstreamResult(
      {
        status: 429,
        headers: { 'retry-after': '109005' },
        body: { error: { type: 'rate_limit_error', message: "This request would exceed your account's rate limit." } },
      },
      { model, now: 1000 },
    )
    assert.equal(policy.reason, 'rate_limited_unknown')
    assert.equal(policy.action, 'continue-and-cooldown')
    assert.equal(policy.cooldownUntil, 1000 + BARE_429_COOLDOWN_MS)
    assert.equal(policy.decision.cooldownUntilMs, 1000 + BARE_429_COOLDOWN_MS)
  }
})

test('upstream HTTP 400 matching plan-limit wording stops without failover while non-request exceptions stay intact', () => {
  const planText400 = classifyUpstreamResult(
    {
      status: 400,
      body: { error: { type: 'invalid_request_error', message: "You've hit your limit · resets 11am" } },
    },
    { model: 'claude-sonnet-test', now: 1000 },
  )
  assert.equal(planText400.action, 'stop')
  assert.equal(planText400.scope, 'request')
  assert.equal(planText400.reason, 'invalid_request')
  assert.equal(planText400.cooldownUntil, null)
  assert.equal(shouldContinue(planText400), false)

  // Non-400 (429 / 502) plan-limit text still classifies as account_quota_exhausted.
  const planText429 = classifyUpstreamResult(
    {
      status: 429,
      body: { error: { type: 'rate_limit_error', message: "You've hit your limit · resets 11am" } },
    },
    { model: 'claude-sonnet-test', now: 1000 },
  )
  assert.equal(planText429.action, 'continue-and-cooldown')
  assert.equal(planText429.reason, 'account_quota_exhausted')

  // Non-request-error 400 exceptions stay intact: org disabled, local ensure 400, kernel preflight.
  const orgDisabled = classifyUpstreamResult(
    { status: 400, body: { error: { message: 'Your organization has been disabled.' } } },
    { model: 'claude-sonnet-test', now: 1000 },
  )
  assert.equal(orgDisabled.action, 'continue')
  assert.equal(orgDisabled.reason, 'organization_disabled')

  const ensure400 = classifyUpstreamResult(
    { status: 400, credential_ensure_failed: true, body: { error: { message: 'token endpoint 400' } } },
    { model: 'claude-sonnet-test', now: 1000 },
  )
  assert.equal(ensure400.action, 'continue-and-cooldown')
  assert.equal(ensure400.reason, 'credential_refresh_failed')

  const preflight400 = classifyUpstreamResult(
    { status: 400, body: { error: { code: 'crag_prompt_replace_empty_unsupported', message: 'unsupported' } } },
    { model: 'claude-sonnet-test', now: 1000 },
  )
  assert.equal(preflight400.action, 'continue')
  assert.equal(preflight400.reason, 'crag_prompt_replace_empty_unsupported')
})

test('#1139: only a proven Fable window cools the Fable family', () => {
  const error = { type: 'rate_limit_error', message: 'Error' }
  const body = { type: 'error', error }
  const facts = {
    schema_version: 2,
    source: 'provider_http',
    http_status: 429,
    response_headers: { 'content-type': 'application/json' },
    error,
  }
  const result = { status: 429, body, providerResult: facts }
  for (const [label, failure, reason, action] of [
    [
      'native limit header',
      {
        ...result,
        providerResult: { ...facts, response_headers: { 'Anthropic-RateLimit-Unified-7d_oi-Status': 'rejected' } },
      },
      'fable_rate_limited',
      'continue-and-cooldown',
    ],
    [
      'forwarded Retry-After',
      { ...result, headers: { 'Retry-After': '7' } },
      'rate_limited_unknown',
      'continue-and-cooldown',
    ],
    ['no native facts', { status: 429, body }, 'rate_limited_unknown', 'continue-and-cooldown'],
    [
      'different error text',
      { ...result, body: { ...body, error: { ...error, message: 'Rate limited' } } },
      'rate_limited_unknown',
      'continue-and-cooldown',
    ],
  ]) {
    const policy = classifyUpstreamResult(failure, { model: 'claude-fable-5-2', now: 1000 })
    assert.equal(policy.reason, reason, label)
    assert.equal(policy.action, action, label)
  }
})

test('#163: upstream text naming a model family limits only that model', () => {
  const policy = classifyUpstreamResult(
    {
      status: 429,
      body: { error: { type: 'rate_limit_error', message: 'Opus usage limit reached for this period' } },
      headers: { 'retry-after': '120' },
    },
    { model: 'claude-opus-4-6', now: 1000 },
  )
  assert.equal(policy.scope, 'model')
  assert.equal(policy.reason, 'opus_rate_limited')
  assert.equal(policy.model, 'claude-opus-4-6')
  assert.equal(policy.decision.scope, 'model')
})

test('#163: per-minute evidence is an RPM cooldown, not an account quota', () => {
  const byText = classifyUpstreamResult(
    {
      status: 429,
      body: { error: { message: 'Number of requests has exceeded your per-minute rate limit' } },
      headers: {},
    },
    { model: 'claude-sonnet-test', now: 1000 },
  )
  const byHeader = classifyUpstreamResult(
    {
      status: 429,
      body: { error: { message: 'limited' } },
      headers: { 'anthropic-ratelimit-requests-remaining': '0' },
    },
    { model: 'claude-sonnet-test', now: 1000 },
  )
  assert.equal(byText.reason, 'rpm_limited')
  assert.equal(byHeader.reason, 'rpm_limited')
  assert.equal(byText.scope, 'account')
})

test('entitlement 429 stops without poisoning pool', () => {
  const policy = classifyUpstreamResult(
    {
      status: 429,
      body: { error: { message: 'Usage credits are required for fast mode' } },
    },
    { model: 'claude-opus-test' },
  )
  assert.equal(policy.scope, 'request')
  assert.equal(policy.action, 'stop')
})

test('wrap Connection error retries the same account', () => {
  const policy = classifyUpstreamResult({
    status: 200,
    ok: false,
    committed: false,
    terminalState: 'incomplete',
    body: { error: { type: 'api_error', message: 'provider error: provider error: Connection error.' } },
  })
  assert.equal(policy.scope, 'worker')
  assert.equal(policy.action, 'continue')
  assert.equal(policy.reason, 'wrap_connection_error')
  assert.equal(policy.retrySameAccount, true)
})

test('committed incomplete stream never switches account', () => {
  const policy = classifyUpstreamResult({
    status: 200,
    ok: false,
    committed: true,
    terminalState: 'incomplete',
  })
  assert.equal(policy.scope, 'stream')
  assert.equal(policy.action, 'stop')
})

test('transport proxy error rotates with proxy cooldown', () => {
  const policy = classifyUpstreamResult(
    {
      status: 0,
      transportError: true,
      body: { error: { code: 'worker_transport_error', message: 'SOCKS proxy dial failed' } },
    },
    { now: 1000 },
  )
  assert.equal(policy.scope, 'proxy')
  assert.equal(policy.action, 'continue-and-cooldown')
})

test('response-header timeout does not cool the account', () => {
  const policy = classifyUpstreamResult(
    {
      status: 502,
      body: {
        error: {
          type: 'api_error',
          code: 'upstream_transport_error',
          message: 'net/http: timeout awaiting response headers',
        },
      },
    },
    { now: 1000 },
  )
  assert.equal(policy.scope, 'provider')
  assert.equal(policy.action, 'continue')
  assert.equal(policy.reason, 'provider_timeout')
  assert.equal(policy.cooldownUntil, null)
  assert.equal(policy.retrySameAccount, true)
  assert.equal(shouldContinue(policy), true)
})

test('generic 502 server error switches units through the circuit, not a 15s cooldown', () => {
  const policy = classifyUpstreamResult(
    {
      status: 502,
      body: { error: { type: 'api_error', message: 'Upstream service temporarily unavailable' } },
    },
    { now: 1000 },
  )
  assert.equal(policy.action, 'continue')
  assert.equal(policy.reason, 'upstream_server_error')
  assert.equal(policy.cooldownUntil, null)
  assert.equal(policy.circuit, true)
  assert.equal(policy.decision.scope, 'unit')
  assert.equal(policy.decision.action, 'next_unit')
  assert.equal(policy.retrySameAccount, false)
  assert.equal(shouldContinue(policy), true)
})

test('incomplete 502 is an empty hop, not account overload', () => {
  const policy = classifyUpstreamResult(
    {
      status: 502,
      terminalState: 'incomplete',
      committed: false,
      body: { type: 'error', error: { type: 'api_error', message: 'provider error' } },
    },
    { now: 1000 },
  )
  assert.equal(policy.scope, 'stream')
  assert.equal(policy.reason, 'empty_response')
  assert.equal(policy.action, 'continue')
  assert.equal(policy.cooldownUntil, null)
  assert.equal(policy.retrySameAccount, true)
})

test('a dead native Claude process fails over without a cooldown or circuit', () => {
  // crag-v2 answers 502 when the VM's Claude process dies before replying,
  // e.g. killed by the container's memory or pids limit. The account is fine.
  for (const error of [
    { type: 'process_error', message: 'Claude process exited (None): Claude native process exited with code None' },
    { type: 'api_error', message: 'Claude process exited (Some(1)): Claude native process exited with code Some(1)' },
  ]) {
    const policy = classifyUpstreamResult({ status: 502, body: { type: 'error', error } }, { now: 1000 })
    assert.equal(policy.action, 'continue', error.type)
    assert.equal(policy.reason, 'worker_process_exit')
    assert.equal(policy.scope, 'worker')
    assert.equal(policy.cooldownUntil, null)
    assert.notEqual(policy.circuit, true)
    assert.equal(policy.retrySameAccount, false)
    assert.equal(shouldContinue(policy), true)
  }
})

test('slot_busy 503 does not park the account', () => {
  const policy = classifyUpstreamResult(
    {
      status: 503,
      body: {
        type: 'error',
        error: { type: 'worker_error', code: 'slot_busy', message: 'rust kernel has no free slot' },
      },
    },
    { now: 1000 },
  )
  assert.equal(policy.action, 'continue')
  assert.equal(policy.reason, 'slot_busy')
  assert.equal(policy.cooldownUntil, null)
  assert.equal(policy.retrySameAccount, false)
})

test('a 502 plan-limit message switches accounts until the reset named in the text', () => {
  const now = Date.parse('2026-09-23T12:37:10Z')
  const policy = classifyUpstreamResult(
    {
      status: 502,
      body: {
        error: {
          type: 'api_error',
          message: "provider error: You've hit your limit · resets 4:20pm (America/Los_Angeles)",
        },
      },
    },
    // An elapsed leftover window reset must lose to the text reset.
    { now, usage: { reset_5h: new Date(now - 3_600_000).toISOString() } },
  )
  assert.equal(policy.action, 'continue-and-cooldown')
  assert.equal(policy.reason, 'account_quota_exhausted')
  assert.equal(policy.cooldownUntil, Date.parse('2026-09-23T23:20:00Z'))
  assert.equal(policy.rememberRefusal, undefined)
  assert.equal(shouldContinue(policy), true)
})

test('200 + streamed plan-limit error is account quota, not http_200 stop', () => {
  const now = Date.parse('2026-09-23T12:37:10Z')
  const policy = classifyUpstreamResult(
    {
      ok: false,
      status: 200,
      committed: false,
      terminalState: 'incomplete',
      body: {
        type: 'error',
        error: {
          type: 'api_error',
          message: "provider error: provider error: You've hit your limit · resets 11am (America/New_York)",
        },
      },
    },
    { now },
  )
  assert.equal(policy.scope, 'account')
  assert.equal(policy.reason, 'account_quota_exhausted')
  assert.equal(policy.cooldownUntil, Date.parse('2026-09-23T15:00:00Z'))
  assert.equal(policy.retrySameAccount, false)
})

test('extra usage required stays a request-scoped entitlement stop', () => {
  const policy = classifyUpstreamResult(
    {
      status: 429,
      body: { type: 'error', error: { type: 'rate_limit_error', message: 'Extra usage required for this model' } },
    },
    { now: 1000 },
  )
  assert.equal(policy.reason, 'entitlement_required')
})

test('empty_response retries the same account', () => {
  const policy = classifyUpstreamResult(
    {
      ok: false,
      status: 502,
      terminalState: 'incomplete',
      body: { type: 'error', error: { type: 'api_error', code: 'empty_response', message: 'no output' } },
    },
    { now: 1000 },
  )
  assert.equal(policy.reason, 'empty_response')
  assert.equal(policy.retrySameAccount, true)
  assert.equal(shouldContinue(policy), true)
})

test('client cancel stops and an upstream reset is not a cancel', () => {
  const cancelled = classifyUpstreamResult(
    {
      ok: false,
      status: 499,
      clientCancelled: true,
      terminalState: 'cancelled',
      body: { type: 'error', error: { code: 'client_cancelled', message: 'Client closed the connection' } },
    },
    { now: 1000 },
  )
  assert.equal(cancelled.reason, 'client_cancelled')
  assert.equal(cancelled.action, 'stop')
  assert.equal(cancelled.retrySameAccount, false)
  const reset = classifyUpstreamResult(
    {
      ok: false,
      status: 0,
      transportError: true,
      body: { type: 'error', error: { code: 'ECONNRESET', message: 'socket hang up' } },
    },
    { now: 1000 },
  )
  assert.notEqual(reset.reason, 'client_cancelled')
})

test('transport timeout is not treated as a dead proxy', () => {
  const policy = classifyUpstreamResult(
    {
      status: 0,
      transportError: true,
      body: { error: { code: 'upstream_transport_error', message: 'SOCKS connection timed out' } },
    },
    { now: 1000 },
  )
  assert.equal(policy.scope, 'worker')
  assert.equal(policy.action, 'continue')
  assert.equal(policy.reason, 'worker_timeout')
  assert.equal(policy.cooldownUntil, null)
})

test('529 stays on the overload column and does not open the unit circuit', () => {
  const policy = classifyUpstreamResult(
    {
      status: 529,
      body: { error: { type: 'overloaded_error', message: 'Overloaded' } },
    },
    { now: 1000 },
  )
  assert.equal(policy.scope, 'provider')
  assert.equal(policy.action, 'continue')
  assert.equal(policy.reason, 'provider_overloaded')
  assert.equal(policy.cooldownUntil, null)
  assert.equal(policy.circuit, undefined)
  assert.equal(policy.decision.action, 'next_unit')
})

test('signature error has one scoped repair', () => {
  const policy = classifyUpstreamResult(
    {
      status: 400,
      body: { error: { message: 'thinking.signature: Field required' } },
    },
    { repaired: false, signatureRepair: true },
  )
  assert.equal(policy.action, 'repair-and-retry')
  const body = repairAnthropicRequest(
    {
      thinking: { type: 'enabled', budget_tokens: 1000 },
      messages: [
        {
          role: 'assistant',
          content: [
            { type: 'thinking', thinking: 'x' },
            { type: 'text', text: 'keep' },
          ],
        },
      ],
    },
    policy,
  )
  assert.equal(body.thinking, undefined)
  assert.deepEqual(body.messages[0].content, [
    { type: 'text', text: 'x' },
    { type: 'text', text: 'keep' },
  ])
  const second = classifyUpstreamResult(
    {
      status: 400,
      body: { error: { message: 'thinking.signature: Field required' } },
    },
    { repaired: true },
  )
  assert.equal(second.action, 'stop')
})

test('invalid thinking signature converts signed blocks to text', () => {
  const policy = classifyUpstreamResult(
    {
      status: 400,
      body: { error: { message: 'messages.1.content.0: Invalid `signature` in `thinking` block' } },
    },
    { signatureRepair: true },
  )
  assert.equal(policy.action, 'repair-and-retry')
  const body = repairAnthropicRequest(
    {
      thinking: { type: 'adaptive' },
      messages: [
        {
          role: 'assistant',
          content: [
            { type: 'thinking', thinking: 'draft', signature: 'bad_sig' },
            { type: 'redacted_thinking', data: 'xx', signature: 'also_bad' },
            { type: 'text', text: 'visible' },
          ],
        },
      ],
    },
    policy,
  )
  assert.equal(body.thinking, undefined)
  assert.deepEqual(body.messages[0].content, [
    { type: 'text', text: 'draft' },
    { type: 'text', text: 'visible' },
  ])
})

test('fable 504 cools only the fable family', () => {
  const policy = classifyUpstreamResult(
    {
      status: 504,
      body: { error: { message: 'timeout awaiting response headers' } },
    },
    { model: 'claude-fable-5', now: 1000 },
  )
  assert.equal(policy.scope, 'model')
  assert.equal(policy.model, 'fable')
  assert.equal(policy.reason, 'fable_timeout')
})

test('7d_oi 429 cools fable family not the account', () => {
  const now = 1_700_000_000_000
  const policy = classifyUpstreamResult(
    {
      status: 429,
      body: { error: { type: 'rate_limit_error', message: 'limited' } },
      headers: {
        'anthropic-ratelimit-unified-7d_oi-status': 'rejected',
        'anthropic-ratelimit-unified-7d_oi-reset': String(now + 90_000),
      },
    },
    { model: 'claude-fable-5[1m]', now },
  )
  assert.equal(policy.scope, 'model')
  assert.equal(policy.model, 'fable')
  assert.equal(policy.cooldownUntil, now + 90_000)
})

test('thinking-only verified hop retries the same account', () => {
  const policy = classifyUpstreamResult({
    ok: true,
    status: 200,
    terminalState: 'verified',
    committed: false,
    body: {
      type: 'message',
      role: 'assistant',
      content: [{ type: 'thinking', thinking: 'plan', signature: 'sig' }],
      stop_reason: null,
    },
  })
  assert.equal(policy.action, 'continue')
  assert.equal(policy.reason, 'incomplete_assistant')
  assert.equal(policy.retrySameAccount, true)
  assert.equal(shouldContinue(policy), true)
})

test('text plus end_turn is success even without ok flag', () => {
  const policy = classifyUpstreamResult({
    ok: true,
    status: 200,
    terminalState: 'verified',
    body: {
      type: 'message',
      role: 'assistant',
      content: [{ type: 'text', text: 'hello' }],
      stop_reason: 'end_turn',
    },
  })
  assert.equal(policy.scope, 'success')
  assert.equal(policy.action, 'complete')
})

test('verified text without stop_reason retries instead of succeeding', () => {
  const policy = classifyUpstreamResult({
    ok: true,
    status: 200,
    terminalState: 'verified',
    committed: false,
    body: {
      type: 'message',
      role: 'assistant',
      content: [{ type: 'text', text: 'partial' }],
    },
  })
  assert.equal(policy.action, 'continue')
  assert.equal(policy.reason, 'incomplete_assistant')
})

test('non-assistant ok envelope is not classified as success', () => {
  const policy = classifyUpstreamResult({
    ok: true,
    status: 200,
    terminalState: 'verified',
    committed: false,
    body: { output_text: 'assembled text', error: { message: 'original upstream failure' } },
  })
  assert.equal(policy.action, 'continue')
  assert.equal(policy.reason, 'incomplete_assistant')
})

test('200 refusal with empty visible output is content_filter, not success', () => {
  const policy = classifyUpstreamResult({
    ok: true,
    status: 200,
    terminalState: 'verified',
    stopReason: 'refusal',
    body: {
      stop_reason: 'refusal',
      content: [{ type: 'thinking', thinking: 'hidden' }],
      usage: { input_tokens: 7582, output_tokens: 12 },
    },
  })
  assert.equal(policy.scope, 'request')
  assert.equal(policy.action, 'stop')
  assert.equal(policy.reason, 'content_filter_refusal')
  assert.equal(policy.rememberRefusal, true)
  assert.equal(policy.refusalTtlMs, 0)
  assert.equal(policy.decision.origin, 'client')
})

test('Usage Policy API Error stops the request and is cached with no expiry', () => {
  const msg =
    'API Error: Claude Code is unable to respond to this request, which appears to violate our Usage Policy (https://www.anthropic.com/legal/aup). Try rephrasing the request or attempting a different approach.'
  for (const status of [400, 502]) {
    const policy = classifyUpstreamResult({
      ok: false,
      status,
      terminalState: 'rejected',
      body: {
        type: 'error',
        error: { type: status === 400 ? 'invalid_request_error' : 'api_error', message: msg },
      },
    })
    assert.equal(policy.action, 'stop', String(status))
    assert.equal(policy.reason, 'usage_policy_refusal')
    assert.equal(policy.scope, 'request')
    assert.equal(policy.rememberRefusal, true)
    assert.equal(policy.refusalTtlMs, 0)
    assert.equal(policy.cooldownUntil, null)
    assert.equal(shouldContinue(policy), false)
    assert.equal(policy.decision.origin, 'client')
    assert.notEqual(policy.action, 'repair-and-retry')
    assert.notEqual(policy.reason, 'invalid_request')
    assert.notEqual(policy.reason, 'provider_pause')
  }
})

test('third-party extra-usage 400 and 503 stop as third_party_client without cooldown or refusal cache', () => {
  const messages = [
    "HTTP 400: Third-party apps now draw from your extra usage, not your plan limits. We've added a $20 credit to get you started.",
    'API Error: 400 {"type":"error","error":{"type":"invalid_request_error","message":"Third-party apps now draw from your extra usage, not your plan limits."}}',
    '400 no third-party apps allowed on subscription',
  ]
  for (const status of [400, 503]) {
    for (const message of messages) {
      const policy = classifyUpstreamResult({
        ok: false,
        status,
        terminalState: 'rejected',
        body: {
          type: 'error',
          error: { type: 'invalid_request_error', code: 'upstream_invalid_request', message },
        },
      })
      assert.equal(policy.action, 'stop', `${status} ${message}`)
      assert.equal(policy.reason, 'third_party_client')
      assert.equal(policy.scope, 'request')
      assert.equal(policy.rememberRefusal, undefined)
      assert.equal(policy.cooldownUntil, null)
      assert.equal(policy.retrySameAccount, false)
      assert.equal(policy.circuit, undefined)
      assert.equal(policy.decision.origin, 'client')
      assert.equal(shouldContinue(policy), false)
      assert.notEqual(policy.reason, 'invalid_request')
      assert.notEqual(policy.reason, 'provider_overloaded')
      assert.notEqual(policy.reason, 'entitlement_required')
    }
  }
})

test('content policy codes cache the prompt even when the kernel renames the code', () => {
  const policy = classifyUpstreamResult({
    ok: false,
    status: 400,
    body: {
      type: 'error',
      error: {
        type: 'invalid_request_error',
        code: 'upstream_invalid_request',
        upstream_code: 'cyber_policy',
        message: 'blocked',
      },
    },
  })
  assert.equal(policy.reason, 'content_policy_refusal')
  assert.equal(policy.action, 'stop')
  assert.equal(policy.rememberRefusal, true)
  assert.equal(policy.refusalTtlMs, 0)
  assert.equal(policy.decision.origin, 'client')
  assert.equal(shouldContinue(policy), false)
})

test('assistant prefill 400 is repairable', () => {
  const policy = classifyUpstreamResult({
    status: 400,
    body: { error: { message: 'Conversation must end with a user message' } },
  })
  assert.equal(policy.action, 'repair-and-retry')
  assert.equal(policy.reason, 'prefill_repairable')
  const body = repairAnthropicRequest(
    {
      messages: [
        { role: 'user', content: [{ type: 'text', text: 'hi' }] },
        { role: 'assistant', content: [{ type: 'text', text: 'hello' }] },
      ],
    },
    policy,
  )
  assert.equal(body.messages.at(-1).role, 'user')
})

test('invalid encrypted_content flattens the replayed search history once', () => {
  const result = {
    status: 400,
    body: { error: { message: 'messages.1.content.0: Invalid `encrypted_content` in `search_result` block' } },
  }
  const policy = classifyUpstreamResult(result)
  assert.equal(policy.action, 'repair-and-retry')
  assert.equal(policy.reason, 'search_repairable')
  const body = repairAnthropicRequest(
    {
      messages: [
        { role: 'user', content: [{ type: 'text', text: '搜索最新公告' }] },
        {
          role: 'assistant',
          content: [
            { type: 'server_tool_use', id: 'srvtoolu_1', name: 'web_search', input: { query: 'news' } },
            {
              type: 'web_search_tool_result',
              tool_use_id: 'srvtoolu_1',
              content: [{ type: 'web_search_result', title: 'T', url: 'https://a.co', encrypted_content: 'AAAA' }],
            },
          ],
        },
        { role: 'user', content: [{ type: 'text', text: '继续' }] },
      ],
    },
    policy,
  )
  assert.equal(JSON.stringify(body).includes('encrypted_content'), false)
  assert.equal(
    body.messages[1].content.every((block) => block.type === 'text'),
    true,
  )

  assert.equal(classifyUpstreamResult(result, { repaired: true }).action, 'stop')
})

test('401 with refresh asks for one same-unit refresh instead of permanent revoke', () => {
  const policy = classifyUpstreamResult(
    {
      status: 401,
      body: { error: { message: 'invalid or expired credentials' } },
    },
    { hasRefresh: true, oauth401CooldownMs: 20_000 },
  )
  assert.equal(policy.scope, 'credential')
  assert.equal(policy.action, 'continue')
  assert.equal(policy.reason, 'oauth_refresh_required')
  assert.equal(policy.cooldownUntil, null)
  assert.equal(policy.retrySameAccount, true)
  assert.equal(policy.decision.action, 'retry_same')
  assert.equal(policy.decision.credentialRefreshNeeded, true)
  assert.equal(shouldContinue(policy), true)
})

test('401 revoked message is oauth_revoked', () => {
  const policy = classifyUpstreamResult(
    {
      status: 401,
      body: { error: { message: 'OAuth access token has been revoked' } },
    },
    {
      hasRefresh: true,
      credentialGeneration: 7,
      priorAuth401Generation: 7,
    },
  )
  assert.equal(policy.scope, 'account')
  assert.equal(policy.action, 'continue-and-cooldown')
  assert.equal(policy.reason, 'oauth_revoked')
  assert.equal(shouldContinue(policy), true)
})

test('wrap incomplete 401 with null request_id is not grant death', () => {
  const policy = classifyUpstreamResult(
    {
      ok: false,
      status: 200,
      committed: true,
      terminalState: 'incomplete',
      body: {
        error: {
          type: 'authentication_error',
          code: 'upstream_stream_incomplete',
          message:
            'provider error: provider error: 401 {"type":"error","error":{"type":"authentication_error","message":"OAuth access token has been revoked."},"request_id":null} · api_error · upstream_stream_incomplete',
        },
      },
    },
    { hasRefresh: true },
  )
  assert.equal(policy.reason, 'oauth_unconfirmed')
  assert.equal(policy.action, 'stop')
  assert.equal(policy.cooldownUntil, null)
})

test('confirmed 401 revoked still parks the grant', () => {
  const policy = classifyUpstreamResult(
    {
      ok: false,
      status: 401,
      terminalState: 'rejected',
      body: {
        error: {
          type: 'authentication_error',
          message: 'OAuth access token has been revoked.',
          request_id: 'req_live',
        },
      },
    },
    { hasRefresh: true },
  )
  assert.equal(policy.reason, 'oauth_revoked')
  assert.equal(policy.action, 'continue-and-cooldown')
})

test('401 without refresh disables the grant and keeps failover', () => {
  const policy = classifyUpstreamResult(
    {
      status: 401,
      body: { error: { message: 'invalid or expired credentials' } },
    },
    { hasRefresh: false },
  )
  assert.equal(policy.scope, 'account')
  assert.equal(policy.action, 'continue-and-cooldown')
  assert.equal(policy.reason, 'oauth_no_refresh')
  assert.equal(policy.cooldownUntil, Number.MAX_SAFE_INTEGER)
  assert.equal(shouldContinue(policy), true)
})

test('fable 403 is plan denied and does not park the credential', () => {
  const policy = classifyUpstreamResult(
    {
      status: 403,
      body: { error: { type: 'permission_error', message: 'permission denied' } },
    },
    { model: 'claude-fable-5' },
  )
  assert.equal(policy.reason, 'fable_plan_denied')
  assert.equal(policy.action, 'continue')
  assert.equal(policy.mark_tier, 'pro')
  assert.equal(policy.retrySameAccount, false)
  assert.equal(policy.cooldownUntil, null)
  assert.equal(shouldContinue(policy), true)
})

test('non-fable 403 still cools the credential', () => {
  const now = 1_700_000_000_000
  const policy = classifyUpstreamResult(
    {
      status: 403,
      body: { error: { type: 'permission_error', message: 'permission denied' } },
    },
    { model: 'claude-sonnet-5', now, oauth401CooldownMs: 20_000 },
  )
  assert.equal(policy.reason, 'permission_denied')
  assert.equal(policy.action, 'continue-and-cooldown')
  assert.equal(policy.scope, 'credential')
})

test('empty thinking history after repair gets a placeholder', () => {
  const body = repairAnthropicRequest(
    {
      messages: [
        {
          role: 'assistant',
          content: [{ type: 'thinking', thinking: '', signature: 'x' }],
        },
      ],
    },
    { action: 'repair-and-retry' },
  )
  assert.deepEqual(body.messages[0].content, [{ type: 'text', text: '(assistant content removed)' }])
})

const SIGNATURE_400 = {
  status: 400,
  body: {
    error: {
      type: 'invalid_request_error',
      message: 'messages.1.content.0.thinking: The `signature` field is invalid',
    },
  },
}

test('signature 400 is passed through by default', () => {
  const policy = classifyUpstreamResult(SIGNATURE_400, { model: 'claude-sonnet-5' })
  assert.equal(policy.reason, 'invalid_request')
  assert.equal(policy.action, 'stop')
  assert.equal(shouldContinue(policy), false)
})

test('signatureRepair=true repairs and retries the signature 400', () => {
  const policy = classifyUpstreamResult(SIGNATURE_400, {
    model: 'claude-sonnet-5',
    signatureRepair: true,
  })
  assert.equal(policy.reason, 'signature_repairable')
  assert.equal(policy.action, 'repair-and-retry')
})

test('signatureRepair=false passes the upstream signature 400 back to the caller', () => {
  const policy = classifyUpstreamResult(SIGNATURE_400, {
    model: 'claude-sonnet-5',
    signatureRepair: false,
  })
  assert.equal(policy.reason, 'invalid_request')
  assert.equal(policy.action, 'stop')
  assert.equal(shouldContinue(policy), false)
})

test('signatureRepair=false leaves the other 400 repairs alone', () => {
  const policy = classifyUpstreamResult(
    {
      status: 400,
      body: { error: { message: 'Invalid `encrypted_content` in `search_result` block' } },
    },
    { model: 'claude-sonnet-5', signatureRepair: false },
  )
  assert.equal(policy.reason, 'search_repairable')
  assert.equal(policy.action, 'repair-and-retry')
})

test('org OAuth refusal pauses the seat and hops instead of returning the 403', () => {
  const message = 'OAuth authentication is currently not allowed for this organization.'
  const policy = classifyUpstreamResult(
    { status: 403, terminalState: 'rejected', body: { error: { type: 'permission_error', message } } },
    { model: 'claude-opus-test' },
  )
  assert.equal(policy.reason, 'organization_disabled')
  assert.equal(policy.scope, 'account')
  assert.equal(policy.action, 'continue')
  assert.equal(policy.cooldownUntil, null)
  assert.equal(policy.retrySameAccount, false)
  assert.equal(policy.pauseSchedule, true)
  assert.deepEqual(policy.detail, { status: 403, message })
  assert.equal(policy.decision.action, 'next_unit')
  assert.equal(shouldContinue(policy), true)
})

test('org refusal after downstream commit still pauses but stops the request', () => {
  const policy = classifyUpstreamResult({
    status: 403,
    committed: true,
    body: {
      error: {
        type: 'permission_error',
        message: 'OAuth authentication is currently not allowed for this organization.',
      },
    },
  })
  assert.equal(policy.reason, 'organization_disabled')
  assert.equal(policy.pauseSchedule, true)
  assert.equal(shouldContinue(policy), false)
})

test('disabled organization 400 is an org pause, not an invalid request', () => {
  const policy = classifyUpstreamResult({
    status: 400,
    body: { error: { type: 'invalid_request_error', message: 'This organization has been disabled.' } },
  })
  assert.equal(policy.reason, 'organization_disabled')
  assert.equal(policy.pauseSchedule, true)
  assert.equal(shouldContinue(policy), true)
})

test('Anthropic account verification pauses the seat and hops, for every model', () => {
  const message =
    "Your account can't receive replies from Claude right now. You can find the next step in the " +
    'Anthropic Verification Portal: https://portal.anthropic.com/verify?org=00000000-0000-0000-0000-000000000000'
  for (const model of ['claude-opus-5-5', 'claude-fable-5-2']) {
    const result = { status: 403, terminalState: 'rejected', body: { error: { type: 'permission_error', message } } }
    const policy = classifyUpstreamResult(result, { model })
    assert.equal(policy.reason, 'account_verification')
    assert.equal(policy.pauseSchedule, true)
    assert.equal(policy.cooldownUntil, null)
    assert.deepEqual(policy.detail, { status: 403, message })
    assert.equal(shouldContinue(policy), true)
    assert.equal(shouldContinue(classifyUpstreamResult({ ...result, committed: true }, { model })), false)
  }
  // Recoverable: must not become a permanent_ban.
  assert.equal(
    classifyErrorClass({ status: 403, reason: 'account_verification', upstreamType: 'permission_error' }),
    'auth_error',
  )
  const plain = classifyUpstreamResult({
    status: 403,
    body: { error: { type: 'permission_error', message: 'Forbidden' } },
  })
  assert.equal(plain.reason, 'permission_denied')
})

test('a slot that cannot refresh its credential hops instead of blaming the request', () => {
  const now = 1_700_000_000_000
  const policy = classifyUpstreamResult(
    {
      ok: false,
      status: 400,
      credential_ensure_failed: true,
      terminalState: 'rejected',
      body: {
        type: 'error',
        error: { type: 'worker_error', code: 'refresh_failed', message: 'OAuth refresh failed' },
      },
    },
    { model: 'claude-opus-test', now },
  )
  assert.equal(policy.reason, 'credential_refresh_failed')
  assert.notEqual(policy.reason, 'invalid_request')
  assert.equal(policy.scope, 'account')
  assert.equal(policy.action, 'continue-and-cooldown')
  assert.equal(policy.cooldownUntil, now + CREDENTIAL_ENSURE_COOLDOWN_MS)
  assert.equal(policy.retrySameAccount, false)
  assert.equal(shouldContinue(policy), true)
})

test('a credential ensure failure that already committed is not replayed', () => {
  const policy = classifyUpstreamResult({
    ok: false,
    status: 400,
    committed: true,
    credential_ensure_failed: true,
    body: { error: { type: 'worker_error', code: 'refresh_failed', message: 'OAuth refresh failed' } },
  })
  assert.equal(policy.action, 'stop')
  assert.equal(shouldContinue(policy), false)
})

test('fatal credential ensure escalation stays on permanent oauth_revoked', () => {
  const policy = classifyUpstreamResult({
    ok: false,
    status: 401,
    credential_ensure_failed: true,
    terminalState: 'rejected',
    body: {
      type: 'error',
      error: {
        type: 'authentication_error',
        code: 'oauth_revoked',
        message: 'OAuth access token has been revoked',
      },
    },
  })
  assert.equal(policy.reason, 'oauth_revoked')
  assert.notEqual(policy.reason, 'credential_refresh_failed')
  assert.equal(policy.cooldownUntil, Number.MAX_SAFE_INTEGER)
  assert.equal(shouldContinue(policy), true)
})

test('native launch permission errors stop at the worker without overload classification', () => {
  const result = {
    status: 502,
    body: {
      error: {
        code: 'upstream_error',
        message:
          'Claude native launch failed (guest identity requires user/mount namespaces and bind-mount permissions): Permission denied (os error 13)',
      },
    },
  }
  const policy = classifyUpstreamResult(result)
  assert.equal(policy.scope, 'worker')
  assert.equal(policy.reason, 'native_launch_permission_denied')
  assert.equal(policy.action, 'stop')
  assert.equal(policy.cooldownUntil, null)
  assert.equal(policy.retrySameAccount, false)
})

test('non-permission native launch failures remain local worker errors', () => {
  const body = {
    error: { code: 'upstream_error', message: 'Claude native launch failed: No such file or directory (os error 2)' },
  }
  const policy = classifyUpstreamResult({ status: 502, body })
  assert.equal(policy.reason, 'native_launch_failed')
  assert.equal(policy.scope, 'worker')
  assert.equal(policy.action, 'stop')
  assert.equal(policy.circuit, undefined)
  assert.equal(body.error.code, 'upstream_error')
})

test('explicit overload errors retain overload classification', () => {
  for (const status of [502, 529]) {
    const policy = classifyUpstreamResult({ status, body: { error: { message: 'Overloaded' } } })
    assert.equal(policy.reason, 'provider_overloaded')
  }
})

test('fable usage-credits 429 moves on and marks the account, not the request', () => {
  for (const message of ['Usage credits are required for this model.', 'Extra usage required for this model']) {
    const policy = classifyUpstreamResult(
      { status: 429, body: { type: 'error', error: { type: 'rate_limit_error', message } } },
      { model: 'claude-fable-5-2', now: 1000 },
    )
    assert.equal(policy.reason, 'fable_credits_required')
    assert.equal(policy.scope, 'account')
    assert.equal(policy.action, 'continue')
    assert.equal(policy.retrySameAccount, false)
    assert.equal(policy.cooldownUntil, null)
  }
  const fast = classifyUpstreamResult(
    { status: 429, body: { error: { message: 'Usage credits are required for fast mode' } } },
    { model: 'claude-fable-5-2' },
  )
  assert.equal(fast.reason, 'entitlement_required')
})

function cragPreFirstFrame502(error, bodyError = error, overrides = {}) {
  return {
    ok: false,
    status: 502,
    upstreamStatus: 200,
    via: 'rust-kernel-stream',
    nativeHandoff: true,
    committed: false,
    firstByteAt: null,
    firstByteMs: null,
    ttftMs: null,
    terminalState: 'incomplete',
    transportError: false,
    providerResult: {
      type: 'kin_provider_result',
      schema_version: 2,
      source: 'crag',
      provider_complete: false,
      usage_complete: false,
      http_status: null,
      public_status: 502,
      error,
    },
    body: {
      type: 'error',
      error: bodyError,
    },
    ...overrides,
  }
}

test('#1562: CRAG nativeHandoff pre-first-frame 502 splice_rst cools proxy without same-account retry', () => {
  const now = 1_700_000_000_000
  const providerError = {
    type: 'transport_error',
    message:
      'splice_rst dest=api.anthropic.com:443: read tcp 10.0.0.2:41234->198.51.100.9:1080: connection reset by peer',
  }
  for (const bodyError of [providerError, { type: 'api_error', message: 'provider error' }]) {
    const result = cragPreFirstFrame502(providerError, bodyError)
    assert.equal(isPreFirstFrameTransportFailure(result), true)
    const policy = classifyUpstreamResult(result, { now })
    assert.equal(policy.scope, 'proxy')
    assert.equal(policy.action, 'continue-and-cooldown')
    assert.equal(policy.reason, 'proxy_transport_failure')
    assert.equal(policy.cooldownUntil, now + 60_000)
    assert.equal(policy.retrySameAccount, false)
    assert.equal(policy.decision.action, 'next_unit')
    assert.equal(shouldContinue(policy), true)
  }
})

test('#1562: CRAG pre-first-frame 502 SOCKS5 i/o timeout cools proxy instead of retrying as provider_timeout', () => {
  const now = 1_700_000_000_000
  const socksTimeout = {
    type: 'transport_error',
    message: 'socks_dial dest=api.anthropic.com:443: read SOCKS5 greeting: i/o timeout',
  }
  for (const model of ['claude-sonnet-4-5', 'claude-fable-5-2']) {
    for (const bodyError of [socksTimeout, { type: 'api_error', message: 'provider error' }]) {
      const result = cragPreFirstFrame502(socksTimeout, bodyError)
      const policy = classifyUpstreamResult(result, { model, now })
      assert.equal(policy.scope, 'proxy', model)
      assert.equal(policy.action, 'continue-and-cooldown', model)
      assert.equal(policy.reason, 'proxy_transport_failure', model)
      assert.equal(policy.cooldownUntil, now + 60_000, model)
      assert.equal(policy.retrySameAccount, false, model)
      assert.equal(policy.decision.action, 'next_unit', model)
      assert.equal(shouldContinue(policy), true, model)
    }
  }
})

test('#1562: pre-first-frame generic transport_error 502 switches units and counts toward circuit', () => {
  const now = 1_700_000_000_000
  const cases = [
    [
      'crag nativeHandoff transport_error',
      cragPreFirstFrame502({ type: 'transport_error', message: 'unexpected EOF writing request body' }),
    ],
    [
      'crag v2 provider_complete=false http_status=null',
      cragPreFirstFrame502({ type: 'api_error', message: 'upstream HTTP/2 stream error' }),
    ],
    [
      'non-nativeHandoff SSE code=transport_error',
      {
        ok: false,
        status: 502,
        nativeHandoff: false,
        committed: false,
        firstByteAt: null,
        terminalState: 'incomplete',
        transportError: false,
        providerResult: null,
        body: {
          type: 'error',
          error: { type: 'api_error', code: 'transport_error', message: 'unexpected EOF writing request body' },
        },
      },
    ],
  ]
  for (const [label, result] of cases) {
    assert.equal(isPreFirstFrameTransportFailure(result), true, label)
    const policy = classifyUpstreamResult(result, { now })
    assert.equal(policy.scope, 'worker', label)
    assert.equal(policy.action, 'continue', label)
    assert.equal(policy.reason, 'upstream_network_error', label)
    assert.equal(policy.cooldownUntil, null, label)
    assert.equal(policy.retrySameAccount, false, label)
    assert.equal(policy.circuit, true, label)
    assert.equal(policy.decision.scope, 'unit', label)
    assert.equal(policy.decision.action, 'next_unit', label)
    assert.equal(shouldContinue(policy), true, label)
  }
})

test('#1562: committed or post-first-byte streams are not classified as pre-first-frame transport failures', () => {
  const now = 1_700_000_000_000
  const spliceError = {
    type: 'transport_error',
    message: 'splice_rst dest=api.anthropic.com:443: connection reset by peer',
  }
  const committedResult = cragPreFirstFrame502(spliceError, spliceError, {
    committed: true,
    firstByteAt: now - 50,
  })
  assert.equal(isPreFirstFrameTransportFailure(committedResult), false)
  const committedPolicy = classifyUpstreamResult(committedResult, { now })
  assert.equal(committedPolicy.action, 'stop')
  assert.equal(committedPolicy.reason, 'downstream_committed_or_incomplete')

  const verifiedPostFirstByte = cragPreFirstFrame502(spliceError, spliceError, {
    committed: false,
    firstByteAt: now - 50,
    firstByteMs: 50,
  })
  assert.equal(isPreFirstFrameTransportFailure(verifiedPostFirstByte), false)
  const postFirstBytePolicy = classifyUpstreamResult(verifiedPostFirstByte, { now })
  assert.equal(postFirstBytePolicy.reason, 'empty_response')
  assert.equal(postFirstBytePolicy.scope, 'stream')

  const postFirstByteSocksTimeout = cragPreFirstFrame502(
    { type: 'transport_error', message: 'socks_dial dest=api.anthropic.com:443: read SOCKS5 greeting: i/o timeout' },
    { type: 'transport_error', message: 'socks_dial dest=api.anthropic.com:443: read SOCKS5 greeting: i/o timeout' },
    { committed: false, firstByteAt: now - 50 },
  )
  assert.equal(classifyUpstreamResult(postFirstByteSocksTimeout, { now }).reason, 'provider_timeout')
})

test('upstream 400/403 count toward unit circuit while local validation, refusals, license and first repairable 400 do not', () => {
  const now = 1_700_000_000_000

  // Upstream generic 400 stops (no failover) and counts toward circuit.
  const generic400 = classifyUpstreamResult(
    { status: 400, body: { error: { type: 'invalid_request_error', message: 'bad upstream payload' } } },
    { model: 'claude-sonnet-5', now },
  )
  assert.equal(generic400.action, 'stop')
  assert.equal(generic400.reason, 'invalid_request')
  assert.equal(generic400.circuit, true)
  assert.equal(shouldContinue(generic400), false)

  // First-attempt repairable 400 does NOT count; post-repair 400 DOES count.
  const firstRepairable = classifyUpstreamResult(
    { status: 400, body: { error: { message: 'Conversation must end with a user message' } } },
    { repaired: false, now },
  )
  assert.equal(firstRepairable.action, 'repair-and-retry')
  assert.equal(firstRepairable.circuit, undefined)
  const postRepair400 = classifyUpstreamResult(
    { status: 400, body: { error: { message: 'Conversation must end with a user message' } } },
    { repaired: true, now },
  )
  assert.equal(postRepair400.action, 'stop')
  assert.equal(postRepair400.reason, 'invalid_request')
  assert.equal(postRepair400.circuit, true)

  // Upstream 400 credential_ensure_failed and organization_disabled count toward circuit.
  const ensure400 = classifyUpstreamResult(
    {
      status: 400,
      credential_ensure_failed: true,
      body: { error: { type: 'worker_error', code: 'refresh_failed', message: 'OAuth refresh failed' } },
    },
    { now },
  )
  assert.equal(ensure400.reason, 'credential_refresh_failed')
  assert.equal(ensure400.circuit, true)

  const org400 = classifyUpstreamResult(
    { status: 400, body: { error: { message: 'This organization has been disabled.' } } },
    { now },
  )
  assert.equal(org400.reason, 'organization_disabled')
  assert.equal(org400.circuit, true)

  const org401 = classifyUpstreamResult(
    { status: 401, body: { error: { message: 'This organization has been disabled.' } } },
    { now },
  )
  assert.equal(org401.reason, 'organization_disabled')
  assert.equal(org401.circuit, undefined)

  // Upstream 403s count toward circuit.
  for (const [label, result, opts] of [
    [
      'permission_denied',
      { status: 403, body: { error: { type: 'permission_error', message: 'permission denied' } } },
      { model: 'claude-sonnet-5', now },
    ],
    [
      'proxy_or_edge_forbidden',
      { status: 403, body: { error: { message: '<html>Cloudflare blocked</html>' } } },
      { model: 'claude-sonnet-5', now },
    ],
    [
      'fable_plan_denied',
      { status: 403, body: { error: { type: 'permission_error', message: 'permission denied' } } },
      { model: 'claude-fable-5', now },
    ],
    [
      'organization_disabled_403',
      {
        status: 403,
        body: { error: { message: 'OAuth authentication is currently not allowed for this organization.' } },
      },
      { model: 'claude-sonnet-5', now },
    ],
  ]) {
    const policy = classifyUpstreamResult(result, opts)
    assert.equal(policy.circuit, true, label)
  }

  // Local validation / capability / refusal / license 400 & 403 do NOT count toward circuit.
  for (const [label, result] of [
    [
      'invalid_kernel_request',
      { status: 400, body: { error: { code: 'invalid_kernel_request', message: 'bad field' } } },
    ],
    [
      'unsupported_capability',
      { status: 400, body: { error: { code: 'unsupported_capability', message: 'unsupported' } } },
    ],
    [
      'thinking_incompatible',
      { status: 400, body: { error: { code: 'thinking_incompatible', message: 'budget too large' } } },
    ],
    [
      'usage_policy_refusal',
      {
        status: 400,
        body: {
          error: {
            message:
              'API Error: Claude Code is unable to respond to this request, which appears to violate our Usage Policy.',
          },
        },
      },
    ],
    ['content_policy_refusal', { status: 400, body: { error: { upstream_code: 'cyber_policy', message: 'blocked' } } }],
    ['license_required', { status: 403, body: { error: { code: 'license_required', message: 'no license' } } }],
  ]) {
    const policy = classifyUpstreamResult(result, { model: 'claude-sonnet-5', now })
    assert.equal(policy.circuit, undefined, label)
  }
})

test('deterministic request-schema 400s stop without tripping unit circuits', () => {
  const now = 1_700_000_000_000
  for (const [label, message] of [
    ['advisor_extra_input_schema', 'tools.0.advisor_20260301.input_schema: Extra inputs are not permitted'],
    [
      'advisor_missing_beta_tag',
      "tools.0: Input tag 'advisor_20260301' found using 'type' does not match any of the expected tags: 'bash_20250124'",
    ],
    ['field_required', 'messages.0.content: Field required'],
    ['type_validation', 'max_tokens: Input should be a valid integer'],
    ['unknown_extra_input', 'tools.1.custom.foo: Extra inputs are not permitted'],
  ]) {
    const policy = classifyUpstreamResult(
      { status: 400, body: { error: { type: 'invalid_request_error', message } } },
      { model: 'claude-sonnet-5', now },
    )
    assert.equal(policy.scope, 'request', label)
    assert.equal(policy.action, 'stop', label)
    assert.equal(policy.reason, 'invalid_request_schema', label)
    assert.equal(policy.cooldownUntil, null, label)
    assert.equal(policy.circuit, undefined, label)
    assert.equal(shouldContinue(policy), false, label)
  }
})

test('Requirement 4: 503 local storage / WAL / queue faults route on worker without account overload cooldown', () => {
  const now = 1_700_000_000_000
  for (const [label, body, expectedReason, expectedCircuit] of [
    [
      'continuation_storage_error',
      { error: { type: 'continuation_storage_error', message: 'ENOSPC: no space left on device' } },
      'continuation_storage_error',
      true,
    ],
    [
      'tool_grant_wal_503_overloaded',
      { error: { type: 'overloaded_error', message: 'append tool grant WAL failed: disk is full' } },
      'tool_grant_storage_error',
      true,
    ],
    [
      'generic_disk_full',
      { error: { type: 'api_error', message: 'sqlite_full: database or disk is full' } },
      'storage_unavailable',
      true,
    ],
    [
      'runtime_queue_full',
      { error: { type: 'overloaded_error', message: 'runtime queue is full' } },
      'runtime_queue_full',
      undefined,
    ],
  ]) {
    const policy = classifyUpstreamResult({ status: 503, body }, { model: 'claude-sonnet-5', now })
    assert.equal(policy.scope, 'worker', label)
    assert.equal(policy.action, 'continue', label)
    assert.equal(policy.reason, expectedReason, label)
    assert.equal(policy.retrySameAccount, false, label)
    assert.equal(policy.cooldownUntil, null, label)
    assert.equal(policy.circuit, expectedCircuit, label)
  }

  const genuineOverload = classifyUpstreamResult(
    { status: 503, body: { error: { type: 'overloaded_error', message: 'upstream overloaded' } } },
    { model: 'claude-sonnet-5', now },
  )
  assert.equal(genuineOverload.scope, 'provider')
  assert.equal(genuineOverload.reason, 'provider_overloaded')
  assert.equal(genuineOverload.cooldownUntil, null)
  assert.equal(genuineOverload.circuit, true)

  const generic503 = classifyUpstreamResult(
    { status: 503, body: { error: { type: 'api_error', message: 'upstream down' } } },
    { model: 'claude-sonnet-5', now },
  )
  assert.equal(generic503.scope, 'provider')
  assert.equal(generic503.reason, 'upstream_server_error')
  assert.equal(generic503.cooldownUntil, null)
  assert.equal(generic503.circuit, true)
})

test('CRAG license_invalid stops by default, fails over once without cooldown after hop retry, and stops if committed', () => {
  const body = {
    type: 'error',
    error: {
      type: 'license_invalid',
      message: 'The license or encrypted package is invalid. Obtain an authentic replacement.',
    },
  }
  const direct = classifyUpstreamResult({ ok: false, status: 403, committed: false, body })
  assert.equal(direct.scope, 'request')
  assert.equal(direct.action, 'stop')
  assert.equal(direct.reason, 'license_invalid')
  assert.equal(direct.cooldownUntil, null)

  const afterHopRetry = classifyUpstreamResult({
    ok: false,
    status: 403,
    committed: false,
    license_retried: true,
    body,
  })
  assert.equal(afterHopRetry.scope, 'worker')
  assert.equal(afterHopRetry.action, 'continue')
  assert.equal(afterHopRetry.reason, 'license_invalid')
  assert.equal(afterHopRetry.retrySameAccount, false)
  assert.equal(afterHopRetry.cooldownUntil, null)

  const committed = classifyUpstreamResult({
    ok: false,
    status: 403,
    committed: true,
    license_retried: true,
    body,
  })
  assert.equal(committed.action, 'stop')
})

test('shared unit-decision primitives cover grant revocations, proxy 403s, and stateEffect', async () => {
  const { attachFailureDecision, isGrantRevokedText } = await import('../../src/lib/pool/unit-decision.mjs')
  const { isProxyEdge403Text } = await import('../../src/lib/pool/upstream-error-policy.mjs')

  for (const sample of [
    'Token has been revoked',
    'token_revoked',
    'Encountered invalidated oauth token for user',
    'oauth_revoked',
    'invalid_grant',
    'oauth_invalid_grant',
  ]) {
    assert.equal(isGrantRevokedText(sample), true, sample)
  }
  assert.equal(isGrantRevokedText('temporary upstream timeout'), false)

  assert.equal(isProxyEdge403Text('<!doctype html><title>Just a moment...</title>'), true)
  assert.equal(isProxyEdge403Text('Cloudflare Ray ID: 123'), true)
  assert.equal(isProxyEdge403Text('forbidden by proxy'), true)
  assert.equal(isProxyEdge403Text('permission_error: forbidden'), false)

  assert.equal(
    attachFailureDecision({ scope: 'worker', action: 'continue', reason: 'worker_process_exit' }).decision.stateEffect,
    'none',
  )
  assert.equal(
    attachFailureDecision({ scope: 'key', action: 'continue-and-cooldown', cooldownUntil: Date.now() + 60_000 })
      .decision.stateEffect,
    'cooldown_key',
  )
  assert.equal(
    attachFailureDecision({ scope: 'account', action: 'continue-and-cooldown', cooldownUntil: Date.now() + 30_000 })
      .decision.stateEffect,
    'cooldown_account',
  )
  assert.equal(
    attachFailureDecision({ scope: 'provider', action: 'continue', circuit: true, reason: 'provider_overloaded' })
      .decision.stateEffect,
    'circuit',
  )
  assert.equal(
    attachFailureDecision({ scope: 'account', action: 'continue', reason: 'oauth_revoked' }).decision.stateEffect,
    'unschedulable',
  )

  const procExit = classifyUpstreamResult({
    status: 503,
    body: { error: { type: 'process_error', message: 'crag-v2 exited with code 137' } },
  })
  assert.equal(procExit.reason, 'worker_process_exit')
  assert.equal(Boolean(procExit.circuit), false)
  assert.equal(procExit.decision.stateEffect, 'none')
})

test('CRAG 409 principal_identity_drift fails over as worker error and is not classified as client4xx', () => {
  const now = 1_700_000_000_000
  const drifted = {
    ok: false,
    status: 409,
    committed: false,
    body: {
      type: 'error',
      error: {
        type: 'principal_identity_drift',
        message:
          'incoming credential account_uuid (0838af1d-a390-4ac7-87df-f3b91e67bbf5) drifted from locked principal (8be755aa-455e-494a-95fc-5e61c5c2c7d9)',
      },
    },
  }
  const policy = classifyUpstreamResult(drifted, { now })
  assert.equal(policy.scope, 'worker')
  assert.equal(policy.action, 'continue')
  assert.equal(policy.reason, 'principal_identity_drift')
  assert.equal(policy.retrySameAccount, false)
  assert.equal(policy.circuit, true)
  assert.equal(policy.cooldownUntil, null)
  assert.equal(shouldContinue(policy), true)
  assert.equal(
    classifyErrorClass({ status: 409, errorCode: 'principal_identity_drift', reason: policy.reason }),
    'server5xx',
  )

  // Generic upstream 409 (not principal_identity_drift) still stops as a request error.
  const other409 = classifyUpstreamResult(
    {
      ok: false,
      status: 409,
      committed: false,
      body: { type: 'error', error: { type: 'invalid_request_error', message: 'conflict' } },
    },
    { now },
  )
  assert.equal(other409.action, 'stop')
  assert.equal(other409.scope, 'request')
})

test('classifyErrorClass maps 400 credential refresh failures to auth_error without breaking client4xx (#3123)', () => {
  for (const [errorCode, reason] of [
    ['refresh_failed', 'credential_refresh_failed'],
    ['credential_refresh_failed', 'credential_refresh_failed'],
    ['oauth_refresh_failed', 'oauth_refresh_failed'],
    ['invalid_refresh_token', ''],
    ['credential_required', ''],
  ]) {
    assert.equal(
      classifyErrorClass({
        status: 400,
        errorCode,
        reason,
        upstreamType: 'worker_error',
      }),
      'auth_error',
      `expected auth_error for errorCode=${errorCode} reason=${reason}`,
    )
  }

  for (const [errorCode, reason, upstreamType] of [
    ['invalid_request_error', '', 'invalid_request_error'],
    ['bad_request', 'bad_request', ''],
    ['', '', ''],
  ]) {
    assert.equal(
      classifyErrorClass({
        status: 400,
        errorCode,
        reason,
        upstreamType,
      }),
      'client4xx',
      `expected client4xx for errorCode=${errorCode} reason=${reason}`,
    )
  }
})

test('classifyErrorClass maps proxy-scoped and edge 403 failures to transport instead of auth_error', () => {
  for (const input of [
    { status: 403, reason: 'proxy_or_edge_forbidden', scope: 'proxy' },
    { status: 403, reason: 'proxy_or_edge_forbidden' },
    { status: 403, errorCode: 'proxy_edge_403' },
    { status: 403, scope: 'proxy', errorCode: 'forbidden' },
    { status: 502, reason: 'proxy_transport_failure' },
  ]) {
    assert.equal(classifyErrorClass(input), 'transport', JSON.stringify(input))
  }
  assert.equal(
    classifyErrorClass({ status: 403, errorCode: 'permission_error', reason: 'permission_denied' }),
    'auth_error',
  )
  for (const snippet of [
    'Please complete the captcha check',
    'cf-turnstile verification required',
    '/cdn-cgi/challenge-platform/h/b/orchestrate',
  ]) {
    const policy = classifyUpstreamResult(
      { ok: false, status: 403, body: { error: { message: snippet } } },
      { now: 1_000 },
    )
    assert.equal(policy.scope, 'proxy', snippet)
    assert.equal(policy.reason, 'proxy_or_edge_forbidden', snippet)
  }
})

test('vmProxyReady reflects pool dead/disabled/blocked state while preserving single-fail grace', () => {
  const rows = new Map([
    ['px-ok', { id: 'px-ok', scheme: 'socks5', enabled: true, status: 'ok', blocked_reason: null }],
    ['px-fail', { id: 'px-fail', scheme: 'socks5', enabled: true, status: 'fail', blocked_reason: null }],
    ['px-dead', { id: 'px-dead', scheme: 'socks5', enabled: true, status: 'dead', blocked_reason: null }],
    ['px-off', { id: 'px-off', scheme: 'socks5', enabled: false, status: 'ok', blocked_reason: null }],
    ['px-v6', { id: 'px-v6', scheme: 'socks5', enabled: true, status: 'ok', blocked_reason: 'ipv6_disabled' }],
    ['px-local', { id: 'px-local', scheme: 'local', enabled: true, status: 'dead', blocked_reason: null }],
    ['px-local-off', { id: 'px-local-off', scheme: 'local', enabled: false, status: 'ok', blocked_reason: null }],
  ])
  const pool = { getById: (id) => rows.get(id) || null, findByVmId: () => null }
  assert.equal(vmProxyReady({ id: 'v1', proxy: { id: 'px-ok' } }, pool, null), true)
  assert.equal(vmProxyReady({ id: 'v1', proxy: { id: 'px-fail' } }, pool, null), true)
  assert.equal(vmProxyReady({ id: 'v1', proxy: { id: 'px-dead' } }, pool, null), false)
  assert.equal(vmProxyReady({ id: 'v1', proxy: { id: 'px-off' } }, pool, null), false)
  assert.equal(vmProxyReady({ id: 'v1', proxy: { id: 'px-v6' } }, pool, null), false)
  assert.equal(vmProxyReady({ id: 'v1', proxy: { id: 'px-local' } }, pool, null), true)
  assert.equal(vmProxyReady({ id: 'v1', proxy: { id: 'px-local-off' } }, pool, null), false)
  assert.equal(vmProxyReady({ id: 'v1', proxy: { id: 'px-unknown' } }, pool, null), true)
  assert.equal(vmProxyReady({ id: 'v1', proxy: { id: 'px-ok' } }, pool, 'ipv6_disabled'), false)
})

test('normalizeCredentialRefreshConfig caps concurrency at 32 while keeping default 3', () => {
  const n = normalizeCredentialRefreshConfig({ interval_sec: 3, concurrency: 99 })
  assert.equal(n.enabled, true)
  assert.equal(n.interval_sec, 60)
  assert.equal(n.concurrency, 32)
  assert.equal(n.run_on_start, true)
  assert.equal(normalizeCredentialRefreshConfig().concurrency, 3)
})
