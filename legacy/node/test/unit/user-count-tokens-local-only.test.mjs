import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  COUNT_TOKENS_MODES,
  DEFAULT_COUNT_TOKENS_MODE,
  countTokensEnabled,
  countTokensMode,
  handleUserCountTokens,
} from '../../src/lib/protocol/user-count-tokens.mjs'
import { buildRouting, validatePersonaRoutingPatch } from '../../src/lib/admin/panel-api.mjs'

test('countTokensEnabled defaults open and only explicit false disables', () => {
  assert.equal(countTokensEnabled(null), true)
  assert.equal(countTokensEnabled({}), true)
  assert.equal(countTokensEnabled({ compatibility: {} }), true)
  assert.equal(countTokensEnabled({ compatibility: { count_tokens: true } }), true)
  assert.equal(countTokensEnabled({ compatibility: { count_tokens: false } }), false)
})

test('countTokensMode always forces local for default and legacy values', () => {
  assert.deepEqual(COUNT_TOKENS_MODES, ['local'])
  assert.equal(DEFAULT_COUNT_TOKENS_MODE, 'local')
  for (const mode of [undefined, null, '', 'local', 'calibrated', 'passthrough', 'legacy_unknown']) {
    assert.equal(countTokensMode({ compatibility: { count_tokens_mode: mode } }), 'local')
  }
})

test('handleUserCountTokens always estimates locally without peeking or calling upstream even with no VMs', async () => {
  for (const mode of [undefined, 'local', 'calibrated', 'passthrough']) {
    const replies = []
    let peeks = 0
    let kernelCalls = 0
    let workerCalls = 0
    await handleUserCountTokens(
      { headers: { 'content-type': 'application/json' }, apiKeyRecord: { id: 'ak-local', status: 'active' } },
      { setHeader() {} },
      {
        requireAuth: async () => true,
        json: (_res, status, body) => replies.push({ status, body }),
        readBody: async () => ({
          model: 'claude-sonnet-4-6',
          messages: [{ role: 'user', content: '你好世界' }],
        }),
        cfg: { limits: { max_body_bytes: 1024 * 1024 } },
        getRoutingConfig: () => ({
          compatibility: {
            count_tokens: true,
            ...(mode !== undefined ? { count_tokens_mode: mode } : {}),
          },
        }),
        poolScheduler: {
          peekAccount: async () => {
            peeks += 1
            return { ok: false, code: 'no_eligible_accounts' }
          },
        },
        countTokensViaKernel: async () => {
          kernelCalls += 1
          return { ok: true, status: 200, body: { input_tokens: 9999 } }
        },
        countTokensViaWorker: async () => {
          workerCalls += 1
          return { ok: true, status: 200, body: { input_tokens: 9999 } }
        },
      },
    )
    assert.equal(replies.length, 1)
    assert.equal(replies[0].status, 200)
    // "你好世界": 4 (msg) + ceil(4 * 1.5)=6 + 3 (reply) = 13
    assert.equal(replies[0].body.input_tokens, 13)
    assert.equal(peeks, 0)
    assert.equal(kernelCalls, 0)
    assert.equal(workerCalls, 0)
  }
})

test('handleUserCountTokens keeps claude_code_only and blocked_clients gates before local estimation', async () => {
  const ccReplies = []
  await handleUserCountTokens(
    { headers: { 'content-type': 'application/json' }, apiKeyRecord: { id: 'ak-cc', status: 'active' } },
    { setHeader() {} },
    {
      requireAuth: async () => true,
      json: (_res, status, body) => ccReplies.push({ status, body }),
      readBody: async () => ({
        model: 'claude-sonnet-4-6',
        messages: [{ role: 'user', content: 'hello' }],
      }),
      cfg: { limits: { max_body_bytes: 1024 * 1024 } },
      getRoutingConfig: () => ({
        compatibility: { count_tokens: true, count_tokens_mode: 'local', claude_code_only: true },
      }),
    },
  )
  assert.equal(ccReplies[0].status, 403)

  const blockedReplies = []
  await handleUserCountTokens(
    { headers: { 'content-type': 'application/json' }, apiKeyRecord: { id: 'ak-blk', status: 'active' } },
    { setHeader() {} },
    {
      requireAuth: async () => true,
      json: (_res, status, body) => blockedReplies.push({ status, body }),
      readBody: async () => ({
        model: 'claude-sonnet-4-6',
        system: 'You are running inside OpenClaw.',
        messages: [{ role: 'user', content: 'hello' }],
      }),
      cfg: { limits: { max_body_bytes: 1024 * 1024 } },
      getRoutingConfig: () => ({
        compatibility: {
          count_tokens: true,
          count_tokens_mode: 'calibrated',
          blocked_clients: { openclaw: true },
        },
      }),
    },
  )
  assert.equal(blockedReplies[0].status, 403)
})

test('panel-api accepts legacy count_tokens_mode and presents local', async () => {
  for (const mode of ['local', 'calibrated', 'passthrough', 'legacy_custom', '']) {
    const problems = validatePersonaRoutingPatch({ compatibility: { count_tokens_mode: mode } })
    assert.deepEqual(problems, [], `mode=${mode} must not block routing save`)
  }
  const bad = validatePersonaRoutingPatch({ compatibility: { count_tokens_mode: 123 } })
  assert.ok(bad.length > 0)

  const view = await buildRouting({
    routingConfig: {
      compatibility: { count_tokens: true, count_tokens_mode: 'calibrated' },
    },
  })
  assert.equal(view.data.compatibility.count_tokens_mode, 'local')
})
