import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  MAX_CODEX_OAUTH_SESSIONS,
  deriveCodexSurfaceStableId,
  exchangeCodexAuthCode,
  generateCodexAuthUrl,
  parseCodexOAuthCallback,
  resetCodexAuthUrlSessions,
} from '../../src/lib/oauth/codex-oauth.mjs'

test('generateCodexAuthUrl wraps official desktop-auth authorize URL', () => {
  resetCodexAuthUrlSessions()
  const generated = generateCodexAuthUrl({
    vmId: 'vm-codex-01',
    proxyUrl: 'socks5h://127.0.0.1:1080',
    installationId: '11111111-1111-4111-8111-111111111111',
  })
  assert.equal(generated.flavor, 'codex')
  assert.match(generated.auth_url, /^https:\/\/chatgpt\.com\/codex\/desktop-auth\?/)
  const outer = new URL(generated.auth_url)
  const inner = new URL(outer.searchParams.get('authorize_url') || '')
  assert.equal(inner.origin + inner.pathname, 'https://auth.openai.com/oauth/authorize')
  assert.equal(inner.searchParams.get('redirect_uri'), 'http://localhost:1455/auth/callback')
  assert.equal(inner.searchParams.get('client_id'), 'app_EMoamEEZ73f0CkXaXp7hrann')
  assert.equal(inner.searchParams.get('code_challenge_method'), 'S256')
  assert.equal(inner.searchParams.get('originator'), 'Codex Desktop')
  assert.equal(inner.searchParams.get('codex_app_version'), '0.180.0')
})

test('exchangeCodexAuthCode hands the panel User-Agent to the token exchange', async () => {
  resetCodexAuthUrlSessions()
  for (const userAgent of ['panel-ua/9.9.9', undefined]) {
    const generated = generateCodexAuthUrl({ vmId: 'vm-codex-01', proxyUrl: 'socks5h://127.0.0.1:1080' })
    const seen = []
    const out = await exchangeCodexAuthCode({
      sessionId: generated.session_id,
      code: 'code=abc',
      vmId: 'vm-codex-01',
      vm: { id: 'vm-codex-01', proxy: { url: 'socks5h://127.0.0.1:1080' } },
      ...(userAgent === undefined ? {} : { userAgent }),
      exchange: async (opts) => {
        seen.push(opts.userAgent)
        return { ok: true, access_token: 'at', refresh_token: 'rt', id_token: 'id', expires_at: 1 }
      },
    })
    assert.equal(out.access_token, 'at')
    assert.deepEqual(seen, [userAgent])
  }
})

test('parseCodexOAuthCallback reads loopback URL', () => {
  const parsed = parseCodexOAuthCallback('http://localhost:1455/auth/callback?code=abc&state=xyz&foo=1')
  assert.equal(parsed.code, 'abc')
  assert.equal(parsed.state, 'xyz')
})

test('deriveCodexSurfaceStableId is stable UUID', () => {
  const a = deriveCodexSurfaceStableId('11111111-1111-4111-8111-111111111111')
  const b = deriveCodexSurfaceStableId('11111111-1111-4111-8111-111111111111')
  assert.equal(a, b)
  assert.match(a, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/)
})

test('generateCodexAuthUrl bounds pending sessions by evicting oldest at MAX_CODEX_OAUTH_SESSIONS', async () => {
  resetCodexAuthUrlSessions()
  const first = generateCodexAuthUrl({ vmId: 'vm-codex-01', proxyUrl: '' })
  let last = first
  for (let i = 0; i < MAX_CODEX_OAUTH_SESSIONS; i++) {
    last = generateCodexAuthUrl({ vmId: 'vm-codex-01', proxyUrl: '' })
  }
  await assert.rejects(() => exchangeCodexAuthCode({ sessionId: first.session_id, code: 'abc' }), {
    code: 'session_expired',
  })
  await assert.rejects(() => exchangeCodexAuthCode({ sessionId: last.session_id, code: '' }), { code: 'code_required' })
  resetCodexAuthUrlSessions()
})

test('generateCodexAuthUrl falls back to computer-profile device installation_id when projectRoot is provided', (t) => {
  resetCodexAuthUrlSessions()
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-oauth-profile-'))
  t.after(() => {
    resetCodexAuthUrlSessions()
    fs.rmSync(root, { recursive: true, force: true })
  })
  const installationId = '22222222-2222-4222-8222-222222222222'
  const compDir = path.join(root, 'data', 'computers', 'vm-codex-prof')
  fs.mkdirSync(compDir, { recursive: true })
  fs.writeFileSync(
    path.join(compDir, 'computer-profile.json'),
    JSON.stringify({
      schema_version: 1,
      device: { installation_id: installationId },
      system: { os_name: 'debian', os_version: '13', arch: 'x86_64', term: 'xterm-256color' },
    }),
  )
  const fromProfile = generateCodexAuthUrl({ vmId: 'vm-codex-prof', proxyUrl: '', projectRoot: root })
  const explicit = generateCodexAuthUrl({ vmId: 'vm-codex-prof', proxyUrl: '', installationId })
  const outerProfile = new URL(fromProfile.auth_url)
  const outerExplicit = new URL(explicit.auth_url)
  const innerProfile = new URL(outerProfile.searchParams.get('authorize_url') || '')
  const innerExplicit = new URL(outerExplicit.searchParams.get('authorize_url') || '')
  assert.equal(innerProfile.searchParams.get('id_token_add_organizations'), 'true')
  assert.equal(
    outerProfile.searchParams.get('surface_stable_id'),
    outerExplicit.searchParams.get('surface_stable_id'),
    'auth URL surface_stable_id must match derived computer-profile installation_id',
  )
})
