import { test } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { runInNewContext } from 'node:vm'
import { listVms, isCodexVm, summarizeVm } from '../../src/lib/vm/vm-registry.mjs'
import { evaluateAccount } from '../../src/lib/pool/availability.mjs'
import { createSchedulerRuntime } from '../../src/lib/scheduler/scheduler-runtime.mjs'
import {
  needsRefresh,
  expiresAtToMs,
  normalizeOauth,
  mirrorWorkerCredentialsToVm,
  persistOauthToVm,
  markVmRestriction,
  clearVmQuotaRestriction,
  markVmAuthCooldown,
  clearVmAuthCooldown,
  clearRecoverableVmCooldown,
  readVmTempPark,
  setVmTempPark,
  clearVmTempPark,
  restoreScheduleAfterLiveCredential,
  readWorkerCredentialFile,
  readSlotCredentialIdentity,
  writeWorkerCredentialFile,
  ensureOfficialCredentialLink,
  ensureSlotSubscriptionType,
  slotUidGidFromHomeDir,
  ensureSlotClaudeOwnership,
  REFRESH_SKEW_MS,
} from '../../src/lib/oauth/oauth-credentials.mjs'

test('needsRefresh: missing/expired/skew', () => {
  const now = 1_000_000_000_000
  assert.equal(needsRefresh(null, now), true)
  assert.equal(needsRefresh(now / 1000 - 10, now), true)
  assert.equal(needsRefresh(now / 1000 + 60, now), true)
  assert.equal(needsRefresh(now / 1000 + REFRESH_SKEW_MS / 1000 + 120, now), false)
})

test('expiresAtToMs accepts seconds and ms', () => {
  assert.equal(expiresAtToMs(1786951995), 1786951995000)
  assert.equal(expiresAtToMs(1786951995000), 1786951995000)
})

test('normalizeOauth maps both casings and computes expires_at', () => {
  const n = normalizeOauth({
    accessToken: 'at',
    refreshToken: 'rt',
    expires_in: 100,
  })
  assert.equal(n.access_token, 'at')
  assert.equal(n.refresh_token, 'rt')
  assert.ok(n.expires_at > Math.floor(Date.now() / 1000) + 50)
})

test('persist + apply keep other vm fields', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-oauth-'))
  const vmPath = path.join(dir, 'vm-x.json')
  fs.writeFileSync(
    vmPath,
    JSON.stringify({
      id: 'vm-x',
      policy: { maxConcurrency: 2 },
      claude: { email: 'a@b.c', access_token: 'old', refresh_token: 'oldrt', extra: 1, session_key: 'sk-keep' },
    }),
  )
  persistOauthToVm(vmPath, { access_token: 'new', refresh_token: 'newrt', expires_at: 99 })
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  assert.equal(vm.policy.maxConcurrency, 2)
  assert.equal(vm.claude.email, 'a@b.c')
  assert.equal(vm.claude.extra, 1)
  assert.equal(vm.claude.has_access, true)
  assert.equal(vm.claude.has_refresh, true)
  assert.equal(vm.claude.access_token, undefined)
  assert.equal(vm.claude.refresh_token, undefined)
  assert.equal(vm.claude.session_key, undefined)
  assert.equal(vm.claude.expires_at, 99)
  assert.ok(vm.claude._token_version > 0)
})

test('persistOauthToVm returns null for a missing vm file', () => {
  assert.equal(persistOauthToVm('/nonexistent/vm.json', { access_token: 'x' }), null)
})

test('OAuth enrollment survives refresh but is replaced when the slot registers again', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-oauth-registration-'))
  const vmPath = path.join(dir, 'vm-05.json')
  fs.writeFileSync(vmPath, JSON.stringify({ id: 'vm-05' }))
  try {
    const setup = { mode: 'setup-token', access_token: 'access', refresh_token: 'refresh', scope: 'user:profile' }
    const registered = persistOauthToVm(vmPath, { ...setup, oauth_registration: 'console' }, { operatorImport: true })
    assert.equal(summarizeVm(registered).oauth_registration, 'console')
    assert.equal(summarizeVm(persistOauthToVm(vmPath, setup)).oauth_registration, 'console')
    const converted = persistOauthToVm(vmPath, { ...setup, source: 'oauth-to-setup-token' }, { operatorImport: true })
    assert.equal(summarizeVm(converted).credential_mode, 'setup-token')
    assert.equal(summarizeVm(converted).oauth_registration, 'oauth')
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('persistOauthToVm clears leftover oauth_cleared after a live credential', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-oauth-'))
  const vmPath = path.join(dir, 'vm-02.json')
  fs.writeFileSync(
    vmPath,
    JSON.stringify({
      id: 'vm-02',
      status: 'stopped',
      schedulable: false,
      schedule_disabled_reason: 'oauth_cleared',
      claude: {},
    }),
  )
  persistOauthToVm(vmPath, { access_token: 'new', refresh_token: 'newrt', expires_at: 99 })
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  assert.equal(vm.status, 'running')
  assert.equal(vm.schedulable, true)
  assert.equal(vm.schedule_disabled_reason, null)
  assert.equal(vm.claude.has_access, true)
  assert.equal(vm.claude.has_refresh, true)
})

test('persistOauthToVm clears a 401 park after a live ticket is written', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-oauth-'))
  const vmPath = path.join(dir, 'vm-05.json')
  fs.writeFileSync(
    vmPath,
    JSON.stringify({
      id: 'vm-05',
      schedulable: true,
      claude: { has_access: true, has_refresh: true },
    }),
  )
  markVmAuthCooldown(vmPath, {
    until: Date.now() + 120_000,
    reason: 'authentication_failed_after_refresh',
    generation: 9,
  })
  const parked = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  assert.equal(parked.claude.temp_unschedulable_reason, 'authentication_failed_after_refresh')
  assert.equal(parked.claude.oauth_401_generation, 9)
  persistOauthToVm(vmPath, { access_token: 'new', refresh_token: 'newrt', expires_at: 99 })
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  assert.equal(vm.claude.temp_unschedulable_until, undefined)
  assert.equal(vm.claude.temp_unschedulable_reason, undefined)
  assert.equal(vm.claude.oauth_401_generation, undefined)
  clearVmAuthCooldown(vmPath)
  fs.rmSync(dir, { recursive: true, force: true })
})

