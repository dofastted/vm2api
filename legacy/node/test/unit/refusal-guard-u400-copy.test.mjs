import test from 'node:test'
import assert from 'node:assert/strict'
import { resolveSessionBlockCopy } from '../../src/lib/core/refusal-guard.mjs'
import { upstreamRiskClientError } from '../../src/lib/protocol/intercept-gate.mjs'

test('resolveSessionBlockCopy distinguishes unblocked upstream 400 rejections from blocked sessions', () => {
  const unblockedLabeled = resolveSessionBlockCopy({
    reason: 'upstream_400:tool_pair_broken',
    expiresAt: '',
    policy: { risk_audit: { commercial_400_notice_enabled: false } },
    punishment: { sessionBlocked: false, deviceBlocked: false },
  })
  assert.equal(
    unblockedLabeled.message,
    '本次请求因上游 400 错误（工具调用历史配对损坏）被拒绝，请调整请求或开启新会话后重试。',
  )
  assert.doesNotMatch(unblockedLabeled.message, /已被封锁|已封锁|已封禁/)

  const unblockedGeneric = resolveSessionBlockCopy({
    reason: 'upstream_400',
    expiresAt: '',
    policy: null,
    punishment: { sessionBlocked: false, deviceBlocked: false },
  })
  assert.equal(
    unblockedGeneric.message,
    '本次请求因上游 400 错误（其他上游 400 请求错误）被拒绝，请调整请求或开启新会话后重试。',
  )
  assert.doesNotMatch(unblockedGeneric.message, /已被封锁|已封锁|已封禁/)

  const blocked = resolveSessionBlockCopy({
    reason: 'upstream_400:tool_pair_broken',
    expiresAt: '',
    policy: null,
    punishment: { sessionBlocked: true, deviceBlocked: false },
  })
  assert.equal(blocked.message, '此会话因上游 400 错误（工具调用历史配对损坏）已被封锁，请开启新会话。')

  const tempBanned = resolveSessionBlockCopy({
    reason: 'upstream_400:tool_pair_broken',
    expiresAt: '2026-12-13T10:00:00Z',
    policy: null,
    punishment: { sessionBlocked: true, deviceBlocked: false },
  })
  assert.equal(
    tempBanned.message,
    '此会话因上游 400 错误（工具调用历史配对损坏）已临时封禁至 2026-12-13T10:00:00Z，请开启新会话或稍后再试。',
  )
})

test('upstreamRiskClientError preserves unblocked wording when session_block_enabled is off', () => {
  const mapped = upstreamRiskClientError(
    'upstream_400:unknown',
    'req-u400-unblocked',
    { session_block_enabled: false, risk_audit: { commercial_400_notice_enabled: false } },
    { sessionBlocked: false, deviceBlocked: false },
    { expiresAt: '' },
  )
  assert.equal(mapped.status, 400)
  assert.equal(mapped.body?.error?.code, 'refusal_guard')
  assert.equal(
    mapped.body?.error?.message,
    '本次请求因上游 400 错误（其他上游 400 请求错误）被拒绝，请调整请求或开启新会话后重试。',
  )
})
