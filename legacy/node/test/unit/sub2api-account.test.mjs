import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  isSub2apiAccountExport,
  pickSub2apiAccount,
  sub2apiAccountToOauth,
  oauthToSub2apiExport,
  parseCredentialEdit,
} from '../../src/lib/oauth/sub2api-account.mjs'

const exportDoc = {
  exported_at: '2026-08-23T12:00:06Z',
  proxies: [{ host: '10.1.2.3', port: 5580 }],
  accounts: [
    {
      name: 'claude-pro-2',
      platform: 'anthropic',
      type: 'oauth',
      credentials: {
        access_token: 'sk-ant-oat01-TEST',
        refresh_token: 'sk-ant-ort01-TEST',
        expires_at: 1787486457,
        email_address: 'user@example.com',
        account_uuid: 'acct-1',
        org_uuid: 'org-1',
        scope: 'user:inference user:profile user:sessions:claude_code',
      },
      extra: {
        account_uuid: 'acct-extra',
        email_address: 'extra@example.com',
        claude_environment_profile_pool: {
          slots: [{ environment: 'windows', profile: { device_id: 'win-device', client_version: '2.1.191' } }],
        },
      },
    },
  ],
}

test('detects account exports and ignores token-less wrappers', () => {
  assert.equal(isSub2apiAccountExport(exportDoc), true)
  assert.equal(isSub2apiAccountExport(exportDoc.accounts[0]), true)
  assert.equal(isSub2apiAccountExport({ vm_id: 'vm-30', access_token: 'x' }), false)
  assert.equal(isSub2apiAccountExport({ credentials: {} }), false)
})

test('transcribes OAuth only — no Windows device profile', () => {
  const oauth = sub2apiAccountToOauth(exportDoc)
  assert.equal(oauth.access_token, 'sk-ant-oat01-TEST')
  assert.equal(oauth.refresh_token, 'sk-ant-ort01-TEST')
  assert.equal(oauth.expires_at, 1787486457)
  assert.equal(oauth.email, 'user@example.com')
  assert.equal(oauth.account_uuid, 'acct-1')
  assert.equal(oauth.org_uuid, 'org-1')
  assert.deepEqual(oauth.scopes, ['user:inference', 'user:profile', 'user:sessions:claude_code'])
  assert.equal(oauth.source, 'sub2api-account-export')
  assert.equal(oauth.device_id, undefined)
  assert.equal(pickSub2apiAccount(exportDoc).name, 'claude-pro-2')
})

test('oauthToSub2apiExport round-trips through parseCredentialEdit', () => {
  const exported = oauthToSub2apiExport(
    { id: 'vm-01', name: 'slot-01', max_concurrency: 4, email: 'user@example.com' },
    {
      access_token: 'sk-ant-oat01-TEST',
      refresh_token: 'sk-ant-ort01-TEST',
      expires_at: 1787486457000,
      email: 'user@example.com',
      account_uuid: 'acct-1',
      org_uuid: 'org-1',
      scope: 'user:inference user:profile',
    },
    { now: new Date('2026-08-26T06:00:00.000Z') },
  )
  assert.equal(exported.type, 'sub2api-data')
  assert.equal(exported.version, 1)
  assert.equal(exported.exported_at, '2026-08-26T06:00:00.000Z')
  assert.equal(exported.accounts[0].name, 'slot-01')
  assert.equal(exported.accounts[0].platform, 'anthropic')
  assert.equal(exported.accounts[0].type, 'oauth')
  assert.equal(exported.accounts[0].concurrency, 4)
  assert.equal(exported.accounts[0].credentials.expires_at, 1787486457)
  assert.equal(isSub2apiAccountExport(exported), true)
  const parsed = parseCredentialEdit(exported)
  assert.equal(parsed.access_token, 'sk-ant-oat01-TEST')
  assert.equal(parsed.refresh_token, 'sk-ant-ort01-TEST')
  assert.equal(parsed.expires_at, 1787486457)
  assert.equal(parsed.email, 'user@example.com')
  assert.equal(parsed.account_uuid, 'acct-1')
  assert.equal(parseCredentialEdit({ export: exported }).access_token, 'sk-ant-oat01-TEST')
  assert.equal(parseCredentialEdit({ access_token: 'sk-ant-oat01-RAW' }).access_token, 'sk-ant-oat01-RAW')
  assert.equal(parseCredentialEdit({ credentials: {} }), null)
})

