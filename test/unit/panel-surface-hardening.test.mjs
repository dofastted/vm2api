import test from 'node:test'
import assert from 'node:assert/strict'
import { apiKeyFromQuery, panelCookieCsrfViolation } from '../../src/lib/core/security.mjs'
import { createPanelLoginLimiter, loginClientIp } from '../../src/lib/admin/panel-login-limit.mjs'

test('apiKeyFromQuery: only when no key header is present', () => {
  assert.equal(apiKeyFromQuery({ headers: {} }), true)
  assert.equal(apiKeyFromQuery({ headers: { authorization: 'Bearer abc' } }), false)
  assert.equal(apiKeyFromQuery({ headers: { 'x-api-key': 'abc' } }), false)
  assert.equal(apiKeyFromQuery({ headers: { 'x-goog-api-key': 'abc' } }), false)
})

test('panelCookieCsrfViolation: cookie writes must be same-origin', () => {
  const cookie = 'kin_panel_token=kin-panel-x'
  const base = { method: 'POST', headers: { cookie, host: 'h1.example.com' } }
  const withH = (extra, method = 'POST') => ({ method, headers: { ...base.headers, ...extra } })
  assert.equal(panelCookieCsrfViolation(base, {}), null, 'no Origin (non-browser) passes')
  assert.equal(panelCookieCsrfViolation(withH({ origin: 'https://h1.example.com' }), {}), null)
  assert.match(panelCookieCsrfViolation(withH({ origin: 'https://afo.example.com' }), {}), /origin=/)
  assert.match(panelCookieCsrfViolation(withH({ 'sec-fetch-site': 'same-site' }), {}), /sec-fetch-site/)
  assert.equal(panelCookieCsrfViolation(withH({ 'sec-fetch-site': 'same-origin' }), {}), null)
  assert.equal(
    panelCookieCsrfViolation(withH({ origin: 'https://ops.example.com' }), {
      VM2API_PANEL_ALLOWED_ORIGINS: 'https://ops.example.com',
    }),
    null,
  )
  assert.equal(panelCookieCsrfViolation(withH({ origin: 'https://evil' }, 'GET'), {}), null)
  assert.equal(
    panelCookieCsrfViolation(
      { method: 'POST', headers: { authorization: 'Bearer kin-panel-x', origin: 'https://evil' } },
      {},
    ),
    null,
    'bearer callers are not cookie-driven',
  )
  assert.equal(panelCookieCsrfViolation({ method: 'POST', headers: { origin: 'https://evil' } }, {}), null, 'no cookie')
})

test('panel login limiter: per-IP and per-user failures, cleared by success', () => {
  let t = 1_000_000
  const lim = createPanelLoginLimiter({ windowMs: 60_000, maxPerIp: 3, maxPerUser: 5, now: () => t, env: {} })
  for (let i = 0; i < 3; i++) {
    assert.equal(lim.check('1.1.1.1', 'alice'), null)
    lim.fail('1.1.1.1', 'alice')
  }
  assert.ok(lim.check('1.1.1.1', 'bob'), 'IP over its cap')
  assert.equal(lim.check('2.2.2.2', 'alice'), null, 'user still under its cap')
  lim.fail('2.2.2.2', 'alice')
  lim.fail('3.3.3.3', 'alice')
  const blocked = lim.check('4.4.4.4', 'ALICE')
  assert.ok(blocked && blocked.retryAfterSec > 0, 'user over its cap regardless of IP or case')
  t += 61_000
  assert.equal(lim.check('1.1.1.1', 'alice'), null, 'window slides')
  lim.fail('9.9.9.9', 'carol')
  lim.succeed('9.9.9.9', 'carol')
  assert.equal(lim.check('9.9.9.9', 'carol'), null)
})

test('loginClientIp: last forwarded hop, else socket', () => {
  assert.equal(loginClientIp({ headers: { 'x-forwarded-for': '6.6.6.6, 7.7.7.7' } }), '7.7.7.7')
  assert.equal(loginClientIp({ headers: {}, socket: { remoteAddress: '::ffff:8.8.8.8' } }), '8.8.8.8')
})