test('persistOauthToVm does not reopen an operator-disabled slot', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-oauth-'))
  const vmPath = path.join(dir, 'vm-02.json')
  fs.writeFileSync(
    vmPath,
    JSON.stringify({
      id: 'vm-02',
      status: 'paused',
      schedulable: false,
      schedule_disabled_reason: 'disabled',
      claude: {},
    }),
  )
  persistOauthToVm(vmPath, { access_token: 'new', refresh_token: 'newrt', expires_at: 99 })
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  assert.equal(vm.schedulable, false)
  assert.equal(vm.schedule_disabled_reason, 'disabled')
  assert.equal(vm.status, 'paused')
})

test('persistOauthToVm does not un-revoke when the ticket did not rotate', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-oauth-revoked-'))
  const vmPath = path.join(dir, 'vm-50.json')
  fs.writeFileSync(
    vmPath,
    JSON.stringify({
      id: 'vm-50',
      schedulable: false,
      schedule_disabled_reason: 'oauth_revoked',
      claude: {
        has_access: true,
        has_refresh: true,
        expires_at: 1_800_000_000_000,
        refresh_error: 'oauth_revoked',
      },
    }),
  )
  persistOauthToVm(vmPath, {
    access_token: 'same',
    refresh_token: 'same-rt',
    expires_at: 1_800_000_000_000,
  })
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  assert.equal(vm.claude.refresh_error, 'oauth_revoked')
  assert.equal(vm.schedule_disabled_reason, 'oauth_revoked')
  assert.equal(vm.schedulable, false)
})

test('restoreScheduleAfterLiveCredential heals oauth_revoked only on an operator import', () => {
  const vm = {
    status: 'paused',
    schedulable: false,
    schedule_disabled_reason: 'oauth_revoked',
    claude: { has_access: true, has_refresh: true },
  }
  // Background refresh / mirror: 不可调度 stays until an operator acts.
  restoreScheduleAfterLiveCredential(vm)
  assert.equal(vm.schedulable, false)
  assert.equal(vm.unschedulable.reason, 'oauth_revoked')
  restoreScheduleAfterLiveCredential(vm, { operatorImport: true })
  assert.equal(vm.schedulable, true)
  assert.equal(vm.schedule_disabled_reason, null)
  assert.equal(vm.status, 'running')
})

test('persistOauthToVm heals revoke on an operator import even if expiry did not bump', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-oauth-import-'))
  const vmPath = path.join(dir, 'vm-50.json')
  fs.writeFileSync(
    vmPath,
    JSON.stringify({
      id: 'vm-50',
      schedulable: false,
      schedule_disabled_reason: 'oauth_revoked',
      claude: {
        has_access: true,
        has_refresh: true,
        expires_at: 1_800_000_000_000,
        refresh_error: 'oauth_revoked',
      },
    }),
  )
  persistOauthToVm(
    vmPath,
    {
      access_token: 'new',
      refresh_token: 'new-rt',
      expires_at: 1_800_000_000_000,
    },
    { acceptLiveGrant: true, operatorImport: true },
  )
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  assert.equal(vm.claude.refresh_error, null)
  assert.equal(vm.schedule_disabled_reason, null)
  assert.equal(vm.schedulable, true)
  fs.rmSync(dir, { recursive: true, force: true })
})

test('restoreScheduleAfterLiveCredential ignores operator stopped', () => {
  const vm = {
    status: 'stopped',
    schedulable: false,
    schedule_disabled_reason: 'stopped',
    claude: { has_access: true, has_refresh: true },
  }
  restoreScheduleAfterLiveCredential(vm)
  assert.equal(vm.schedulable, false)
  assert.equal(vm.schedule_disabled_reason, 'stopped')
})