test('console API key export round-trips as apikey', () => {
  const exported = oauthToSub2apiExport(
    { id: 'vm-08', name: 'console-slot', claude: { mode: 'apikey' } },
    { type: 'apikey', api_key: 'sk-ant-api03-TEST', access_token: 'sk-ant-api03-TEST' },
    { now: new Date('2026-08-27T00:00:00.000Z') },
  )
  assert.equal(exported.accounts[0].type, 'apikey')
  assert.equal(exported.accounts[0].credentials.api_key, 'sk-ant-api03-TEST')
  assert.equal(exported.accounts[0].credentials.access_token, undefined)
  const parsed = parseCredentialEdit(exported)
  assert.equal(parsed.mode, 'apikey')
  assert.equal(parsed.api_key, 'sk-ant-api03-TEST')
})

test('parses latest claudeAiOauth, anthropicApiKey, and subscription metadata without leaking device_id', () => {
  const nativeOauth = parseCredentialEdit({
    type: 'oauth',
    authScheme: 'authorization_bearer',
    claudeAiOauth: {
      accessToken: 'sk-ant-oat01-NATIVE',
      refreshToken: 'sk-ant-ort01-NATIVE',
      expiresAt: 1_900_000_000_000,
      accountUuid: 'acct-native',
      orgUuid: 'org-native',
      scopes: ['user:inference', 'user:profile'],
      subscriptionType: 'max',
      rateLimitTier: 'default_claude_max_20x',
    },
    machineProfile: { device_id: 'a'.repeat(64) },
  })
  assert.equal(nativeOauth.access_token, 'sk-ant-oat01-NATIVE')
  assert.equal(nativeOauth.refresh_token, 'sk-ant-ort01-NATIVE')
  assert.equal(nativeOauth.expires_at, 1_900_000_000)
  assert.equal(nativeOauth.account_uuid, 'acct-native')
  assert.equal(nativeOauth.subscription_type, 'max')
  assert.equal(nativeOauth.rate_limit_tier, 'default_claude_max_20x')
  assert.equal(nativeOauth.device_id, undefined)

  const nativeApiKey = parseCredentialEdit({
    type: 'apikey',
    authScheme: 'x_api_key',
    anthropicApiKey: {
      apiKey: 'sk-ant-api03-NATIVE',
      baseUrl: 'https://proxy.anthropic.example',
    },
  })
  assert.equal(nativeApiKey.mode, 'apikey')
  assert.equal(nativeApiKey.api_key, 'sk-ant-api03-NATIVE')
  assert.equal(nativeApiKey.base_url, 'https://proxy.anthropic.example')
  assert.equal(nativeApiKey.auth_scheme, 'x_api_key')

  const exported = oauthToSub2apiExport(
    {
      id: 'vm-02',
      name: 'max-slot',
      claude: {
        email: 'max@example.com',
        account_uuid: 'acct-max',
        org_uuid: 'org-max',
        subscription_type: 'max',
        rate_limit_tier: 'default_claude_max_5x',
        account_tier: 'max',
        account_tier_source: 'profile',
        oauth_registration: 'oauth',
        subscription_profile: { plan: 'max', seats: 1 },
        subscription_expires_at: '2027-01-01T00:00:00Z',
      },
    },
    {
      access_token: 'sk-ant-oat01-MAX',
      refresh_token: 'sk-ant-ort01-MAX',
      expires_at: 1_900_000_000,
    },
    { accountName: 'max@example.com' },
  )
  assert.equal(exported.accounts[0].name, 'max@example.com')
  const roundTripped = parseCredentialEdit(exported)
  assert.equal(roundTripped.email, 'max@example.com')
  assert.equal(roundTripped.subscription_type, 'max')
  assert.equal(roundTripped.rate_limit_tier, 'default_claude_max_5x')
  assert.equal(roundTripped.account_tier, 'max')
  assert.equal(roundTripped.account_tier_source, 'profile')
  assert.equal(roundTripped.oauth_registration, 'oauth')
  assert.deepEqual(roundTripped.subscription_profile, { plan: 'max', seats: 1 })
  assert.equal(roundTripped.subscription_expires_at, '2027-01-01T00:00:00Z')
  assert.equal(roundTripped.device_id, undefined)

  const fromPkg = parseCredentialEdit({
    type: 'vm2api-vm-package',
    version: 2,
    stateless: true,
    vm: { platform: 'anthropic' },
    account: { email: 'pkg@example.com', account_tier: 'max' },
    credential: { platform: 'anthropic', export: exported },
  })
  assert.equal(fromPkg.access_token, 'sk-ant-oat01-MAX')
  assert.equal(fromPkg.email, 'max@example.com')

  // Top-level email and oauthAccount fallback alongside claudeAiOauth
  const withOauthAccount = sub2apiAccountToOauth({
    claudeAiOauth: { accessToken: 'sk-ant-oat01-OA', refreshToken: 'sk-ant-ort01-OA' },
    email: 'top@example.com',
    oauthAccount: { accountUuid: 'acct-oa', emailAddress: 'oa@example.com', organizationUuid: 'org-oa' },
  })
  assert.equal(withOauthAccount.email, 'top@example.com')
  assert.equal(withOauthAccount.account_uuid, 'acct-oa')
  assert.equal(withOauthAccount.org_uuid, 'org-oa')

  // Empty explicit accountName must not leak vm.id/vm.name
  const anonExport = oauthToSub2apiExport(
    { id: 'vm-99', name: 'vm-99' },
    { access_token: 'sk-ant-oat01-ANON' },
    { accountName: '' },
  )
  assert.equal(anonExport.accounts[0].name, 'claude-oauth')

  // Deeply nested wrappers/profiles stay bounded without stack overflow
  let deepPkg = { type: 'vm2api-vm-package', credential: { platform: 'anthropic', access_token: 'x' } }
  let deepProf = { leaf: 1 }
  for (let i = 0; i < 2000; i++) {
    deepPkg = { type: 'vm2api-vm-package', credential: deepPkg }
    deepProf = { next: deepProf }
  }
  assert.equal(isSub2apiAccountExport(deepPkg), false)
  const bounded = sub2apiAccountToOauth({
    credentials: { access_token: 'sk-ant-oat01-DEEP' },
    extra: { subscription_profile: deepProf },
  })
  assert.equal(bounded.access_token, 'sk-ant-oat01-DEEP')

  // claudeAiOauth accompanied by top-level metadata-only account object preserves account metadata
  const withTopAccount = sub2apiAccountToOauth(
    {
      account: { email: 'new-meta@example.com', subscription_type: 'max' },
      claudeAiOauth: { accessToken: 'sk-ant-oat01-META', refreshToken: 'sk-ant-ort01-META' },
    },
    { claude: { email: 'stale-old@example.com' } },
  )
  assert.equal(withTopAccount.email, 'new-meta@example.com')
  assert.equal(withTopAccount.subscription_type, 'max')

  // Reject vm2api-vm-package targeting non-Anthropic via vm.family or conflicting vm.platform/vm.family
  assert.equal(
    isSub2apiAccountExport({
      type: 'vm2api-vm-package',
      version: 2,
      vm: { family: 'gemini' },
      credential: { auth_method: 'api_key', api_key: 'AIzaSyTest1234567890' },
    }),
    false,
  )
  assert.equal(
    isSub2apiAccountExport({
      type: 'vm2api-vm-package',
      version: 2,
      vm: { platform: 'anthropic', family: 'gemini' },
      credential: { platform: 'anthropic', claudeAiOauth: { accessToken: 'sk-ant-oat01-X' } },
    }),
    false,
  )
  assert.equal(
    sub2apiAccountToOauth({
      account: { email: 'cred-meta@example.com' },
      credentials: { access_token: 'sk-ant-oat01-CM' },
    }).email,
    'cred-meta@example.com',
  )
})
