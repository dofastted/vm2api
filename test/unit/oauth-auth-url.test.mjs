import test from 'node:test'
import assert from 'node:assert/strict'
import { BROWSER_OAUTH_SCOPE, FULL_OAUTH_SCOPE } from '../../src/lib/oauth/oauth-contract.mjs'
import {
  generateAuthUrl,
  exchangeAuthCode,
  parseAuthCode,
  peekAuthUrlSession,
  resetAuthUrlSessions,
  buildAuthorizationURL,
  CLIENT_ID,
  AUTHORIZE_URL,
  REDIRECT_URI,
  SCOPE_OAUTH,
  OAUTH_FLAVORS,
  MAX_OAUTH_SESSIONS,
  linkCredentialFromToken,
} from '../../src/lib/oauth/oauth-auth-url.mjs'

test('generateAuthUrl refuses an unbound VM but accepts local egress as direct', () => {
  resetAuthUrlSessions()
  assert.throws(() => generateAuthUrl({}), /vm_id required/)
  assert.throws(() => generateAuthUrl({ vmId: 'vm-01' }), /SOCKS5/)
  assert.throws(() => generateAuthUrl({ vmId: 'vm-01', proxyUrl: null }), /SOCKS5/)
  const out = generateAuthUrl({ vmId: 'vm-01', proxyUrl: '' })
  assert.equal(peekAuthUrlSession(out.session_id).proxyUrl, '')
})