test('slot identity only reads worker credentials.json, never leftover dotfile', () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-slot-cred-'))
  const claude = path.join(home, '.claude')
  fs.mkdirSync(claude, { recursive: true })
  fs.writeFileSync(
    path.join(claude, '.credentials.json'),
    JSON.stringify({
      claudeAiOauth: { accountUuid: 'wrong-leftover', accessToken: 'old', refreshToken: 'oldrt' },
    }),
  )
  assert.equal(readWorkerCredentialFile(home), null)
  assert.equal(readSlotCredentialIdentity(home), null)
  fs.writeFileSync(
    path.join(claude, 'credentials.json'),
    JSON.stringify({
      claudeAiOauth: {
        accountUuid: 'slot-account',
        orgUuid: 'slot-org',
        email: 'slot@example.com',
        accessToken: 'live',
        refreshToken: 'livert',
      },
    }),
  )
  const id = readSlotCredentialIdentity(home)
  assert.equal(id.account_uuid, 'slot-account')
  assert.equal(id.org_uuid, 'slot-org')
  assert.equal(id.email, 'slot@example.com')
  assert.equal(id.source, 'slot-credentials.json')
  assert.equal(id.has_access, true)
  assert.ok(!Object.prototype.hasOwnProperty.call(id, 'access_token'))
})

test('readWorkerCredentialFile infers setup-token from inference-only scopes', () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-slot-infer-'))
  const claude = path.join(home, '.claude')
  fs.mkdirSync(claude, { recursive: true })
  fs.writeFileSync(
    path.join(claude, 'credentials.json'),
    JSON.stringify({
      claudeAiOauth: {
        accessToken: 'sk-ant-oat01-NEW',
        refreshToken: 'sk-ant-ort01-NEW',
        scopes: ['user:inference'],
      },
    }),
  )
  const cred = readWorkerCredentialFile(home)
  assert.equal(cred.type, 'setup-token')
  assert.equal(cred.scope, 'user:inference')
})

test('writeWorkerCredentialFile maps inference-only oats to official-setup-token', () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-slot-scope-'))
  writeWorkerCredentialFile(home, {
    type: 'setup-token',
    access_token: 'sk-ant-oat01-SCOPE',
    scope: 'inference',
  })
  const cred = readWorkerCredentialFile(home)
  assert.equal(cred.type, 'official-setup-token')
  assert.equal(cred.scope, 'user:inference')
  const raw = JSON.parse(fs.readFileSync(path.join(home, '.claude', 'credentials.json'), 'utf8'))
  assert.equal(raw.type, 'official-setup-token')
  assert.deepEqual(raw.claudeAiOauth.scopes, ['user:inference'])
  fs.rmSync(home, { recursive: true, force: true })
})

test('writeWorkerCredentialFile preserves full-scope setup-token metadata', () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-slot-full-setup-'))
  writeWorkerCredentialFile(home, {
    type: 'setup-token',
    access_token: 'sk-ant-oat01-SCOPE',
    refresh_token: 'sk-ant-ort01-SCOPE',
    scope: 'user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload',
  })
  const cred = readWorkerCredentialFile(home)
  assert.equal(cred.type, 'setup-token')
  assert.equal(cred.scope, 'user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload')
  const raw = JSON.parse(fs.readFileSync(path.join(home, '.claude', 'credentials.json'), 'utf8'))
  assert.deepEqual(raw.claudeAiOauth.scopes, [
    'user:profile',
    'user:inference',
    'user:sessions:claude_code',
    'user:mcp_servers',
    'user:file_upload',
  ])
  fs.rmSync(home, { recursive: true, force: true })
})

test('writeWorkerCredentialFile stores claudeAiOauth without exposing email inside the VM', () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-slot-write-'))
  writeWorkerCredentialFile(home, {
    access_token: 'sk-ant-oat01-TEST',
    refresh_token: 'sk-ant-ort01-TEST',
    expires_at: 1787486457,
    email: 'slot@example.com',
    account_uuid: 'acct-1',
    org_uuid: 'org-1',
  })
  const cred = readWorkerCredentialFile(home)
  assert.equal(cred.access_token, 'sk-ant-oat01-TEST')
  assert.equal(cred.refresh_token, 'sk-ant-ort01-TEST')
  assert.equal(cred.email, null)
  assert.equal(cred.account_uuid, 'acct-1')
  assert.equal(cred.org_uuid, 'org-1')
  assert.equal(expiresAtToMs(cred.expires_at), 1787486457000)
  const official = path.join(home, '.claude', '.credentials.json')
  const stored = path.join(home, '.claude', 'credentials.json')
  assert.equal(fs.statSync(stored).mode & 0o777, 0o444)
  const text = fs.readFileSync(stored, 'utf8')
  assert.equal(text.includes('slot@example.com'), false)
  const raw = JSON.parse(text)
  assert.equal(raw.email, undefined)
  assert.equal(raw.claudeAiOauth.email, undefined)
  assert.equal(typeof raw.kinGeneration, 'number')
  assert.equal(raw.claudeAiOauth.kinGeneration, raw.kinGeneration)
  assert.equal(fs.lstatSync(official).isSymbolicLink(), true)
  assert.equal(fs.readlinkSync(official), 'credentials.json')
  fs.rmSync(home, { recursive: true, force: true })
})

