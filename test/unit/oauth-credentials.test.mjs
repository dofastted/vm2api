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
  isolateLocalEgressCredential,
  panelWorkerCredentialPath,
  writeWorkerCredentialFile,
  ensureOfficialCredentialLink,
  ensureSlotSubscriptionType,
  slotUidGidFromHomeDir,
  ensureSlotClaudeOwnership,
  syncSlotClaudeProfileJson,
  wipeSlotSessionAndTelemetryState,
  REFRESH_SKEW_MS,
} from '../../src/lib/oauth/oauth-credentials.mjs'
import { createImportCommit } from '../../src/lib/oauth/import-commit.mjs'
import { getSlotSessionEpoch } from '../../src/lib/protocol/issued-tool-replay.mjs'
import { writeKernelConfig } from '../../src/lib/transport/rust-kernel-supervisor.mjs'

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

test('local egress migration keeps refresh authority on the host and projects access through both slot aliases', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-local-credential-isolation-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const vm = { id: 'vm-local', proxy: { id: 'px-local', scheme: 'local', host: 'local' } }
  const home = path.join(root, 'vms', vm.id, 'cli-home')
  const claude = path.join(home, '.claude')
  const worker = path.join(claude, 'credentials.json')
  const official = path.join(claude, '.credentials.json')
  fs.mkdirSync(claude, { recursive: true })
  fs.writeFileSync(
    worker,
    JSON.stringify({ claudeAiOauth: { accessToken: 'at-old', refreshToken: 'rt-old', expiresAt: 2_000 } }),
  )
  fs.writeFileSync(
    official,
    JSON.stringify({
      claudeAiOauth: { accessToken: 'at-new', refreshToken: 'rt-new', expiresAt: 3_000 },
      legacy: { refresh_token: 'rt-shadow' },
    }),
  )

  const isolated = isolateLocalEgressCredential(home, vm)
  assert.equal(isolated.isolated, true)
  assert.equal(isolated.migrated, true)
  const panel = JSON.parse(fs.readFileSync(panelWorkerCredentialPath(home), 'utf8')).claudeAiOauth
  const projected = JSON.parse(fs.readFileSync(worker, 'utf8')).claudeAiOauth
  assert.equal(panel.refreshToken, 'rt-new')
  assert.equal(projected.accessToken, 'at-new')
  assert.equal(projected.refreshToken, undefined)
  assert.doesNotMatch(fs.readFileSync(worker, 'utf8'), /rt-shadow|refresh_token/)
  assert.equal(fs.readlinkSync(official), 'credentials.json')
  assert.equal(readWorkerCredentialFile(home).refresh_token, 'rt-new')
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

test('single-slot machine_profile co-dispatches in credentials.json + kernel.json, dual-writes .claude.json, and resets on account swap', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-slot-profile-swap-'))
  try {
    const vmId = 'vm-swap-01'
    const slotDir = path.join(root, 'vms', vmId)
    const homeDir = path.join(slotDir, 'cli-home')
    const runDir = path.join(slotDir, 'run')
    fs.mkdirSync(path.join(homeDir, '.claude'), { recursive: true })
    fs.mkdirSync(runDir, { recursive: true })
    const vmPath = path.join(root, 'vms', `${vmId}.json`)
    fs.writeFileSync(
      vmPath,
      JSON.stringify({
        id: vmId,
        status: 'running',
        dataplane: 'crag',
        crag_kernel_version: 'v2',
        proxy: { id: 'px-1', host: '127.0.0.1', port: 1080, scheme: 'socks5', url: 'socks5://127.0.0.1:1080' },
        fingerprint: { username: 'kincli' },
        runtime: { type: 'docker', worker_run_dir: runDir },
        claude: {},
      }),
    )

    const schedulerDeletes = []
    const resetCalls = []
    const restartCalls = []
    const { commitImportedOauth } = createImportCommit({
      cfg: { paths: { project: root } },
      accountQuota: { rebindToVm() {}, clearGrantRevokeLeftover() {} },
      schedulerRuntime: {
        async deleteSticky(filter) {
          schedulerDeletes.push(filter)
          return { deleted: 1 }
        },
      },
      importWorkerCredential: async (exec, cred) => {
        writeWorkerCredentialFile(exec.homeDir, cred)
        return { ok: true, status: 200 }
      },
      notifyRustKernelSlotReset: async (_exec, opts) => {
        resetCalls.push(opts)
        return { ok: true }
      },
      restartRustKernel: async (_exec, opts) => {
        restartCalls.push(opts)
        return { ok: true }
      },
    })

    const http = await import('node:http')
    const sock = path.join(runDir, 'kernel.sock')
    const tokenFile = path.join(runDir, 'internal.token')
    fs.writeFileSync(tokenFile, 'tok-swap\n')
    const srv = http.createServer((_req, res) => {
      res.setHeader('content-type', 'application/json')
      res.end(
        JSON.stringify({
          ok: true,
          engine: 'rust',
          cli_pid: 99,
          ready_slots: 1,
          capabilities: ['slot_machine_profile_v1'],
        }),
      )
    })
    await new Promise((resolve) => srv.listen(sock, resolve))

    const prevMock = process.env.KIN_CRS_MOCK
    delete process.env.KIN_CRS_MOCK
    let saved1
    let epochBefore
    try {
      // 1. First account bind (`acct-alpha`)
      const existing1 = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
      existing1.runtime = { ...existing1.runtime, kernel_socket: sock, worker_token_file: tokenFile }
      fs.writeFileSync(vmPath, JSON.stringify(existing1))
      const r1 = await commitImportedOauth({
        vmId,
        vmPath,
        existing: existing1,
        oauth: {
          access_token: 'sk-ant-oat01-ALPHA',
          refresh_token: 'sk-ant-ort01-ALPHA',
          expires_at: Math.floor(Date.now() / 1000) + 3600,
          email: 'alpha.user@company.io',
          account_uuid: 'acct-alpha-1111',
          org_uuid: 'org-alpha-1111',
        },
        skipOfficialCc: true,
      })
      assert.equal(r1.ok, true, JSON.stringify(r1.error))
      assert.equal(restartCalls.length, 0)

      saved1 = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
      assert.ok(['darwin', 'win32', 'linux'].includes(saved1.machine_profile.os_family))
      assert.match(saved1.machine_profile.device_id, /^[0-9a-f]{64}$/)
      assert.equal(saved1.fingerprint.username, 'kincli')

      const credRaw1 = fs.readFileSync(path.join(homeDir, '.claude', 'credentials.json'), 'utf8')
      assert.doesNotMatch(credRaw1, /alpha\.user@company\.io/i)
      const cred1 = JSON.parse(credRaw1)
      assert.equal(cred1.machineProfile.device_id, saved1.machine_profile.device_id)
      assert.equal(cred1.machineProfile.stainless_os, saved1.machine_profile.stainless_os)
      assert.equal(cred1.machineProfile.tool_id_seed, undefined)
      assert.equal(cred1.machineProfile.session_id_seed, undefined)

      for (const rel of ['.claude.json', path.join('.claude', '.claude.json')]) {
        const cj = JSON.parse(fs.readFileSync(path.join(homeDir, rel), 'utf8'))
        assert.equal(cj.hasCompletedOnboarding, true)
        assert.equal(cj.userID, saved1.machine_profile.device_id)
        assert.equal(cj.machineID, saved1.machine_profile.machine_id)
        assert.equal(cj.oauthAccount.accountUuid, 'acct-alpha-1111')
        assert.equal('emailAddress' in cj.oauthAccount, false)
      }

      writeKernelConfig(root, saved1, {
        routing: {},
        publish: false,
        capabilities: ['slot_machine_profile_v1'],
      })
      const kernelCfg1 = JSON.parse(fs.readFileSync(path.join(runDir, 'kernel.json'), 'utf8'))
      assert.equal(kernelCfg1.machine_profile.device_id, saved1.machine_profile.device_id)
      assert.equal(kernelCfg1.telemetry.identity.platform_raw, saved1.machine_profile.os_family)
      if (saved1.machine_profile.os_family !== 'linux') {
        assert.equal(kernelCfg1.telemetry.dmi_dir, undefined)
      }

      // Seed stale session & telemetry artifacts before swapping to `acct-beta`
      for (const staleRel of [
        path.join('run', 'work', '.crag-sessions', 'sess-old.json'),
        path.join('cli-home', '.claude', 'crag-v3-continuations', 'cont-old.json'),
        path.join('run', 'telemetry-upload.log'),
        path.join('cli-home', '.claude', 'telemetry', 'batch-1.json'),
      ]) {
        const target = path.join(slotDir, staleRel)
        fs.mkdirSync(path.dirname(target), { recursive: true })
        fs.writeFileSync(target, 'stale')
      }
      epochBefore = getSlotSessionEpoch({ vmId })

      // 2. Swap slot credential to `acct-beta` -> full wipe + sticky unbind + epoch bump + kernel reset/restart
      const existing2 = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
      existing2.runtime = { ...existing2.runtime, kernel_socket: sock, worker_token_file: tokenFile }
      fs.writeFileSync(vmPath, JSON.stringify(existing2))
      const r2 = await commitImportedOauth({
        vmId,
        vmPath,
        existing: existing2,
        oauth: {
          access_token: 'sk-ant-oat01-BETA',
          refresh_token: 'sk-ant-ort01-BETA',
          expires_at: Math.floor(Date.now() / 1000) + 3600,
          email: 'beta.user@other.org',
          account_uuid: 'acct-beta-2222',
          org_uuid: 'org-beta-2222',
        },
        skipOfficialCc: true,
      })
      assert.equal(r2.ok, true, JSON.stringify(r2.error))
    } finally {
      await new Promise((resolve) => srv.close(resolve))
      if (prevMock === undefined) delete process.env.KIN_CRS_MOCK
      else process.env.KIN_CRS_MOCK = prevMock
    }

    const saved2 = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
    assert.notEqual(saved2.machine_profile.device_id, saved1.machine_profile.device_id)
    assert.equal(fs.existsSync(path.join(slotDir, 'run', 'work', '.crag-sessions')), false)
    assert.equal(fs.existsSync(path.join(slotDir, 'cli-home', '.claude', 'crag-v3-continuations')), false)
    assert.equal(fs.existsSync(path.join(slotDir, 'run', 'telemetry-upload.log')), false)
    assert.equal(fs.existsSync(path.join(slotDir, 'cli-home', '.claude', 'telemetry')), false)
    assert.equal(schedulerDeletes.length, 1)
    assert.equal(saved2.slot_epoch, 1, 'account swap must persist incremented slot_epoch on vm.json (M8)')
    assert.ok(getSlotSessionEpoch({ vmId, persistedVmEpoch: saved2.slot_epoch }) > epochBefore)
    assert.equal(resetCalls.length, 1)
    assert.equal(restartCalls.length, 1)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('writeKernelConfig omits dmi_dir when machine_profile is active and uses merged target telemetry', async () => {
  const { deriveSlotMachineProfile } = await import('../../src/lib/identity/slot-machine-profile.mjs')
  const { writeKernelConfig } = await import('../../src/lib/transport/rust-kernel-supervisor.mjs')

  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-kernel-mp-dmi-'))
  try {
    const vmId = 'vm-mp-linux-1'
    const slotDir = path.join(root, 'vms', vmId)
    fs.mkdirSync(path.join(slotDir, 'cli-home', '.claude'), { recursive: true })
    fs.mkdirSync(path.join(slotDir, 'run'), { recursive: true })
    const vmPath = path.join(root, 'vms', `${vmId}.json`)
    // Disk record lacks machine_profile and has stale telemetry disabled; merged target carries Linux machine_profile
    fs.writeFileSync(
      vmPath,
      JSON.stringify({
        id: vmId,
        kernel: 'ubuntu-24.04',
        dataplane: 'crag',
        crag_kernel_version: 'v2',
        runtime: { type: 'docker' },
        seed_policy: { telemetry_disabled: true },
      }),
    )
    const linuxProfile = deriveSlotMachineProfile({
      accountUuid: 'acct-linux-dmi-1',
      email: 'linux@example.com',
      osFamily: 'linux',
    })
    const targetVm = {
      id: vmId,
      kernel: 'ubuntu-24.04',
      dataplane: 'crag',
      crag_kernel_version: 'v2',
      runtime: { type: 'docker' },
      timezone: 'America/Los_Angeles',
      locale: 'en_US.UTF-8',
      proxy: { id: 'px-merged-1' },
      seed_policy: { telemetry_disabled: false },
      machine_profile: linuxProfile,
    }
    const res = writeKernelConfig(root, targetVm, {
      token: 'tok-dmi-test',
      routing: { inference: { dataplane: 'crag', crag_kernel_version: 'v2' } },
      publish: false,
      capabilities: ['slot_machine_profile_v1'],
    })
    const cfg = JSON.parse(fs.readFileSync(res.configPath, 'utf8'))
    assert.equal(cfg.machine_profile.os_family, 'linux')
    assert.equal(cfg.telemetry?.enabled, true)
    assert.equal(
      cfg.telemetry?.proxy_id,
      'px-merged-1',
      'buildNativeTelemetry must read merged target, not stale disk record',
    )
    assert.equal(
      cfg.telemetry?.dmi_dir,
      undefined,
      'dmi_dir must be omitted even on Linux when machine_profile is active so kin-computer DMI cannot contradict it',
    )
    assert.equal(cfg.telemetry?.identity?.device_id, linuxProfile.device_id)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('panel-routes reset-fingerprint preserves physical guest_machine_id and credential/clear strips machine_profile from kernel.json', async () => {
  const { Readable } = await import('node:stream')
  const { createPanelHandler } = await import('../../src/lib/admin/panel-routes.mjs')
  const { deriveSlotMachineProfile, toPublicSlotMachineProfile } = await import(
    '../../src/lib/identity/slot-machine-profile.mjs'
  )
  const { writeKernelConfig } = await import('../../src/lib/transport/rust-kernel-supervisor.mjs')

  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-fp-clear-'))
  const prevMock = process.env.KIN_CRS_MOCK
  process.env.KIN_CRS_MOCK = '1'
  try {
    const vmId = 'vm-kvm-fp-clear'
    const slotDir = path.join(root, 'vms', vmId)
    const homeDir = path.join(slotDir, 'cli-home')
    const fpDir = path.join(slotDir, 'kvm', 'fingerprint')
    fs.mkdirSync(path.join(homeDir, '.claude'), { recursive: true })
    fs.mkdirSync(path.join(homeDir, '.kin', 'crag-v2'), { recursive: true })
    fs.writeFileSync(
      path.join(homeDir, '.kin', 'crag-v2', 'manifest.json'),
      JSON.stringify({
        software_version: '5.0.2',
        officialClaude: { path: 'claude-code-2.1.321/claude', version: '2.1.321' },
        capabilities: ['slot_machine_profile_v1'],
      }),
    )
    fs.mkdirSync(path.join(slotDir, 'run'), { recursive: true })
    fs.mkdirSync(fpDir, { recursive: true })
    const physicalMid = 'aabbccdd11223344556677889900eeff'
    fs.writeFileSync(
      path.join(fpDir, 'identity.json'),
      JSON.stringify({
        hostname: 'kvm-phys-box',
        machine_id: physicalMid,
        uuid: '12345678-1234-4123-8123-123456789abc',
      }),
    )
    fs.writeFileSync(path.join(fpDir, 'qemu-smbios.args'), '-uuid 12345678-1234-4123-8123-123456789abc\n')
    fs.writeFileSync(path.join(slotDir, 'machine-id'), `${physicalMid}\n`)

    const initialProfile = deriveSlotMachineProfile({
      accountUuid: 'acct-panel-fp-1',
      email: 'fp@example.com',
      osFamily: 'darwin',
    })
    const vmPath = path.join(root, 'vms', `${vmId}.json`)
    const vm = {
      id: vmId,
      name: vmId,
      kernel: 'ubuntu-24.04',
      dataplane: 'crag',
      crag_kernel_version: 'v2',
      runtime: { type: 'kvm' },
      timezone: 'America/New_York',
      locale: 'en_US.UTF-8',
      claude: { account_uuid: 'acct-panel-fp-1', email: 'fp@example.com', has_access: true },
      machine_profile: initialProfile,
      fingerprint: {
        hostname: initialProfile.hostname,
        device_id: initialProfile.device_id,
        machine_id: initialProfile.machine_id,
        guest_machine_id: physicalMid,
      },
    }
    fs.writeFileSync(vmPath, JSON.stringify(vm, null, 2))
    writeWorkerCredentialFile(homeDir, {
      access_token: 'tok-fp-1',
      refresh_token: 'ref-fp-1',
      expires_at: Date.now() + 3600_000,
      account_uuid: 'acct-panel-fp-1',
      machineProfile: toPublicSlotMachineProfile(initialProfile),
    })
    writeKernelConfig(root, vm, {
      token: 'tok-k-fp',
      routing: { inference: { dataplane: 'crag', crag_kernel_version: 'v2' } },
      publish: false,
    })

    const responses = []
    const handlePanel = createPanelHandler({
      cfg: { paths: { project: root, data: root } },
      routingConfig: { inference: { dataplane: 'crag', crag_kernel_version: 'v2' } },
      readBody: async () => ({}),
      requireAuth(req) {
        req.panelUser = 'admin'
        req.panelRole = 'admin'
        return true
      },
      json(_res, status, body) {
        responses.push({ status, body })
        return { status, body }
      },
    })

    const reqReset = Readable.from([])
    reqReset.method = 'POST'
    await handlePanel(reqReset, {}, new URL(`http://localhost/api/panel/vms/${vmId}/reset-fingerprint`))
    assert.equal(responses[0].status, 200)
    const afterReset = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
    assert.equal(
      afterReset.fingerprint.guest_machine_id,
      physicalMid,
      'reset-fingerprint must keep physical guest_machine_id',
    )
    assert.equal(fs.readFileSync(path.join(slotDir, 'machine-id'), 'utf8').trim(), physicalMid)
    // KVM keeps its physical identity and must not inherit a synthetic slot profile.
    assert.equal(afterReset.machine_profile, undefined)
    assert.equal(afterReset.machine_profile_opt_in, undefined)
    const kernelPath = path.join(slotDir, 'run', 'kernel.json')
    const kernelAfterReset = JSON.parse(fs.readFileSync(kernelPath, 'utf8'))
    assert.equal(kernelAfterReset.machine_profile, undefined)
    // Seed a stale profile so credential/clear still has to remove it independently.
    fs.writeFileSync(kernelPath, JSON.stringify({ ...kernelAfterReset, machine_profile: initialProfile }))

    const reqClear = Readable.from([])
    reqClear.method = 'POST'
    await handlePanel(reqClear, {}, new URL(`http://localhost/api/panel/vms/${vmId}/credential/clear`))
    assert.equal(responses[1].status, 200)
    const afterClear = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
    assert.equal(afterClear.machine_profile, undefined)
    const kernelAfterClear = JSON.parse(fs.readFileSync(path.join(slotDir, 'run', 'kernel.json'), 'utf8'))
    assert.equal(
      kernelAfterClear.machine_profile,
      undefined,
      'credential/clear must remove stale machine_profile from kernel.json',
    )
    assert.equal(fs.existsSync(path.join(homeDir, '.claude', 'credentials.json')), false)
  } finally {
    if (prevMock === undefined) delete process.env.KIN_CRS_MOCK
    else process.env.KIN_CRS_MOCK = prevMock
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('writeWorkerCredentialFile honors options.vm.machine_profile without on-disk vm.json and obeys explicit precedence', async () => {
  const { deriveSlotMachineProfile } = await import('../../src/lib/identity/slot-machine-profile.mjs')
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cred-vm-mp-'))
  try {
    const homeDir = path.join(root, 'isolated-slot', 'cli-home')
    fs.mkdirSync(path.join(homeDir, '.claude'), { recursive: true })
    const winProfile = deriveSlotMachineProfile({
      accountUuid: 'acct-edge-vm-mp-1',
      email: 'edge@example.com',
      osFamily: 'win32',
    })
    const macProfile = deriveSlotMachineProfile({
      accountUuid: 'acct-edge-vm-mp-1',
      email: 'edge@example.com',
      osFamily: 'darwin',
    })
    const cred = {
      access_token: 'sk-ant-oat01-VMMP',
      refresh_token: 'sk-ant-ort01-VMMP',
      expires_at: Math.floor(Date.now() / 1000) + 3600,
      account_uuid: 'acct-edge-vm-mp-1',
      org_uuid: 'org-edge-vm-mp-1',
      email: 'edge@example.com',
    }

    // Without vm.json on disk, options.vm.machine_profile must win over re-derivation
    writeWorkerCredentialFile(homeDir, cred, { vm: { id: 'vm-no-disk', machine_profile: winProfile } })
    const writtenFromVm = JSON.parse(fs.readFileSync(path.join(homeDir, '.claude', 'credentials.json'), 'utf8'))
    assert.equal(writtenFromVm.machineProfile.os_family, 'win32')
    assert.equal(writtenFromVm.machineProfile.stainless_os, 'Windows')
    assert.equal(writtenFromVm.machineProfile.device_id, winProfile.device_id)

    // Explicit options.machineProfile still takes precedence over options.vm.machine_profile
    writeWorkerCredentialFile(homeDir, cred, {
      machineProfile: macProfile,
      vm: { id: 'vm-no-disk', machine_profile: winProfile },
    })
    const writtenExplicit = JSON.parse(fs.readFileSync(path.join(homeDir, '.claude', 'credentials.json'), 'utf8'))
    assert.equal(writtenExplicit.machineProfile.os_family, 'darwin')
    assert.equal(writtenExplicit.machineProfile.stainless_os, 'MacOS')
    assert.equal(writtenExplicit.machineProfile.device_id, macProfile.device_id)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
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

    // Availability respects the local park; Rust gates soft quotas from utilization, not a hard cooldown.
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
    assert.equal(tel.schedulable, true)
    assert.equal(tel.temp_unschedulable_until_ms, 0)
    assert.equal(tel.temp_unschedulable_reason, null)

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

test('P1-1 + P1-2 + P2-2: credential/clear preserves 3-OS opt-in (no legacy downgrade/device_id inheritance), M6 gates reset-fingerprint/seed-settings/vm-package, and fromNativeLogin without manifest keeps machineProfile', async () => {
  await import('../fixtures/kin-computer-test-env.mjs')
  const { Readable } = await import('node:stream')
  const { createPanelHandler } = await import('../../src/lib/admin/panel-routes.mjs')
  const { deriveSlotMachineProfile, projectProfileToVmFingerprint, toPublicSlotMachineProfile } = await import(
    '../../src/lib/identity/slot-machine-profile.mjs'
  )
  const { buildVmPackage, commitVmPackage, parseVmPackage } = await import('../../src/lib/vm/vm-package.mjs')

  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-review-p1-p2-'))
  const prevMock = process.env.KIN_CRS_MOCK
  process.env.KIN_CRS_MOCK = '1'
  try {
    // 1. P1-1: 3-OS slot WITHOUT machine_profile_opt_in -> credential/clear -> re-import Account B -> fresh device_id (no inheritance!)
    const vmId = 'vm-p1-clear-rebind'
    const slotDir = path.join(root, 'vms', vmId)
    const homeDir = path.join(slotDir, 'cli-home')
    fs.mkdirSync(path.join(homeDir, '.claude'), { recursive: true })
    fs.mkdirSync(path.join(homeDir, '.kin', 'crag-v2'), { recursive: true })
    fs.mkdirSync(path.join(slotDir, 'run'), { recursive: true })
    fs.writeFileSync(
      path.join(homeDir, '.kin', 'crag-v2', 'manifest.json'),
      JSON.stringify({
        software_version: '5.0.2',
        officialClaude: { path: 'claude-code-2.1.321/claude', version: '2.1.321' },
        capabilities: ['slot_machine_profile_v1'],
      }),
    )
    const profileA = deriveSlotMachineProfile({
      accountUuid: 'acct-p1-alpha',
      email: 'alpha@example.com',
      osFamily: 'darwin',
    })
    const physicalMid = '11223344556677889900aabbccddeeff'
    const vmPath = path.join(root, 'vms', `${vmId}.json`)
    fs.writeFileSync(
      vmPath,
      JSON.stringify({
        id: vmId,
        name: vmId,
        kernel: 'ubuntu-24.04',
        dataplane: 'crag',
        crag_kernel_version: 'v2',
        runtime: { type: 'docker' },
        timezone: profileA.timezone,
        locale: profileA.locale,
        claude: { account_uuid: 'acct-p1-alpha', email: 'alpha@example.com', has_access: true },
        machine_profile: profileA,
        // Intentionally NO machine_profile_opt_in: true before credential/clear
        fingerprint: projectProfileToVmFingerprint(profileA, { guest_machine_id: physicalMid }),
      }),
    )

    const responses = []
    let nextBody = {}
    const handlePanel = createPanelHandler({
      cfg: { paths: { project: root, data: root } },
      routingConfig: { inference: { dataplane: 'crag', crag_kernel_version: 'v2' } },
      readBody: async () => nextBody,
      requireAuth(req) {
        req.panelUser = 'admin'
        req.panelRole = 'admin'
        return true
      },
      json(_res, status, body) {
        responses.push({ status, body })
        return { status, body }
      },
    })

    const reqClear = Readable.from([])
    reqClear.method = 'POST'
    await handlePanel(reqClear, {}, new URL(`http://localhost/api/panel/vms/${vmId}/credential/clear`))
    assert.equal(responses[0].status, 200)
    const afterClear = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
    assert.equal(afterClear.machine_profile, undefined)
    assert.equal(afterClear.machine_profile_opt_in, true, 'credential/clear must preserve 3-OS opt-in')
    assert.equal(afterClear.fingerprint.device_id, undefined, 'credential/clear must scrub old account device_id')
    assert.equal(afterClear.fingerprint.os_family, undefined, 'credential/clear must scrub old account os_family')
    assert.equal(afterClear.fingerprint.guest_machine_id, physicalMid, 'physical guest_machine_id must survive clear')

    const { commitImportedOauth } = createImportCommit({
      cfg: { paths: { project: root } },
      accountQuota: { rebindToVm() {}, clearGrantRevokeLeftover() {} },
      importWorkerCredential: async (exec, cred) => {
        writeWorkerCredentialFile(exec.homeDir, cred, { includeMachineProfile: Boolean(cred.machineProfile) })
        return { ok: true, status: 200 }
      },
    })
    const rebindRes = await commitImportedOauth({
      vmId,
      vmPath,
      existing: afterClear,
      oauth: {
        access_token: 'sk-ant-oat01-BETA-P1',
        refresh_token: 'sk-ant-ort01-BETA-P1',
        expires_at: Math.floor(Date.now() / 1000) + 3600,
        email: 'beta@example.org',
        account_uuid: 'acct-p1-beta',
        org_uuid: 'org-p1-beta',
      },
      skipOfficialCc: true,
    })
    assert.equal(rebindRes.ok, true)
    const afterRebind = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
    assert.ok(afterRebind.machine_profile, 're-importing Account B must derive a new 3-OS machine_profile')
    assert.notEqual(
      afterRebind.machine_profile.device_id,
      profileA.device_id,
      'Account B must never inherit Account A device_id after credential/clear',
    )
    assert.equal(afterRebind.fingerprint.device_id, afterRebind.machine_profile.device_id)

    // 2. P1-2: crag-v2 <= 5.0.0 M6 gating across reset-fingerprint, PUT /seed-settings, and vm-package
    const oldId = 'vm-p1-2-old-crag'
    const oldSlotDir = path.join(root, 'vms', oldId)
    const oldHomeDir = path.join(oldSlotDir, 'cli-home')
    fs.mkdirSync(path.join(oldHomeDir, '.claude'), { recursive: true })
    fs.mkdirSync(path.join(oldHomeDir, '.kin', 'crag-v2'), { recursive: true })
    fs.mkdirSync(path.join(oldSlotDir, 'run'), { recursive: true })
    fs.writeFileSync(
      path.join(oldHomeDir, '.kin', 'crag-v2', 'manifest.json'),
      JSON.stringify({
        software_version: '5.0.0',
        officialClaude: { path: 'claude-code-2.1.321/claude', version: '2.1.321' },
        capabilities: ['headless_claude_bridge_v1'],
      }),
    )
    const oldVmPath = path.join(root, 'vms', `${oldId}.json`)
    fs.writeFileSync(
      oldVmPath,
      JSON.stringify({
        id: oldId,
        name: oldId,
        kernel: 'ubuntu-24.04',
        dataplane: 'crag',
        crag_kernel_version: 'v2',
        runtime: { type: 'docker' },
        timezone: profileA.timezone,
        locale: profileA.locale,
        claude: { account_uuid: 'acct-p1-alpha', email: 'alpha@example.com', has_access: true },
        machine_profile: profileA,
        fingerprint: projectProfileToVmFingerprint(profileA),
      }),
    )
    writeWorkerCredentialFile(
      oldHomeDir,
      {
        access_token: 'sk-ant-oat01-OLD',
        refresh_token: 'sk-ant-ort01-OLD',
        expires_at: Date.now() + 3600_000,
        account_uuid: 'acct-p1-alpha',
      },
      { includeMachineProfile: false },
    )
    fs.writeFileSync(path.join(oldSlotDir, 'run', 'kernel.json'), JSON.stringify({ timezone: profileA.timezone }))

    const reqOldReset = Readable.from([])
    reqOldReset.method = 'POST'
    await handlePanel(reqOldReset, {}, new URL(`http://localhost/api/panel/vms/${oldId}/reset-fingerprint`))
    assert.equal(responses[1].status, 200)
    const oldAfterReset = JSON.parse(fs.readFileSync(oldVmPath, 'utf8'))
    assert.equal(oldAfterReset.machine_profile_opt_in, true, 'reset-fingerprint must stamp machine_profile_opt_in=true')
    const oldCredAfterReset = JSON.parse(fs.readFileSync(path.join(oldHomeDir, '.claude', 'credentials.json'), 'utf8'))
    assert.equal(oldCredAfterReset.machineProfile, undefined, 'reset-fingerprint must respect M6 on crag-v2 <= 5.0.0')

    nextBody = { timezone: 'Europe/Berlin' }
    const reqSeed = Readable.from([])
    reqSeed.method = 'PUT'
    await handlePanel(reqSeed, {}, new URL(`http://localhost/api/panel/vms/${oldId}/seed-settings`))
    assert.equal(responses[2].status, 200)
    const oldCredAfterSeed = JSON.parse(fs.readFileSync(path.join(oldHomeDir, '.claude', 'credentials.json'), 'utf8'))
    const oldKernelAfterSeed = JSON.parse(fs.readFileSync(path.join(oldSlotDir, 'run', 'kernel.json'), 'utf8'))
    assert.equal(oldCredAfterSeed.machineProfile, undefined, 'PUT /seed-settings must respect M6 on crag-v2 <= 5.0.0')
    assert.equal(oldKernelAfterSeed.machine_profile, undefined, 'kernel.json must stay aligned without machine_profile')

    // vm-package import: sets machine_profile_opt_in=true and respects M6 (no 5.0.2 manifest -> no credentials.machineProfile)
    const pkgDoc = buildVmPackage({
      vm: {
        id: 'vm-pkg-src',
        name: 'pkg-slot',
        platform: 'anthropic',
        family: 'claude',
        kernel: 'ubuntu-24.04',
        dataplane: 'crag',
        crag_kernel_version: 'v2',
        timezone: 'America/New_York',
        locale: 'en_US.UTF-8',
        claude: { auth_scheme: 'authorization_bearer', mode: 'oauth' },
      },
      claudeCred: {
        access_token: 'sk-ant-oat01-PKG',
        refresh_token: 'sk-ant-ort01-PKG',
        expires_at: Math.floor(Date.now() / 1000) + 3600,
        account_uuid: 'acct-pkg-1',
        email: 'pkg@example.com',
      },
    })
    const pkgOut = await commitVmPackage({
      projectRoot: root,
      parsed: parseVmPackage(pkgDoc),
      mode: 'create',
      proxyPool: {},
    })
    assert.equal(pkgOut.ok, true, JSON.stringify(pkgOut))
    const pkgVm = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${pkgOut.vm.id}.json`), 'utf8'))
    assert.equal(pkgVm.machine_profile_opt_in, true, 'vm-package import must stamp machine_profile_opt_in=true')
    const pkgCred = JSON.parse(
      fs.readFileSync(path.join(root, 'vms', pkgOut.vm.id, 'cli-home', '.claude', 'credentials.json'), 'utf8'),
    )
    assert.equal(pkgCred.machineProfile, undefined, 'vm-package without >=5.0.2 manifest must gate credentials.json')

    // 3. P2-2: fromNativeLogin=true without manifest.json keeps machineProfile (while explicit 5.0.0 manifest still strips)
    const nativeId = 'vm-p2-2-native'
    const nativeSlotDir = path.join(root, 'vms', nativeId)
    fs.mkdirSync(path.join(nativeSlotDir, 'cli-home', '.claude'), { recursive: true })
    const nativeVmPath = path.join(root, 'vms', `${nativeId}.json`)
    const nativeExisting = {
      id: nativeId,
      kernel: 'ubuntu-24.04',
      dataplane: 'crag',
      crag_kernel_version: 'v2',
      runtime: { type: 'docker' },
      machine_profile_opt_in: true,
      claude: {},
    }
    fs.writeFileSync(nativeVmPath, JSON.stringify(nativeExisting))
    let capturedNativeCred = null
    const { commitImportedOauth: commitNative } = createImportCommit({
      cfg: { paths: { project: root } },
      accountQuota: { rebindToVm() {}, clearGrantRevokeLeftover() {} },
      importWorkerCredential: async (exec, cred) => {
        capturedNativeCred = cred
        writeWorkerCredentialFile(exec.homeDir, cred, { includeMachineProfile: Boolean(cred.machineProfile) })
        return { ok: true, status: 200 }
      },
    })
    const nativeRes = await commitNative({
      vmId: nativeId,
      vmPath: nativeVmPath,
      existing: nativeExisting,
      oauth: {
        access_token: 'sk-ant-oat01-NAT',
        refresh_token: 'sk-ant-ort01-NAT',
        expires_at: Math.floor(Date.now() / 1000) + 3600,
        account_uuid: 'acct-native-1',
        email: 'native@example.com',
      },
      skipOfficialCc: true,
      fromNativeLogin: true,
    })
    assert.equal(nativeRes.ok, true)
    assert.ok(
      capturedNativeCred?.machineProfile?.device_id,
      'fromNativeLogin without manifest.json must not silently strip machineProfile',
    )

    // With explicit 5.0.0 manifest present, fromNativeLogin still enforces M6 and strips machineProfile
    fs.mkdirSync(path.join(nativeSlotDir, 'cli-home', '.kin', 'crag-v2'), { recursive: true })
    fs.writeFileSync(
      path.join(nativeSlotDir, 'cli-home', '.kin', 'crag-v2', 'manifest.json'),
      JSON.stringify({
        software_version: '5.0.0',
        officialClaude: { path: 'claude-code-2.1.321/claude', version: '2.1.321' },
        capabilities: ['headless_claude_bridge_v1'],
      }),
    )
    capturedNativeCred = null
    const nativeOldRes = await commitNative({
      vmId: nativeId,
      vmPath: nativeVmPath,
      existing: JSON.parse(fs.readFileSync(nativeVmPath, 'utf8')),
      oauth: {
        access_token: 'sk-ant-oat01-NAT2',
        refresh_token: 'sk-ant-ort01-NAT2',
        expires_at: Math.floor(Date.now() / 1000) + 3600,
        account_uuid: 'acct-native-1',
        email: 'native@example.com',
      },
      skipOfficialCc: true,
      fromNativeLogin: true,
    })
    assert.equal(nativeOldRes.ok, true)
    assert.equal(
      capturedNativeCred?.machineProfile,
      undefined,
      'fromNativeLogin with explicit 5.0.0 manifest must still strip machineProfile',
    )

    // 4. Non-Mock P2-2 + real importWorkerCredential downgrade P1-2:
    // (a) Unset KIN_CRS_MOCK + unreachable socket + no manifest.json -> rustKernelHealth returns { ok: false, status: 0 }
    //     (truthy object!), and fromNativeLogin must STILL preserve machineProfile via !rustKernelProcessUp(liveKernelHealth).
    // (b) Downgrade to explicit 5.0.0 manifest while credentials.json ALREADY has machineProfile -> real importWorkerCredential
    //     must pass includeMachineProfile=false and NOT inherit stale prevDoc.machineProfile back into credentials.json.
    delete process.env.KIN_CRS_MOCK
    const realId = 'vm-real-import-downgrade'
    const realSlotDir = path.join(root, 'vms', realId)
    const realHomeDir = path.join(realSlotDir, 'cli-home')
    const realRunDir = path.join(realSlotDir, 'run')
    fs.mkdirSync(path.join(realHomeDir, '.claude'), { recursive: true })
    fs.mkdirSync(realRunDir, { recursive: true })
    const realVmPath = path.join(root, 'vms', `${realId}.json`)
    const realExisting = {
      id: realId,
      kernel: 'ubuntu-24.04',
      dataplane: 'crag',
      crag_kernel_version: 'v2',
      runtime: { type: 'docker', worker_run_dir: realRunDir },
      machine_profile_opt_in: true,
      claude: {},
    }
    fs.writeFileSync(realVmPath, JSON.stringify(realExisting))
    const { commitImportedOauth: commitReal } = createImportCommit({
      cfg: { paths: { project: root } },
      accountQuota: { rebindToVm() {}, clearGrantRevokeLeftover() {} },
      // Deliberately omit importWorkerCredential to exercise the real go-worker-client importWorkerCredential!
    })
    const realNativeNoManifest = await commitReal({
      vmId: realId,
      vmPath: realVmPath,
      existing: realExisting,
      oauth: {
        access_token: 'sk-ant-oat01-REAL-1',
        refresh_token: 'sk-ant-ort01-REAL-1',
        expires_at: Math.floor(Date.now() / 1000) + 3600,
        account_uuid: 'acct-real-1',
        email: 'real@example.com',
      },
      skipOfficialCc: true,
      fromNativeLogin: true,
    })
    assert.equal(realNativeNoManifest.ok, true)
    const realCredBeforeDowngrade = JSON.parse(
      fs.readFileSync(path.join(realHomeDir, '.claude', 'credentials.json'), 'utf8'),
    )
    assert.ok(
      realCredBeforeDowngrade.machineProfile?.device_id,
      'non-mock fromNativeLogin with unreachable socket and no manifest must keep machineProfile in credentials.json',
    )

    // Now downgrade the slot to crag-v2 5.0.0 while credentials.json still holds the old machineProfile
    fs.mkdirSync(path.join(realHomeDir, '.kin', 'crag-v2'), { recursive: true })
    fs.writeFileSync(
      path.join(realHomeDir, '.kin', 'crag-v2', 'manifest.json'),
      JSON.stringify({
        software_version: '5.0.0',
        officialClaude: { path: 'claude-code-2.1.321/claude', version: '2.1.321' },
        capabilities: ['headless_claude_bridge_v1'],
      }),
    )
    const realDowngradeRes = await commitReal({
      vmId: realId,
      vmPath: realVmPath,
      existing: JSON.parse(fs.readFileSync(realVmPath, 'utf8')),
      oauth: {
        access_token: 'sk-ant-oat01-REAL-2',
        refresh_token: 'sk-ant-ort01-REAL-2',
        expires_at: Math.floor(Date.now() / 1000) + 7200,
        account_uuid: 'acct-real-1',
        email: 'real@example.com',
      },
      skipOfficialCc: true,
      fromNativeLogin: true,
    })
    assert.equal(realDowngradeRes.ok, true)
    const realCredAfterDowngrade = JSON.parse(
      fs.readFileSync(path.join(realHomeDir, '.claude', 'credentials.json'), 'utf8'),
    )
    assert.equal(
      realCredAfterDowngrade.machineProfile,
      undefined,
      'real importWorkerCredential after downgrade to crag-v2 <= 5.0.0 must not inherit stale prevDoc.machineProfile',
    )
  } finally {
    if (prevMock === undefined) delete process.env.KIN_CRS_MOCK
    else process.env.KIN_CRS_MOCK = prevMock
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('slotHost resetSessionState preserves credentials and .claude.json while wipeSlotCredentials clears them', async () => {
  const { slotHost } = await import('../../src/lib/vm/slot-host.mjs')
  const { syncSlotClaudeProfileJson } = await import('../../src/lib/oauth/oauth-credentials.mjs')
  const { deriveSlotMachineProfile } = await import('../../src/lib/identity/slot-machine-profile.mjs')

  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-slot-reset-split-'))
  try {
    const home = path.join(dir, 'cli-home')
    const claudeDir = path.join(home, '.claude')
    const cragSessionsDir = path.join(dir, 'run', 'work', '.crag-sessions', 'sessions', 's1')
    fs.mkdirSync(path.join(claudeDir, 'crag-v3-continuations'), { recursive: true })
    fs.mkdirSync(path.join(claudeDir, 'telemetry'), { recursive: true })
    fs.mkdirSync(cragSessionsDir, { recursive: true })
    fs.writeFileSync(
      path.join(claudeDir, 'credentials.json'),
      JSON.stringify({ claudeAiOauth: { accessToken: 'tok-keep' } }),
    )
    fs.writeFileSync(
      panelWorkerCredentialPath(home),
      JSON.stringify({ claudeAiOauth: { accessToken: 'tok-keep', refreshToken: 'refresh-keep' } }),
    )
    fs.writeFileSync(path.join(claudeDir, 'crag-v3-continuations', 'c1.json'), '{"old":true}\n')
    fs.writeFileSync(path.join(claudeDir, 'telemetry', 't1.json'), '{"old":true}\n')
    fs.writeFileSync(path.join(cragSessionsDir, 'state.json'), '{}')

    const profile = deriveSlotMachineProfile({
      accountUuid: 'acct-reset-split',
      email: 'split@example.com',
      osFamily: 'linux',
      pepper: 'test-pepper-split',
    })
    const vm = {
      id: 'vm-reset-split',
      runtime: { type: 'docker' },
      machine_profile: profile,
      claude: { account_uuid: 'acct-reset-split' },
    }
    syncSlotClaudeProfileJson(home, vm, { profile })
    assert.equal(fs.existsSync(path.join(home, '.claude.json')), true)

    const host = slotHost(vm)
    await host.resetSessionState(vm, dir)
    assert.equal(
      fs.existsSync(path.join(claudeDir, 'credentials.json')),
      true,
      'resetSessionState must keep credentials.json',
    )
    assert.equal(fs.existsSync(path.join(home, '.claude.json')), true, 'resetSessionState must keep .claude.json')
    assert.equal(fs.existsSync(panelWorkerCredentialPath(home)), true, 'resetSessionState must keep panel credentials')
    assert.equal(
      fs.existsSync(path.join(claudeDir, 'crag-v3-continuations')),
      false,
      'resetSessionState must clear continuations',
    )
    assert.equal(fs.existsSync(path.join(claudeDir, 'telemetry')), false, 'resetSessionState must clear telemetry')
    assert.equal(
      fs.existsSync(path.join(dir, 'run', 'work', '.crag-sessions')),
      false,
      'resetSessionState must clear .crag-sessions',
    )

    await host.wipeSlotCredentials(vm, dir)
    assert.equal(
      fs.existsSync(path.join(claudeDir, 'credentials.json')),
      false,
      'wipeSlotCredentials must remove credentials.json',
    )
    assert.equal(fs.existsSync(path.join(home, '.claude.json')), false, 'wipeSlotCredentials must remove .claude.json')
    assert.equal(
      fs.existsSync(panelWorkerCredentialPath(home)),
      false,
      'wipeSlotCredentials must remove panel credentials',
    )
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('P0-2: withCredentialRefreshLock singleflight coalesces concurrent callers, isolates AbortSignal, negative-caches failures, and preserves Redis distributed lock + fail-closed', async () => {
  const { clearCredentialRefreshNegativeCache, withCredentialRefreshLock } = await import(
    '../../src/lib/oauth/oauth-credentials.mjs'
  )
  const key = `p02-sf-${Date.now()}-${Math.random()}`
  clearCredentialRefreshNegativeCache(key)

  // 1. Five concurrent callers execute fn() ONCE and share the exact same result.
  let runs = 0
  const results = await Promise.all(
    Array.from({ length: 5 }, () =>
      withCredentialRefreshLock(
        key,
        async () => {
          runs += 1
          await new Promise((r) => setTimeout(r, 40))
          return { ok: true, token: 'rotated-1' }
        },
        { singleflight: true },
      ),
    ),
  )
  assert.equal(runs, 1, 'singleflight must coalesce 5 concurrent callers into 1 execution')
  for (const r of results) assert.deepEqual(r, { ok: true, token: 'rotated-1' })

  // 2. AbortSignal cancels only the aborted caller immediately (real clock) while sibling completes cleanly.
  const abortKey = `${key}-abort`
  let abortRuns = 0
  const ac1 = new AbortController()
  const p1 = withCredentialRefreshLock(
    abortKey,
    async () => {
      abortRuns += 1
      await new Promise((r) => setTimeout(r, 140))
      return { ok: true, token: 'rotated-2' }
    },
    { singleflight: true, signal: ac1.signal },
  )
  const p2 = withCredentialRefreshLock(
    abortKey,
    async () => {
      abortRuns += 1
      return { ok: true, token: 'unexpected-second-run' }
    },
    { singleflight: true },
  )
  const t0 = Date.now()
  setTimeout(() => ac1.abort(), 25)
  await assert.rejects(p1, (err) => err?.name === 'AbortError' || err?.code === 'ABORT_ERR')
  const abortLatency = Date.now() - t0
  assert.ok(
    abortLatency < 110,
    `aborted waiter must reject promptly before background finishes (took ${abortLatency}ms)`,
  )
  const p2Res = await p2
  assert.deepEqual(p2Res, { ok: true, token: 'rotated-2' })
  assert.equal(abortRuns, 1, 'background singleflight runner must complete once without re-running')

  // 3. Failed refresh populates short negative cache; clearing cache allows re-attempt.
  const negKey = `${key}-neg`
  let negRuns = 0
  const firstFail = await withCredentialRefreshLock(
    negKey,
    async () => {
      negRuns += 1
      return { ok: false, error: { code: 'refresh_timeout', message: 'proxy timeout' } }
    },
    { singleflight: true, negativeCacheMs: 5_000 },
  )
  assert.equal(firstFail.ok, false)
  assert.equal(negRuns, 1)

  const cachedFail = await withCredentialRefreshLock(
    negKey,
    async () => {
      negRuns += 1
      return { ok: true }
    },
    { singleflight: true, negativeCacheMs: 5_000 },
  )
  assert.equal(cachedFail.ok, false)
  assert.equal(cachedFail.negative_cached, true)
  assert.equal(negRuns, 1, 'negative cache must prevent immediate OAuth retry storm')

  clearCredentialRefreshNegativeCache(negKey)
  const recovered = await withCredentialRefreshLock(
    negKey,
    async () => {
      negRuns += 1
      return { ok: true, recovered: true }
    },
    { singleflight: true, negativeCacheMs: 5_000 },
  )
  assert.equal(recovered.ok, true)
  assert.equal(negRuns, 2)

  // 4. codex: Redis distributed lock + fail-closed (`oauth_refresh_lock_busy`) stays intact under singleflight.
  const acquiredLocks = []
  const releasedLocks = []
  const busyCache = {
    instanceId: 'inst-busy',
    hasRedis: true,
    async acquireDistributedLock(name) {
      acquiredLocks.push(name)
      return { acquired: false, backend: 'redis' }
    },
    async releaseDistributedLock(name, tok) {
      releasedLocks.push([name, tok])
    },
  }
  let busyRan = false
  await assert.rejects(
    () =>
      withCredentialRefreshLock(
        `codex:${key}`,
        async () => {
          busyRan = true
          return { ok: true }
        },
        { singleflight: true, negativeCacheMs: 0, cacheClient: busyCache },
      ),
    (err) => err?.code === 'oauth_refresh_lock_busy' && err?.retryable === true,
  )
  assert.equal(busyRan, false, 'fail-closed Redis lock must block fn() execution')
  assert.deepEqual(acquiredLocks, [`oauth_refresh:codex:${key}`])

  const okCache = {
    instanceId: 'inst-ok',
    hasRedis: true,
    async acquireDistributedLock(name) {
      acquiredLocks.push(name)
      return { acquired: true, token: 'tok-redis-1', backend: 'redis' }
    },
    async releaseDistributedLock(name, tok) {
      releasedLocks.push([name, tok.token])
    },
  }
  const okRes = await withCredentialRefreshLock(`codex:${key}`, async () => ({ ok: true, via: 'redis-lock' }), {
    singleflight: true,
    cacheClient: okCache,
  })
  assert.deepEqual(okRes, { ok: true, via: 'redis-lock' })
  assert.deepEqual(releasedLocks, [[`oauth_refresh:codex:${key}`, 'tok-redis-1']])
})
