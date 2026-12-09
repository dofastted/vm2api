import test from 'node:test'
import assert from 'node:assert/strict'
import { VerifiedQuotaReads, estimateRequestRisk } from '../../src/lib/pool/quota-request-risk.mjs'

test('verified-read fallback checks the exact prefix, uncached suffix, scope and lifetime', () => {
  const quota = { large_cold_uncached_tokens: 100 }
  const verifiedReads = new VerifiedQuotaReads()
  const first = {
    model: 'claude-opus-test',
    system: 'system',
    tools: [{ name: 'local', input_schema: { type: 'object' } }],
    messages: [
      { role: 'user', content: 'a'.repeat(1500) },
      { role: 'assistant', content: 'old tail' },
    ],
  }
  const request = { body: first, readScope: 'caller-scope', verifiedReads, startedAt: 1000 }
  const usage = { input_tokens: 2, cache_read_input_tokens: 500, cache_creation_input_tokens: 4 }
  const warm = {
    ...first,
    messages: [first.messages[0], { role: 'assistant', content: 'edited tail' }, { role: 'user', content: 'ok' }],
  }
  const risk = (body, options = {}, now = 1100) =>
    estimateRequestRisk(body, {
      accountId: 'acct',
      sessionId: 'quota-test-pending',
      threshold: 100,
      now,
      quotaRequest: { ...request, body, ...options },
    })
  verifiedReads.remember(request, 'acct', usage, quota, 1050)
  assert.equal(risk(warm).coldReason, 'verified_cache_read')
  assert.equal(risk({ ...warm, system: 'changed' }).largeCold, true)
  assert.equal(risk({ ...warm, tools: [] }).largeCold, true)
  assert.equal(
    risk({ ...warm, messages: [{ role: 'user', content: 'b'.repeat(1500) }, ...warm.messages.slice(1)] }).largeCold,
    true,
  )
  assert.equal(
    risk({
      ...warm,
      messages: [...warm.messages, { role: 'assistant', content: 'x'.repeat(500) }, { role: 'user', content: 'ok' }],
    }).largeCold,
    true,
  )
  assert.equal(risk(warm, { readScope: 'new-session' }).largeCold, true)
  assert.equal(risk(warm, {}, 301000).largeCold, true)
  const next = { ...request, startedAt: 302000 }
  verifiedReads.remember(next, 'acct', usage, quota, 302050)
  verifiedReads.remember(request, 'acct', null, quota, 302060)
  assert.equal(risk(warm, {}, 302100).coldReason, 'verified_cache_read')
  verifiedReads.remember(
    { ...next, startedAt: 302200 },
    'acct',
    { ...usage, cache_read_input_tokens: 0 },
    quota,
    302250,
  )
  assert.equal(risk(warm, {}, 302300).largeCold, true)
})

test('verified-read misses prevent older in-flight hits from restoring stale evidence', () => {
  const quota = { large_cold_uncached_tokens: 100 }
  const verifiedReads = new VerifiedQuotaReads()
  const body = {
    model: 'claude-opus-test',
    messages: [
      { role: 'user', content: 'a'.repeat(1500) },
      { role: 'assistant', content: 'tail' },
    ],
  }
  const request = { body, readScope: 'caller-scope', verifiedReads, startedAt: 1000 }
  const hit = { input_tokens: 2, cache_read_input_tokens: 500, cache_creation_input_tokens: 4 }
  const miss = { input_tokens: 500, cache_read_input_tokens: 0, cache_creation_input_tokens: 0 }
  const risk = (now) =>
    estimateRequestRisk(body, {
      accountId: 'acct',
      sessionId: 'quota-miss-new-outbound-session',
      threshold: 100,
      now,
      quotaRequest: request,
    })

  verifiedReads.remember(request, 'acct', hit, quota, 1050)
  assert.equal(risk(1100).coldReason, 'verified_cache_read')

  verifiedReads.remember({ ...request, startedAt: 2100 }, 'acct', miss, quota, 2150)
  assert.equal(risk(2200).largeCold, true)
  verifiedReads.remember({ ...request, startedAt: 2000 }, 'acct', hit, quota, 2250)
  assert.equal(risk(2300).largeCold, true, 'an older hit must not undo the newer miss')

  verifiedReads.remember({ ...request, startedAt: 2400 }, 'acct', hit, quota, 2450)
  assert.equal(risk(2500).coldReason, 'verified_cache_read', 'a newer hit restores usable evidence')
})