test('ensureOfficialCredentialLink strips email when adopting or relinking slot credentials', () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-slot-strip-email-'))
  try {
    const claude = path.join(home, '.claude')
    const worker = path.join(claude, 'credentials.json')
    const official = path.join(claude, '.credentials.json')
    fs.mkdirSync(claude, { recursive: true })
    fs.writeFileSync(
      official,
      JSON.stringify({
        email: 'top@example.com',
        claudeAiOauth: {
          accessToken: 'at-adopt',
          refreshToken: 'rt-adopt',
          expiresAt: 2_000,
          email: 'oauth@example.com',
          emailAddress: 'oauth-addr@example.com',
          email_address: 'oauth-snake@example.com',
          accountUuid: 'acct-adopt',
        },
      }),
    )
    const adopted = ensureOfficialCredentialLink(home, { adoptOfficial: true })
    assert.equal(adopted.linked, true)
    assert.equal(adopted.adopted, true)
    const afterAdopt = fs.readFileSync(worker, 'utf8')
    assert.doesNotMatch(afterAdopt, /example\.com|emailAddress|email_address|"email"/)
    assert.equal(readWorkerCredentialFile(home).account_uuid, 'acct-adopt')

    fs.writeFileSync(
      worker,
      JSON.stringify({
        claudeAiOauth: {
          accessToken: 'at-legacy',
          refreshToken: 'rt-legacy',
          expiresAt: 3_000,
          email: 'legacy@example.com',
        },
      }),
    )
    const relinked = ensureOfficialCredentialLink(home, { adoptOfficial: false })
    assert.equal(relinked.linked, true)
    const afterRelink = fs.readFileSync(worker, 'utf8')
    assert.doesNotMatch(afterRelink, /legacy@example\.com|"email"/)
    assert.equal(readWorkerCredentialFile(home).refresh_token, 'rt-legacy')
  } finally {
    fs.rmSync(home, { recursive: true, force: true })
  }
})

test('writeWorkerCredentialFile stores subscriptionType and falls back to the vm plan', () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-slot-sub-'))
  writeWorkerCredentialFile(home, {
    type: 'setup-token',
    access_token: 'sk-ant-oat01-SUB',
    subscription_type: 'max',
  })
  let raw = JSON.parse(fs.readFileSync(path.join(home, '.claude', 'credentials.json'), 'utf8'))
  assert.equal(raw.claudeAiOauth.subscriptionType, 'max')
  assert.equal(readWorkerCredentialFile(home).subscription_type, 'max')
  writeWorkerCredentialFile(home, {
    type: 'setup-token',
    access_token: 'sk-ant-oat01-SUB',
    account_tier: 'pro',
  })
  raw = JSON.parse(fs.readFileSync(path.join(home, '.claude', 'credentials.json'), 'utf8'))
  assert.equal(raw.claudeAiOauth.subscriptionType, 'pro')
  writeWorkerCredentialFile(home, {
    type: 'setup-token',
    access_token: 'sk-ant-oat01-SUB',
  })
  raw = JSON.parse(fs.readFileSync(path.join(home, '.claude', 'credentials.json'), 'utf8'))
  assert.equal(raw.claudeAiOauth.subscriptionType, 'pro')
  fs.rmSync(home, { recursive: true, force: true })
})

test('ensureSlotSubscriptionType fills an old credential and keeps an existing plan', () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-slot-migrate-'))
  const file = path.join(home, '.claude', 'credentials.json')
  fs.mkdirSync(path.dirname(file), { recursive: true })
  fs.writeFileSync(file, JSON.stringify({ claudeAiOauth: { accessToken: 'sk-ant-oat01-OLD' } }))
  assert.deepEqual(ensureSlotSubscriptionType(home, 'max'), { wrote: true, subscriptionType: 'max' })
  assert.equal(JSON.parse(fs.readFileSync(file, 'utf8')).claudeAiOauth.subscriptionType, 'max')
  assert.deepEqual(ensureSlotSubscriptionType(home, 'pro'), { wrote: false, reason: 'present' })
  fs.rmSync(home, { recursive: true, force: true })
})

