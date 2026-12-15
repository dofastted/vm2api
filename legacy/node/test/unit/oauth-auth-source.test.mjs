import test from 'node:test'
import assert from 'node:assert/strict'
import { OFFICIAL_CLI_VERSION } from '../../src/lib/identity/vm-identity.mjs'
import { sessionKeyToOAuth, exchangeTokenViaCookieAuth } from '../../src/lib/oauth/cookie-auth.mjs'

/**
 * `src/lib/oauth/auth.js` is local-only and git-ignored ("not part of the
 * published tree"), so a checkout without it is normal, not broken: these cases
 * skip instead of failing. A working tree that does have it gets the full
 * protocol asserted, which is what the fetchImpl seams in cookie-auth.mjs need.
 */
let auth = null
try {
  auth = await import('../../src/lib/oauth/auth.js')
} catch {
  auth = null
}
const localOnly = auth ? {} : { skip: 'src/lib/oauth/auth.js is local-only and absent from this tree' }

const ORG = '11111111-2222-4333-8444-555555555555'
const CLI_UA = `claude-cli/${OFFICIAL_CLI_VERSION} (external, sdk-cli)`
const CODE_UA = `claude-code/${OFFICIAL_CLI_VERSION}`

const json = (body) => ({ ok: true, status: 200, json: async () => body })

/**
 * Stands in for the provider. Records every request so the UA each stage sends
 * can be asserted, and echoes the authorize state back from the POST body the
 * way the provider does.
 */
function fakeProvider({ onAuthorize } = {}) {
  const seen = []
  const fetchImpl = async (url, init = {}) => {
    const u = String(url)
    const parsedBody = typeof init.body === 'string' && init.body ? JSON.parse(init.body) : null
    seen.push({
      url: u.replace(/\?.*/, ''),
      ua: init.headers?.['user-agent'],
      headers: init.headers || {},
      body: parsedBody,
    })
    if (u.includes('/api/organizations')) return json([{ uuid: ORG, raven_type: 'team' }])
    if (u.includes('/authorize')) {
      const sent = JSON.parse(init.body)
      const state = onAuthorize ? onAuthorize(sent) : sent.state
      return json({ redirect_uri: `https://platform.claude.com/oauth/code/callback?code=fixture-code&state=${state}` })
    }
    if (u.includes('/v1/oauth/token')) {
      return json({ access_token: 'fixture-access', refresh_token: 'fixture-refresh', expires_in: 28800 })
    }
    if (u.includes('bootstrap')) {
      return json({
        oauth_account: {
          account_email: 'seam@example.test',
          account_uuid: 'acct-fixture',
          organization_uuid: 'org-fixture',
        },
      })
    }
    if (u.includes('/api/oauth/profile')) {
      return json({
        account: { uuid: 'acct-fixture', email: 'seam@example.test' },
        organization: {
          uuid: 'org-fixture',
          organization_type: 'claude_pro',
          rate_limit_tier: 'default',
          subscription_created_at: '2020-01-01T00:00:00.000Z',
        },
      })
    }
    if (u.includes('/api/oauth/claude_cli/roles')) {
      return json({ organization_role: 'admin', workspace_role: 'workspace_admin' })
    }
    if (u.includes('/claude_code_first_token_date')) return json({ first_token_date: null })
    if (u.includes('/api/eval/')) return json({ features: {} })
    throw new Error(`unexpected request: ${u}`)
  }
  return { fetchImpl, seen }
}

test('the local-only auth module exports the whole OAuth protocol surface', localOnly, () => {
  // It went missing from the working tree once, which left every fetchImpl seam dead.
  for (const name of [
    'resolveOrganizationUuid',
    'authorizeWithSessionKey',
    'exchangeAuthorizationCode',
    'fetchBootstrapIdentity',
    'completeAuthorizedToken',
    'sessionKeyToAuthorizedOAuth',
  ]) {
    assert.equal(typeof auth[name], 'function', `${name} must be exported`)
  }
})

