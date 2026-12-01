import assert from 'node:assert/strict'
import test from 'node:test'
import { FULL_OAUTH_SCOPE } from '../../src/lib/oauth/oauth-contract.mjs'
import {
  OAUTH_CAPABILITIES,
  captchaSolverForRouting,
  expiresInForProfile,
  mergeCaptchaSolverConfig,
  profilePolicy,
  publicCaptchaSolverConfig,
  scopeForProfile,
} from '../../src/lib/oauth/profile-policy.mjs'

test('normal login keeps the full scope and sends no lifetime', () => {
  assert.equal(profilePolicy('oauth').scope, FULL_OAUTH_SCOPE)
  assert.equal(scopeForProfile('oauth'), FULL_OAUTH_SCOPE)
  assert.equal(expiresInForProfile('oauth'), undefined)
})

test('setup token runs the README flow: login scope, no lifetime requested', () => {
  // Identity (profile/roles/bootstrap) needs user:profile, and the minted token
  // is the upstream's short-lived one — a long-lived token is not fabricated.
  assert.equal(profilePolicy('setup-token').scope, FULL_OAUTH_SCOPE)
  assert.equal(scopeForProfile('setup-token'), FULL_OAUTH_SCOPE)
  assert.equal(expiresInForProfile('setup-token'), undefined)
})

test('a caller may narrow the login scope but never change the mint', () => {
  assert.equal(scopeForProfile('oauth', 'user:inference'), 'user:inference')
  assert.equal(scopeForProfile('oauth', '   '), FULL_OAUTH_SCOPE)
  // The mint owns its scope: caller values are ignored in both directions.
  assert.equal(scopeForProfile('setup-token', 'user:inference'), FULL_OAUTH_SCOPE)
  assert.equal(scopeForProfile('setup-token', ''), FULL_OAUTH_SCOPE)
})

test('unknown profiles fall back to the normal login', () => {
  assert.equal(scopeForProfile(undefined), FULL_OAUTH_SCOPE)
  assert.equal(scopeForProfile('inference'), FULL_OAUTH_SCOPE)
  assert.equal(expiresInForProfile('inference'), undefined)
})

test('capabilities name every behavior the e2e probes', () => {
  assert.deepEqual(
    [...OAUTH_CAPABILITIES],
    ['session-code-bridge', 'setup-token-short-lived', 'proxy-fallback-local', 'setup-token-hcaptcha-attestation'],
  )
})

test('captcha solver config never exposes its key and changes it only explicitly', () => {
  const saved = mergeCaptchaSolverConfig(
    {},
    {
      base_url: 'https://solver.example/api/',
      client_key: 'fixture-secret',
    },
  )
  assert.deepEqual(saved, { base_url: 'https://solver.example/api', client_key: 'fixture-secret' })
  assert.deepEqual(captchaSolverForRouting({ oauth: { captcha_solver: saved } }), saved)
  const publicView = publicCaptchaSolverConfig(saved)
  assert.deepEqual(publicView, {
    base_url: 'https://solver.example/api',
    client_key: '',
    client_key_set: true,
  })
  assert.equal(JSON.stringify(publicView).includes('fixture-secret'), false)

  assert.deepEqual(
    mergeCaptchaSolverConfig(saved, {
      base_url: 'https://new-solver.example',
      client_key: '',
      client_key_set: true,
    }),
    { base_url: 'https://new-solver.example', client_key: 'fixture-secret' },
  )
  assert.deepEqual(mergeCaptchaSolverConfig(saved, { base_url: '', client_key: '', clear_client_key: true }), {
    base_url: '',
    client_key: '',
  })
  for (const patch of [
    { base_url: 'https://solver.example', client_key: '', clear_client_key: true },
    { base_url: 'file:///tmp/solver', client_key: 'key' },
    { base_url: 'https://user:pass@solver.example', client_key: 'key' },
    { base_url: 'https://solver.example/?key=echo', client_key: 'key' },
  ]) {
    assert.throws(() => mergeCaptchaSolverConfig({}, patch), { code: 'invalid_captcha_solver' })
  }
})