for (const subscriptionType of [undefined, 'pro']) {
  test(`startup preserves an identified Max plan when the credential contains ${subscriptionType || 'no plan'}`, (t) => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-startup-plan-'))
    t.after(() => fs.rmSync(root, { recursive: true, force: true }))
    const home = path.join(root, 'vms', 'vm-max', 'cli-home')
    const file = path.join(home, '.claude', 'credentials.json')
    fs.mkdirSync(path.dirname(file), { recursive: true })
    const oauth = { accessToken: 'fixture-access', refreshToken: 'fixture-refresh', subscriptionType }
    fs.writeFileSync(file, JSON.stringify({ claudeAiOauth: oauth, kinGeneration: 42 }))
    fs.writeFileSync(
      path.join(root, 'vms', 'vm-max.json'),
      JSON.stringify({
        id: 'vm-max',
        claude: { account_tier: 'max', account_tier_source: 'usage', has_access: true },
      }),
    )
    const source = fs.readFileSync(new URL('../../src/server.mjs', import.meta.url), 'utf8')
    const start = source.indexOf(
      'for (const vm of listVms(cfg.paths.project)) {\n  if (isCodexVm(vm)) continue\n  try {\n    ensureSlotSubscriptionType',
    )
    assert.ok(start >= 0, 'the startup credential migration must be exercised')
    const end = source.indexOf('\ncliNodeGuard =', start)
    assert.ok(end > start)
    runInNewContext(source.slice(start, end), {
      listVms,
      isCodexVm,
      ensureSlotSubscriptionType,
      path,
      cfg: { paths: { project: root } },
      console,
    })
    const doc = JSON.parse(fs.readFileSync(file, 'utf8'))
    assert.equal(doc.claudeAiOauth.subscriptionType, 'max')
    assert.equal(doc.claudeAiOauth.accessToken, oauth.accessToken)
    assert.equal(doc.claudeAiOauth.refreshToken, oauth.refreshToken)
    assert.equal(doc.kinGeneration, 42)
    const written = fs.readFileSync(file, 'utf8')
    const mtime = fs.statSync(file).mtimeMs
    runInNewContext(source.slice(start, end), {
      listVms,
      isCodexVm,
      ensureSlotSubscriptionType,
      path,
      cfg: { paths: { project: root } },
      console,
    })
    assert.equal(fs.readFileSync(file, 'utf8'), written)
    assert.equal(fs.statSync(file).mtimeMs, mtime, 'a correct plan must not rewrite the ticket on every start')
  })
}

test('slotUidGidFromHomeDir maps numeric and named slot homes', () => {
  assert.deepEqual(slotUidGidFromHomeDir('/opt/kin-gateway-rust/vms/vm-03/cli-home'), { uid: 10003, gid: 987 })
  assert.deepEqual(slotUidGidFromHomeDir('/opt/vm2api/vms/claude-ios-145/cli-home'), { uid: 10001, gid: 987 })
  assert.deepEqual(slotUidGidFromHomeDir('/opt/kin-gateway/vms/bloat-ranges-3hicloudcom/cli-home'), {
    uid: 10001,
    gid: 987,
  })
  assert.equal(slotUidGidFromHomeDir('/tmp/kin-slot-write-xxx'), null)
})

test('ensureSlotClaudeOwnership creates the worker .claude dir', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-claude-own-'))
  const home = path.join(root, 'vms', 'vm-03', 'cli-home')
  fs.mkdirSync(home, { recursive: true })
  ensureSlotClaudeOwnership(home)
  assert.equal(fs.existsSync(path.join(home, '.claude')), true)
  fs.rmSync(root, { recursive: true, force: true })
})

test('persistOauthToVm writes scope from scopes array', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-scope-'))
  const vmPath = path.join(dir, 'vm-05.json')
  fs.writeFileSync(
    vmPath,
    JSON.stringify({
      id: 'vm-05',
      claude: { mode: 'oauth', scope: 'user:profile user:inference', has_access: true, has_refresh: true },
    }),
  )
  persistOauthToVm(
    vmPath,
    {
      type: 'setup-token',
      access_token: 'sk-ant-oat01-NEW',
      refresh_token: 'sk-ant-ort01-NEW',
      scopes: ['user:inference'],
      source: 'oauth-setup-token',
    },
    { acceptLiveGrant: true },
  )
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  assert.equal(vm.claude.mode, 'setup-token')
  assert.equal(vm.claude.scope, 'user:inference')
})

test('persistOauthToVm writes flattened oauth_account identity', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-ident-'))
  const vmPath = path.join(dir, 'vm-06.json')
  fs.writeFileSync(vmPath, JSON.stringify({ id: 'vm-06', claude: { mode: 'setup-token' } }))
  persistOauthToVm(
    vmPath,
    {
      type: 'setup-token',
      access_token: 'sk-ant-oat01-ID',
      refresh_token: 'sk-ant-ort01-ID',
      oauth_account: {
        account_uuid: 'acct-persist',
        account_email: 'persist@example.com',
        organization_uuid: 'org-persist',
      },
    },
    { acceptLiveGrant: true },
  )
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  assert.equal(vm.claude.email, 'persist@example.com')
  assert.equal(vm.claude.account_uuid, 'acct-persist')
  assert.equal(vm.claude.org_uuid, 'org-persist')
  fs.rmSync(dir, { recursive: true, force: true })
})