test('the sessionKey seam runs the whole protocol through the injected fetch', localOnly, async () => {
  const { fetchImpl, seen } = fakeProvider()
  const cred = await sessionKeyToOAuth('sk-ant-sid-fixture', { fetchImpl, proxyUrl: '' })

  assert.equal(cred.access_token, 'fixture-access')
  assert.equal(cred.email, 'seam@example.test')
  assert.equal(cred.org_uuid, 'org-fixture')
  assert.deepEqual(
    seen.map((r) => r.url),
    [
      'https://claude.ai/api/organizations',
      `https://claude.ai/v1/oauth/${ORG}/authorize`,
      'https://platform.claude.com/v1/oauth/token',
      'https://api.anthropic.com/api/oauth/profile',
      'https://api.anthropic.com/api/eval/sdk-zAZezfDKGoZuXXKe',
      'https://api.anthropic.com/api/oauth/claude_cli/roles',
      'https://api.anthropic.com/api/organization/claude_code_first_token_date',
      'https://api.anthropic.com/api/eval/sdk-zAZezfDKGoZuXXKe',
      'https://api.anthropic.com/api/claude_cli/bootstrap',
    ],
  )
})

test('the CLI stages send the pinned CLI User-Agent; the cookie stages send the browser one', localOnly, async () => {
  const { fetchImpl, seen } = fakeProvider()
  await sessionKeyToOAuth('sk-ant-sid-fixture', { fetchImpl, proxyUrl: '' })

  const [orgs, authorize, token, profile, evalBefore, roles, firstToken, evalAfter, bootstrap] = seen
  assert.match(orgs.ua, /^Mozilla\/5\.0 /)
  assert.match(authorize.ua, /^Mozilla\/5\.0 /)
  assert.equal(orgs.headers.cookie, 'sessionKey=sk-ant-sid-fixture')
  assert.equal(token.ua, 'axios/1.15.2')
  assert.equal(profile.ua, CODE_UA)
  assert.equal(evalBefore.ua, CODE_UA)
  assert.equal(evalBefore.headers['anthropic-beta'], 'oauth-2025-04-20')
  assert.equal(roles.ua, CODE_UA)
  assert.equal(firstToken.ua, CLI_UA)
  assert.equal(evalAfter.ua, CODE_UA)
  assert.equal(bootstrap.ua, CODE_UA)
  assert.equal(bootstrap.headers['anthropic-beta'], 'oauth-2025-04-20')
})

test('an explicit claude_version overrides the pin, and a malformed one falls back', localOnly, async () => {
  for (const [version, expected] of [
    ['2.1.400', 'axios/1.15.2'],
    ['not-a-version', 'axios/1.15.2'],
  ]) {
    const { fetchImpl, seen } = fakeProvider()
    await auth.exchangeAuthorizationCode({
      code: 'fixture-code',
      codeVerifier: 'fixture-verifier',
      claudeVersion: version,
      fetchImpl,
    })
    assert.equal(seen.at(-1).ua, expected)
  }
})

test('the authorize state is verified before the code is spent', localOnly, async () => {
  const { fetchImpl, seen } = fakeProvider({ onAuthorize: () => 'someone-elses-state' })
  await assert.rejects(() => sessionKeyToOAuth('sk-ant-sid-fixture', { fetchImpl, proxyUrl: '' }), {
    code: 'state_mismatch',
  })
  // Refused at authorize: the token endpoint is never reached.
  assert.ok(!seen.some((r) => r.url.endsWith('/v1/oauth/token')))
})