test('verified-read miss watermarks remain scoped and expire with the request cache lifetime', () => {
  const quota = { large_cold_uncached_tokens: 100 }
  const verifiedReads = new VerifiedQuotaReads()
  const body = {
    model: 'claude-opus-test',
    messages: [
      { role: 'user', content: 'a'.repeat(1500) },
      { role: 'assistant', content: 'tail' },
    ],
  }
  const request = { body, readScope: 'caller-scope', verifiedReads, startedAt: 2000 }
  const hit = { input_tokens: 2, cache_read_input_tokens: 500, cache_creation_input_tokens: 4 }
  const miss = { input_tokens: 500, cache_read_input_tokens: 0, cache_creation_input_tokens: 0 }
  const risk = (now, { accountId = 'acct', readScope = request.readScope } = {}) =>
    estimateRequestRisk(body, {
      accountId,
      sessionId: 'quota-watermark-new-outbound-session',
      threshold: 100,
      now,
      quotaRequest: { ...request, readScope },
    })

  verifiedReads.remember(request, 'acct', miss, quota, 2050)
  verifiedReads.remember({ ...request, startedAt: 1000, readScope: 'other-scope' }, 'acct', hit, quota, 2100)
  verifiedReads.remember({ ...request, startedAt: 1000 }, 'other-acct', hit, quota, 2100)
  assert.equal(risk(2150).largeCold, true)
  assert.equal(risk(2150, { readScope: 'other-scope' }).coldReason, 'verified_cache_read')
  assert.equal(risk(2150, { accountId: 'other-acct' }).coldReason, 'verified_cache_read')

  // A late completion cannot renew evidence or its miss watermark beyond five minutes from dispatch.
  verifiedReads.remember({ ...request, startedAt: 1900 }, 'acct', hit, quota, 302000)
  assert.equal(risk(302000).largeCold, true)
  verifiedReads.remember({ ...request, startedAt: 302100 }, 'acct', hit, quota, 302150)
  assert.equal(risk(302200).coldReason, 'verified_cache_read')
  assert.equal(risk(602100).largeCold, true)
})

test('verified-read misses win timestamp ties regardless of completion order', () => {
  const quota = { large_cold_uncached_tokens: 100 }
  const body = {
    model: 'claude-opus-test',
    messages: [
      { role: 'user', content: 'a'.repeat(1500) },
      { role: 'assistant', content: 'tail' },
    ],
  }
  const hit = { input_tokens: 2, cache_read_input_tokens: 500, cache_creation_input_tokens: 4 }
  const miss = { input_tokens: 500, cache_read_input_tokens: 0, cache_creation_input_tokens: 0 }
  for (const completions of [
    [miss, hit],
    [hit, miss],
  ]) {
    const verifiedReads = new VerifiedQuotaReads()
    const request = { body, readScope: 'caller-scope', verifiedReads, startedAt: 2000 }
    verifiedReads.remember(request, 'acct', completions[0], quota, 2100)
    verifiedReads.remember(request, 'acct', completions[1], quota, 2200)
    assert.equal(verifiedReads.uncachedTokens(request, 'acct', 2300), null)
    verifiedReads.remember({ ...request, startedAt: 2400 }, 'acct', hit, quota, 2450)
    assert.notEqual(verifiedReads.uncachedTokens(request, 'acct', 2500), null)
  }
})

test('verified-read eviction cannot revive stale hits and later requests can rebuild evidence', () => {
  const quota = { large_cold_uncached_tokens: 100 }
  const verifiedReads = new VerifiedQuotaReads()
  const body = {
    model: 'claude-opus-test',
    messages: [
      { role: 'user', content: 'a'.repeat(1500) },
      { role: 'assistant', content: 'tail' },
    ],
  }
  const request = { body, readScope: 'caller-scope', verifiedReads, startedAt: 2000 }
  const survivor = { ...request, readScope: 'surviving-scope', startedAt: 1000 }
  const hit = { input_tokens: 2, cache_read_input_tokens: 500, cache_creation_input_tokens: 4 }
  const miss = { input_tokens: 500, cache_read_input_tokens: 0, cache_creation_input_tokens: 0 }
  verifiedReads.remember(request, 'acct', miss, quota, 2050)
  verifiedReads.remember(survivor, 'surviving-acct', hit, quota, 2050)
  for (let i = 0; i < 8191; i++) {
    verifiedReads.remember({ ...request, readScope: `other-${i}`, startedAt: 2100 }, 'other-acct', miss, quota, 2200)
  }

  verifiedReads.remember({ ...request, startedAt: 1000 }, 'acct', hit, quota, 2250)
  assert.equal(verifiedReads.uncachedTokens(request, 'acct', 2300), null, 'eviction must not revive the older hit')
  assert.notEqual(verifiedReads.uncachedTokens(survivor, 'surviving-acct', 2300), null)

  // The eviction cutoff must still let an in-flight miss invalidate older evidence for a retained key.
  verifiedReads.remember({ ...survivor, startedAt: 1500 }, 'surviving-acct', miss, quota, 2350)
  assert.equal(verifiedReads.uncachedTokens(survivor, 'surviving-acct', 2400), null)
  verifiedReads.remember({ ...request, startedAt: 2500 }, 'acct', hit, quota, 2550)
  assert.notEqual(verifiedReads.uncachedTokens(request, 'acct', 2600), null)
  const newScope = { ...request, readScope: 'new-scope', startedAt: 2700 }
  verifiedReads.remember(newScope, 'new-acct', hit, quota, 2750)
  assert.notEqual(verifiedReads.uncachedTokens(newScope, 'new-acct', 2800), null)
})