test('official setup-token persist omits refresh and marks mode', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-setup-token-'))
  const vmPath = path.join(dir, 'vm-05.json')
  fs.writeFileSync(
    vmPath,
    JSON.stringify({
      id: 'vm-05',
      schedulable: false,
      schedule_disabled_reason: 'disabled',
      claude: { mode: 'oauth', has_access: true, has_refresh: true, email: 'a@b.c' },
    }),
  )
  persistOauthToVm(
    vmPath,
    {
      type: 'setup-token',
      mode: 'setup-token',
      access_token: 'sk-ant-oat01-SETUP',
      source: 'claude-setup-token',
      expires_at: Date.now() + 365 * 24 * 60 * 60 * 1000,
    },
    { acceptLiveGrant: true },
  )
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  assert.equal(vm.claude.mode, 'official-setup-token')
  assert.equal(vm.claude.has_access, true)
  assert.equal(vm.claude.has_refresh, false)
  assert.equal(vm.claude.source, 'claude-setup-token')
  assert.equal(vm.schedule_disabled_reason, 'disabled')

  const home = path.join(dir, 'cli-home')
  writeWorkerCredentialFile(home, {
    type: 'setup-token',
    access_token: 'sk-ant-oat01-SETUP',
    expires_at: vm.claude.expires_at,
    scope: 'user:inference',
  })
  const raw = JSON.parse(fs.readFileSync(path.join(home, '.claude', 'credentials.json'), 'utf8'))
  assert.equal(raw.type, 'official-setup-token')
  assert.equal(raw.claudeAiOauth.type, 'official-setup-token')
  assert.ok(!Object.prototype.hasOwnProperty.call(raw.claudeAiOauth, 'refreshToken'))
  const cred = readWorkerCredentialFile(home)
  assert.equal(cred.type, 'official-setup-token')
  assert.equal(cred.refresh_token, '')
})

test('clearRecoverableVmCooldown drops stale Codex codex_limited_until', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-oauth-codex-'))
  const until = new Date(Date.now() + 86_400_000).toISOString()
  const vmPath = path.join(dir, 'vm-codex.json')
  fs.writeFileSync(
    vmPath,
    JSON.stringify({
      id: 'vm-codex',
      platform: 'openai',
      temp_unschedulable_reason: 'quota_5h_header',
      codex: { extra: { codex_limited_until: until, codex_5h_used_percent: 0 } },
    }),
  )
  clearRecoverableVmCooldown(vmPath)
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  assert.equal(vm.temp_unschedulable_reason, undefined)
  assert.equal(vm.codex.extra.codex_limited_until, undefined)
})

test('clearRecoverableVmCooldown keeps Codex park when grant is dead', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-oauth-codex-dead-'))
  const until = new Date(Date.now() + 86_400_000).toISOString()
  const vmPath = path.join(dir, 'vm-codex.json')
  fs.writeFileSync(
    vmPath,
    JSON.stringify({
      id: 'vm-codex',
      temp_unschedulable_reason: 'oauth_revoked',
      codex: { extra: { codex_limited_until: until } },
    }),
  )
  clearRecoverableVmCooldown(vmPath)
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  assert.equal(vm.temp_unschedulable_reason, 'oauth_revoked')
  assert.equal(vm.codex.extra.codex_limited_until, until)
})

