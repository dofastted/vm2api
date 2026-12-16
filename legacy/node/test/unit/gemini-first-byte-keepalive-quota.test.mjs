import test from 'node:test'
import assert from 'node:assert/strict'
import { DEFAULT_QUEUE_KEEPALIVE_DELAY_MS, queueKeepaliveDelayMs } from '../../src/lib/core/config.mjs'
import { buildGeminiFailureReport } from '../../src/lib/gemini/error-policy.mjs'
import { DEFAULT_GEMINI_ROUTING } from '../../src/lib/gemini/routing-config.mjs'
import {
  GEMINI_SSE_KEEPALIVE_FRAME,
  createDownstreamKeepalive,
  resolveKeepaliveChunk,
} from '../../src/lib/protocol/stream-keepalive.mjs'
import { geminiQuotaExhaustedFromExplain } from '../../src/lib/scheduler/scheduler-runtime.mjs'

test('Gemini first-byte timeout defaults to 180s and queue keepalive commits before a 55s proxy cut', () => {
  assert.equal(DEFAULT_GEMINI_ROUTING.pool.first_byte_timeout_ms, 180_000)
  assert.equal(DEFAULT_QUEUE_KEEPALIVE_DELAY_MS, 50_000)
  assert.equal(queueKeepaliveDelayMs(null), 50_000)
})

test('Gemini keepalive is an empty-candidate data frame in alt=sse mode and nothing in JSON-array mode', () => {
  assert.equal(
    GEMINI_SSE_KEEPALIVE_FRAME,
    'data: {"candidates":[{"content":{"role":"model","parts":[]},"index":0}]}\n\n',
  )
  const frame = resolveKeepaliveChunk({ protocol: 'google.gemini', userAgent: 'google-genai-sdk/1.81.0' })
  assert.equal(frame, GEMINI_SSE_KEEPALIVE_FRAME)
  assert.ok(!frame.startsWith(':'), 'Gemini must never get an SSE comment')
  const parsed = JSON.parse(frame.slice('data: '.length))
  assert.deepEqual(parsed.candidates[0].content.parts, [])
  assert.equal(parsed.candidates[0].finishReason, undefined)
  assert.equal(resolveKeepaliveChunk({ protocol: 'google.gemini', geminiAltSse: false }), '')

  const writes = []
  const arrayMode = createDownstreamKeepalive({
    intervalMs: 10,
    protocol: 'google.gemini',
    geminiAltSse: false,
    write: (c) => writes.push(c),
  })
  arrayMode.armAfter(0)
  arrayMode.beat()
  arrayMode.stop()
  assert.deepEqual(writes, [], 'JSON-array Gemini streams have no legal heartbeat')
})

test('a first_byte_timeout failure report carries the first_byte_timeout signature', () => {
  const report = buildGeminiFailureReport(
    {
      code: 'gemini_inference_timeout',
      workerCode: 'first_byte_timeout',
      upstreamStatus: 504,
      message: 'native first byte timed out',
    },
    504,
  )
  assert.equal(report.error_class, 'timeout')
  assert.equal(report.error_signature, 'first_byte_timeout')
  const idle = buildGeminiFailureReport(
    { code: 'gemini_inference_timeout', workerCode: 'idle_timeout', upstreamStatus: 504 },
    504,
  )
  assert.equal(idle.error_class, 'timeout')
  assert.notEqual(idle.error_signature, 'first_byte_timeout')
})

test('gemini_quota_exhausted only when every eligible Gemini account is quota exhausted', () => {
  const req = { model_family: 'gemini' }
  const explain = (excluded) => ({ order: [], excluded })
  assert.equal(
    geminiQuotaExhaustedFromExplain(
      explain([
        { node: 'gemini_env:a', reason: 'quota_exhausted' },
        { node: 'gemini_env:b', reason: 'quota_exhausted' },
        { node: 'gemini_env:c', reason: 'model_unsupported' },
        { node: 'claude_vm:x', reason: 'node_cooldown' },
      ]),
      req,
    ),
    true,
  )
  for (const other of [
    'node_cooldown',
    'model_cooldown',
    'capacity_full',
    'rpm_exceeded',
    'memory_pressure',
    'not_schedulable',
    'explicit_exclude',
    'proxy_not_ready',
  ]) {
    assert.equal(
      geminiQuotaExhaustedFromExplain(
        explain([
          { node: 'gemini_env:a', reason: 'quota_exhausted' },
          { node: 'gemini_env:b', reason: other },
        ]),
        req,
      ),
      false,
      `${other} must not be reported as quota exhausted`,
    )
  }
  assert.equal(geminiQuotaExhaustedFromExplain(explain([]), req), false)
  assert.equal(
    geminiQuotaExhaustedFromExplain(
      { order: ['gemini_env:a'], excluded: [{ node: 'gemini_env:b', reason: 'quota_exhausted' }] },
      req,
    ),
    false,
  )
})