test('an unbound slot is refused, but local egress goes direct', localOnly, async () => {
  // null/undefined proxy with no injected fetch: refuse rather than quietly
  // leaving through the host route.
  await assert.rejects(() => auth.sessionKeyToAuthorizedOAuth({ sessionKey: 'sk-ant-sid-fixture' }), {
    code: 'proxy_required',
  })
  await assert.rejects(() => auth.exchangeAuthorizationCode({ code: 'c', codeVerifier: 'v', proxyUrl: null }), {
    code: 'proxy_required',
  })
  // '' is a slot on local egress; its exit is the host default route.
  const { fetchImpl } = fakeProvider()
  const cred = await auth.sessionKeyToAuthorizedOAuth({ sessionKey: 'sk-ant-sid-fixture', proxyUrl: '', fetchImpl })
  assert.equal(cred.access_token, 'fixture-access')
})

test(
  'the paste-code seam exchanges and bootstraps through the injected fetch for both oauth and setup-token',
  localOnly,
  async () => {
    for (const runtimeMode of ['oauth', 'setup-token']) {
      const { fetchImpl, seen } = fakeProvider()
      const token = await exchangeTokenViaCookieAuth({
        code: 'fixture-code#fixture-state',
        codeVerifier: 'fixture-verifier',
        runtimeMode,
        fetchImpl,
        proxyUrl: '',
      })
      assert.equal(token.access_token, 'fixture-access')
      assert.equal(token.email, 'seam@example.test')
      assert.equal(token.organization_role, 'admin')
      assert.equal(seen[0].body.state, 'fixture-state')
      assert.equal(seen[0].body.expires_in, undefined)
      assert.deepEqual(
        seen.map((r) => r.url),
        [
          'https://platform.claude.com/v1/oauth/token',
          'https://api.anthropic.com/api/oauth/profile',
          'https://api.anthropic.com/api/eval/sdk-zAZezfDKGoZuXXKe',
          'https://api.anthropic.com/api/oauth/claude_cli/roles',
          'https://api.anthropic.com/api/organization/claude_code_first_token_date',
          'https://api.anthropic.com/api/eval/sdk-zAZezfDKGoZuXXKe',
          'https://api.anthropic.com/api/claude_cli/bootstrap',
        ],
      )
    }

    const { fetchImpl: cbFetch, seen: cbSeen } = fakeProvider()
    const cbToken = await exchangeTokenViaCookieAuth({
      code: 'https://platform.claude.com/oauth/code/callback?code=cb-fixture-code&state=cb-fixture-state',
      codeVerifier: 'fixture-verifier',
      runtimeMode: 'setup-token',
      fetchImpl: cbFetch,
      proxyUrl: '',
    })
    assert.equal(cbToken.access_token, 'fixture-access')
    assert.equal(cbSeen[0].body.code, 'cb-fixture-code')
    assert.equal(cbSeen[0].body.state, 'cb-fixture-state')
    assert.equal(cbSeen[0].body.expires_in, undefined)
  },
)

test('a refusal names its stage and never echoes the token', localOnly, async () => {
  const fetchImpl = async () => ({
    ok: false,
    status: 400,
    json: async () => ({ error: 'invalid_grant', hint: 'sk-ant-oat01-SECRET' }),
  })
  await assert.rejects(
    () => auth.exchangeAuthorizationCode({ code: 'c', codeVerifier: 'v', fetchImpl }),
    (err) => {
      assert.equal(err.code, 'token_exchange_failed')
      assert.ok(!err.message.includes('sk-ant-oat01-SECRET'), 'token must be redacted')
      assert.match(err.message, /\[redacted-token\]/)
      return true
    },
  )
})

test('exchangeTokenViaCookieAuth rejects authorize URLs carrying ?code=true query parameters', localOnly, async () => {
  let called = 0
  const fetchImpl = async () => {
    called += 1
    return json({})
  }
  await assert.rejects(
    () =>
      exchangeTokenViaCookieAuth({
        code: 'https://claude.com/cai/oauth/authorize?code=true&state=st-456',
        codeVerifier: 'verifier-1',
        state: 'st-456',
        fetchImpl,
      }),
    /authorization code is required/i,
  )
  assert.equal(called, 0, 'must reject authorize URL before issuing any token exchange request')
})