test('custom duration quota park (quota_24h_header) is preserved by auth healing and cleared by clearVmQuotaRestriction', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-oauth-quota-24h-'))
  try {
    const vmPath = path.join(dir, 'vm-codex-24h.json')
    const until = Date.now() + 60_000
    fs.writeFileSync(
      vmPath,
      JSON.stringify({
        id: 'vm-codex-24h',
        platform: 'openai',
        schedulable: true,
        claude: {},
      }),
    )
    markVmRestriction(vmPath, { until, reason: 'quota_24h_header' })

    clearVmAuthCooldown(vmPath)
    let vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
    assert.equal(vm.temp_unschedulable_reason, 'quota_24h_header')
    assert.equal(vm.claude.temp_unschedulable_reason, 'quota_24h_header')

    clearVmQuotaRestriction(vmPath)
    vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
    assert.equal(vm.temp_unschedulable_reason, undefined)
    assert.equal(vm.temp_unschedulable_until, undefined)
    assert.equal(vm.claude.temp_unschedulable_reason, undefined)
    assert.equal(vm.claude.temp_unschedulable_until, undefined)
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('temp park SSOT keeps claude.* and top-level identical across expired quota -> auth cooldown and writes 0600 (A2/A3)', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-oauth-a2-a3-'))
  try {
    const vmPath = path.join(dir, 'vm-a2.json')
    const now = Date.now()
    const expiredUntil = now - 60_000
    const futureQuota = now + 30_000
    const futureAuth = now + 300_000
    fs.writeFileSync(
      vmPath,
      JSON.stringify({
        id: 'vm-a2',
        status: 'running',
        schedulable: true,
        claude: { has_access: true, has_refresh: true },
      }),
      { mode: 0o644 },
    )

    // 1. Quota restriction sets both mirrors and enforces 0600 file permissions.
    markVmRestriction(vmPath, { until: futureQuota, reason: 'quota_5h_header' })
    let vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
    assert.equal(vm.temp_unschedulable_until, futureQuota)
    assert.equal(vm.claude.temp_unschedulable_until, futureQuota)
    assert.equal(vm.temp_unschedulable_reason, 'quota_5h_header')
    assert.equal(vm.claude.temp_unschedulable_reason, 'quota_5h_header')
    if (process.platform !== 'win32') {
      assert.equal(fs.statSync(vmPath).mode & 0o777, 0o600)
    }

    // 2. Simulate quota park expiring, then 401 triggers markVmAuthCooldown.
    vm.temp_unschedulable_until = expiredUntil
    vm.claude.temp_unschedulable_until = expiredUntil
    fs.writeFileSync(vmPath, JSON.stringify(vm, null, 2), { mode: 0o644 })

    markVmAuthCooldown(vmPath, {
      until: futureAuth,
      reason: 'authentication_failed_after_refresh',
      generation: 7,
    })
    vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
    assert.equal(vm.temp_unschedulable_until, futureAuth, 'top-level until must match claude.* after auth cooldown')
    assert.equal(vm.claude.temp_unschedulable_until, futureAuth)
    assert.equal(vm.temp_unschedulable_reason, 'authentication_failed_after_refresh')
    assert.equal(vm.claude.temp_unschedulable_reason, 'authentication_failed_after_refresh')
    assert.equal(vm.claude.oauth_401_generation, 7)
    assert.deepEqual(readVmTempPark(vm, { now }), {
      until: futureAuth,
      reason: 'authentication_failed_after_refresh',
      active: true,
    })
    if (process.platform !== 'win32') {
      assert.equal(fs.statSync(vmPath).mode & 0o777, 0o600)
    }

    // 3. Clearing auth cooldown clears BOTH claude.* and top-level fields.
    clearVmAuthCooldown(vmPath)
    vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
    assert.equal(vm.temp_unschedulable_until, undefined)
    assert.equal(vm.temp_unschedulable_reason, undefined)
    assert.equal(vm.claude.temp_unschedulable_until, undefined)
    assert.equal(vm.claude.temp_unschedulable_reason, undefined)
    assert.equal(vm.claude.oauth_401_generation, undefined)

    // 4. Setting until <= now (or null) deletes both until fields (single-RMW local restriction).
    markVmRestriction(vmPath, { until: futureQuota, reason: 'quota_5h_header' })
    markVmRestriction(vmPath, { until: null, reason: 'quota_5h_local' })
    vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
    assert.equal(vm.temp_unschedulable_until, undefined)
    assert.equal(vm.claude.temp_unschedulable_until, undefined)
    assert.equal(vm.temp_unschedulable_reason, 'quota_5h_local')
    assert.equal(vm.claude.temp_unschedulable_reason, 'quota_5h_local')

    // 5. clearVmQuotaRestriction and clearRecoverableVmCooldown enforce 0600 permissions.
    fs.chmodSync(vmPath, 0o644)
    clearVmQuotaRestriction(vmPath)
    if (process.platform !== 'win32') {
      assert.equal(fs.statSync(vmPath).mode & 0o777, 0o600)
    }
    markVmRestriction(vmPath, { until: futureQuota, reason: 'rate_limited' })
    fs.chmodSync(vmPath, 0o644)
    clearRecoverableVmCooldown(vmPath)
    if (process.platform !== 'win32') {
      assert.equal(fs.statSync(vmPath).mode & 0o777, 0o600)
    }

    // 6. Helper contract checks: readVmTempPark prefers active future deadline over stale expired mirror.
    const skewed = {
      temp_unschedulable_until: expiredUntil,
      temp_unschedulable_reason: 'quota_5h_header',
      claude: {
        temp_unschedulable_until: futureAuth,
        temp_unschedulable_reason: 'authentication_failed_after_refresh',
      },
    }
    assert.deepEqual(readVmTempPark(skewed, { now }), {
      until: futureAuth,
      reason: 'authentication_failed_after_refresh',
      active: true,
    })
    setVmTempPark(skewed, { until: expiredUntil, reason: 'quota_5h_local', now })
    assert.equal(skewed.temp_unschedulable_until, undefined)
    assert.equal(skewed.claude.temp_unschedulable_until, undefined)
    clearVmTempPark(skewed)
    assert.equal(skewed.temp_unschedulable_reason, undefined)
    assert.equal(skewed.claude.temp_unschedulable_reason, undefined)
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('persistOauthToVm and mirrorWorkerCredentialsToVm preserve active quota parks while clearing auth cooldowns (M1)', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-oauth-m1-quota-'))
  try {
    const vmPath = path.join(dir, 'vm-m1.json')
    const homeDir = path.join(dir, 'cli-home')
    const now = Date.now()
    const quotaUntil = now + 3_600_000
    fs.writeFileSync(
      vmPath,
      JSON.stringify({
        id: 'vm-m1',
        status: 'running',
        schedulable: true,
        claude: { has_access: true, has_refresh: true },
      }),
    )

    // 1. Quota park via markVmRestriction MUST survive persistOauthToVm and mirrorWorkerCredentialsToVm
    markVmRestriction(vmPath, { until: quotaUntil, reason: 'quota_5h' })
    persistOauthToVm(vmPath, {
      access_token: 'sk-ant-oat01-FRESH',
      refresh_token: 'sk-ant-ort01-FRESH',
      expires_at: now + 7_200_000,
    })
    writeWorkerCredentialFile(homeDir, {
      access_token: 'sk-ant-oat01-MIRRORED',
      refresh_token: 'sk-ant-ort01-MIRRORED',
      expires_at: now + 7_200_000,
    })
    mirrorWorkerCredentialsToVm(vmPath, homeDir)

    let vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
    assert.equal(vm.temp_unschedulable_until, quotaUntil)
    assert.equal(vm.temp_unschedulable_reason, 'quota_5h')
    assert.equal(vm.claude.temp_unschedulable_until, quotaUntil)
    assert.equal(vm.claude.temp_unschedulable_reason, 'quota_5h')
    assert.deepEqual(readVmTempPark(vm, { now }), {
      until: quotaUntil,
      reason: 'quota_5h',
      active: true,
    })

    // Both downstream readers (scheduler-runtime & availability) must still see the active quota park.
    const avail = evaluateAccount({ vm, now })
    assert.equal(avail.accept, false)
    assert.equal(avail.key, 'cool')
    assert.equal(avail.reason, 'cooldown')
    assert.equal(avail.until, quotaUntil)
    const schedRuntime = createSchedulerRuntime({
      cfg: { paths: { project: '' } },
      getRoutingConfig: () => ({ pool: {}, concurrency: {} }),
      getVms: () => [vm],
      accountQuota: {},
      client: { isStandby: true, stopped: true },
      telemetryIntervalMs: 0,
    })
    const tel = schedRuntime.buildTelemetryBatch({ now }).find((u) => u.node_key === 'claude_vm:vm-m1')
    assert.ok(tel)
    assert.equal(tel.schedulable, false)
    assert.equal(tel.temp_unschedulable_until_ms, quotaUntil)
    assert.equal(tel.temp_unschedulable_reason, 'quota_5h')

    // 2. Legacy skewed record: top-level quota park + claude auth cooldown -> refresh drops auth cooldown & preserves quota park on both mirrors
    vm.temp_unschedulable_until = quotaUntil
    vm.temp_unschedulable_reason = 'quota_5h'
    vm.claude.temp_unschedulable_until = now + 7_200_000
    vm.claude.temp_unschedulable_reason = 'authentication_failed_after_refresh'
    vm.claude.oauth_401_generation = 4
    fs.writeFileSync(vmPath, JSON.stringify(vm))

    persistOauthToVm(vmPath, {
      access_token: 'sk-ant-oat01-HEAL-SKEW',
      refresh_token: 'sk-ant-ort01-HEAL-SKEW',
      expires_at: now + 9_000_000,
    })
    vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
    assert.equal(vm.temp_unschedulable_until, quotaUntil)
    assert.equal(vm.temp_unschedulable_reason, 'quota_5h')
    assert.equal(vm.claude.temp_unschedulable_until, quotaUntil)
    assert.equal(vm.claude.temp_unschedulable_reason, 'quota_5h')
    assert.equal(vm.claude.oauth_401_generation, undefined)

    // 3. Non-quota auth cooldowns ('auth_failed', 'oauth_refresh_failed') ARE cleared on refresh
    for (const authReason of ['auth_failed', 'oauth_refresh_failed']) {
      markVmAuthCooldown(vmPath, { until: now + 300_000, reason: authReason, generation: 8 })
      persistOauthToVm(vmPath, {
        access_token: `sk-ant-oat01-${authReason}`,
        refresh_token: `sk-ant-ort01-${authReason}`,
        expires_at: now + 10_000_000,
      })
      vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
      assert.equal(vm.temp_unschedulable_until, undefined, `${authReason} must clear top-level until`)
      assert.equal(vm.temp_unschedulable_reason, undefined, `${authReason} must clear top-level reason`)
      assert.equal(vm.claude.temp_unschedulable_until, undefined, `${authReason} must clear claude until`)
      assert.equal(vm.claude.temp_unschedulable_reason, undefined, `${authReason} must clear claude reason`)
      assert.equal(vm.claude.oauth_401_generation, undefined)
    }
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})