test('generateAuthUrl builds Claude authorize URL and stores PKCE', () => {
  resetAuthUrlSessions()
  const out = generateAuthUrl({ vmId: 'vm-01', proxyUrl: 'socks5h://127.0.0.1:1080' })
  assert.match(out.auth_url, new RegExp('^' + AUTHORIZE_URL.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')))
  assert.match(out.auth_url, /code=true/)
  assert.match(out.auth_url, new RegExp('client_id=' + CLIENT_ID))
  assert.match(out.auth_url, /response_type=code/)
  assert.match(out.auth_url, /code_challenge_method=S256/)
  assert.ok(out.auth_url.includes(encodeURIComponent(REDIRECT_URI)))
  assert.equal(SCOPE_OAUTH, BROWSER_OAUTH_SCOPE)
  assert.ok(out.auth_url.includes(encodeURIComponent(SCOPE_OAUTH).replace(/%20/g, '+')))
  assert.ok(out.auth_url.includes('org%3Acreate_api_key'))
  assert.equal(out.vm_id, 'vm-01')
  assert.ok(out.session_id)
  assert.ok(out.expires_at > Date.now())
  const session = peekAuthUrlSession(out.session_id)
  assert.ok(session)
  assert.equal(session.vmId, 'vm-01')
  assert.ok(session.codeVerifier)
  assert.ok(session.state)
  assert.equal(out.flavor, 'cai')
  assert.equal(session.flavor, 'cai')
  assert.equal(session.redirectUri, REDIRECT_URI)
})

test('Claude Code flavors cannot create a separate panel PKCE session', () => {
  for (const flavor of ['claude_code', 'claude-code', 'cc', 'official']) {
    assert.throws(() => generateAuthUrl({ vmId: 'vm-01', proxyUrl: '', flavor }), {
      code: 'native_login_required',
    })
  }
})

test('generateAuthUrl setup_token asks for the login scope on the CLI consent page', () => {
  resetAuthUrlSessions()
  const spec = OAUTH_FLAVORS.setup_token
  const out = generateAuthUrl({
    vmId: 'vm-01',
    proxyUrl: 'socks5h://127.0.0.1:1080',
    flavor: 'setup_token',
  })
  assert.equal(out.flavor, 'setup_token')
  assert.match(out.auth_url, /^https:\/\/claude\.com\/cai\/oauth\/authorize\?code=true/)
  // Browser consent links ask for the full six-scope CLI grant (including
  // org:create_api_key and user:profile); only the runtime mode differs.
  assert.equal(spec.scope, BROWSER_OAUTH_SCOPE)
  // Spaces are encoded as '+' by buildAuthorizationURL.
  assert.ok(out.auth_url.includes(encodeURIComponent(BROWSER_OAUTH_SCOPE).replace(/%20/g, '+')))
  assert.ok(out.auth_url.includes('org%3Acreate_api_key'))
  assert.ok(out.auth_url.includes('user%3Aprofile'))
  const session = peekAuthUrlSession(out.session_id)
  assert.equal(session.flavor, 'setup_token')
  assert.equal(session.scope, spec.scope)
  assert.equal(session.source, 'oauth-setup-token')
})

test('buildAuthorizationURL starts with code, client_id, and response_type in order', () => {
  const url = buildAuthorizationURL('st', 'ch')
  assert.ok(url.startsWith(`${AUTHORIZE_URL}?code=true&client_id=${CLIENT_ID}&response_type=code`))
})

test('exchangeAuthCode rejects missing / mismatched session', async () => {
  resetAuthUrlSessions()
  await assert.rejects(
    () => exchangeAuthCode({ sessionId: 'missing', code: 'abc', proxyUrl: 'socks5h://127.0.0.1:1' }),
    /过期/,
  )
  const out = generateAuthUrl({ vmId: 'vm-01', proxyUrl: 'socks5h://127.0.0.1:1080' })
  await assert.rejects(
    () =>
      exchangeAuthCode({
        sessionId: out.session_id,
        code: 'abc',
        proxyUrl: 'socks5h://127.0.0.1:1080',
        vmId: 'vm-02',
      }),
    /不匹配/,
  )
})

test('fake exchange writes tokens without network and preserves setup_token mode', async () => {
  resetAuthUrlSessions()
  process.env.KIN_FAKE_SESSION_OAUTH = '1'
  try {
    const out = generateAuthUrl({ vmId: 'vm-01', proxyUrl: 'socks5h://127.0.0.1:1080' })
    const cred = await exchangeAuthCode({
      sessionId: out.session_id,
      code: 'pasted-code',
      proxyUrl: 'socks5h://127.0.0.1:1080',
      vmId: 'vm-01',
    })
    assert.equal(cred.source, 'KIN_FAKE_SESSION_OAUTH')
    assert.equal(cred.mode, 'oauth')
    assert.equal(cred.email, 'fake-oauth@kin.test')
    assert.match(cred.access_token, /^sk-ant-oat01-FAKE-AUTH-URL/)
    assert.equal(peekAuthUrlSession(out.session_id), null)

    const setupOut = generateAuthUrl({
      vmId: 'vm-01',
      proxyUrl: 'socks5h://127.0.0.1:1080',
      flavor: 'setup_token',
    })
    const setupState = new URL(setupOut.auth_url).searchParams.get('state')
    const setupCred = await exchangeAuthCode({
      sessionId: setupOut.session_id,
      code: `https://platform.claude.com/oauth/code/callback?code=cb-setup-code&state=${setupState}`,
      proxyUrl: 'socks5h://127.0.0.1:1080',
      vmId: 'vm-01',
    })
    assert.equal(setupCred.type, 'setup-token')
    assert.equal(setupCred.mode, 'setup-token')
    assert.equal(setupCred.flavor, 'setup_token')
    assert.equal(setupCred.scope, BROWSER_OAUTH_SCOPE)
    assert.equal(setupCred.email, 'fake-oauth@kin.test')
  } finally {
    delete process.env.KIN_FAKE_SESSION_OAUTH
  }
})

test('parseAuthCode accepts callback URLs, fragment callbacks, code#state, and rejects authorize URLs', async () => {
  assert.deepEqual(parseAuthCode('https://platform.claude.com/oauth/code/callback?code=cb-123&state=st-456'), {
    code: 'cb-123',
    state: 'st-456',
  })
  assert.deepEqual(parseAuthCode('https://platform.claude.com/oauth/code/callback#code=frag-1&state=frag-2'), {
    code: 'frag-1',
    state: 'frag-2',
  })
  assert.deepEqual(parseAuthCode('\x1b[200~code%2B1#state%2F2\x1b[201~'), {
    code: 'code+1',
    state: 'state/2',
  })
  assert.deepEqual(parseAuthCode('?code=query-code&state=query-state'), {
    code: 'query-code',
    state: 'query-state',
  })
  assert.equal(parseAuthCode('https://claude.com/cai/oauth/authorize?code=true&state=st-456').code, '')
  assert.equal(parseAuthCode('https://claude.ai/oauth/authorize?code=true&state=st-456').code, '')
  assert.equal(parseAuthCode('https://platform.claude.com/oauth/code/callback?error=access_denied').code, '')

  resetAuthUrlSessions()
  const generated = generateAuthUrl({ vmId: 'vm-01', proxyUrl: '', flavor: 'setup_token' })
  await assert.rejects(
    () =>
      exchangeAuthCode({
        sessionId: generated.session_id,
        code: generated.auth_url,
        vmId: 'vm-01',
      }),
    (err) => err.code === 'code_required' && /不要粘贴授权链接本身/.test(err.message),
  )
  // Session stays alive after rejecting a mistakenly pasted authorize link.
  assert.ok(peekAuthUrlSession(generated.session_id))

  await assert.rejects(
    () =>
      exchangeAuthCode({
        sessionId: generated.session_id,
        code: 'https://platform.claude.com/oauth/code/callback?error=access_denied',
        vmId: 'vm-01',
      }),
    { code: 'code_required' },
  )
  assert.ok(peekAuthUrlSession(generated.session_id))

  await assert.rejects(
    () =>
      exchangeAuthCode({
        sessionId: generated.session_id,
        code: 'https://platform.claude.com/oauth/code/callback?code=cb-123&state=wrong-state',
        vmId: 'vm-01',
      }),
    { code: 'state_mismatch' },
  )
  assert.ok(peekAuthUrlSession(generated.session_id))
})

test('link exchange keeps every field the helper collected', () => {
  // The helper runs the README's post-token sequence; roles, first-token date
  // and bootstrap must survive the panel's mapping, not just the token body.
  const token = {
    access_token: 'oat-access',
    refresh_token: '',
    token_type: 'Bearer',
    expires_in: 31_536_000,
    scope: FULL_OAUTH_SCOPE,
    type: 'setup-token',
    mode: 'setup-token',
    email: 'link@example.test',
    account_uuid: 'acct-1',
    org_uuid: 'org-1',
    subscription_type: 'max',
    rate_limit_tier: 'default_claude_max_20x',
    organization_role: 'admin',
    subscription_created_at: '2020-01-01T00:00:00.000Z',
    oauth_account: { account_uuid: 'acct-1', account_email: 'link@example.test' },
  }
  const credential = linkCredentialFromToken(token, { flavor: 'setup_token', scope: FULL_OAUTH_SCOPE })
  for (const key of [
    'organization_role',
    'subscription_created_at',
    'oauth_account',
    'type',
    'mode',
    'subscription_type',
    'rate_limit_tier',
  ]) {
    assert.deepEqual(credential[key], token[key], key)
  }
  assert.equal(credential.email, 'link@example.test')
  assert.equal(credential.email_address, 'link@example.test')
  assert.equal(credential.flavor, 'setup_token')
  assert.equal(credential.expires_at, Math.floor(Date.now() / 1000) + 31_536_000)
})

test('link exchange derives identity from the token when the helper sent none', () => {
  const credential = linkCredentialFromToken(
    { access_token: 'oat', scope: 'user:profile', email: 'x@example.test' },
    { flavor: 'cai' },
  )
  assert.equal(credential.email, 'x@example.test')
  assert.equal(credential.refresh_token, '')
  assert.equal(credential.flavor, 'cai')
})

test('generateAuthUrl bounds pending sessions by evicting oldest at MAX_OAUTH_SESSIONS', () => {
  resetAuthUrlSessions()
  const first = generateAuthUrl({ vmId: 'vm-01', proxyUrl: '' })
  let last = first
  for (let i = 0; i < MAX_OAUTH_SESSIONS; i++) {
    last = generateAuthUrl({ vmId: 'vm-01', proxyUrl: '' })
  }
  assert.equal(peekAuthUrlSession(first.session_id), null)
  assert.ok(peekAuthUrlSession(last.session_id))
  resetAuthUrlSessions()
})
