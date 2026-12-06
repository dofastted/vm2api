import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { persistOauthToVm, normalizeOauth } from '../../src/lib/oauth/oauth-credentials.mjs'
import {
  persistVmSubscription,
  persistVmSubscriptionProfile,
  summarizeVm,
  getVm,
} from '../../src/lib/vm/vm-registry.mjs'
import { oauthSubscriptionFromProfile } from '../../src/lib/oauth/oauth-identity.mjs'
import { createActiveUsageQuery } from '../../src/lib/oauth/active-usage-query.mjs'
import { probeVmUsage } from '../../src/lib/oauth/crs-usage-probe.mjs'
import { probeAccount } from '../../src/lib/oauth/usage-probe.mjs'
import { createImportCommit } from '../../src/lib/oauth/import-commit.mjs'
import { collectOfficialCcAccount, writeOfficialCcStatus } from '../../src/lib/oauth/official-cc-bootstrap.mjs'
import { buildVmList, buildVmDetail } from '../../src/lib/admin/panel-api.mjs'

const maxProfile = {
  account: { has_claude_max: true },
  organization: { organization_type: 'claude_max', rate_limit_tier: 'default_claude_max_20x' },
}

function project(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'subscription-plan-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'))
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-01.json'),
    JSON.stringify({
      id: 'vm-01',
      status: 'running',
      claude: { has_access: true, account_tier: 'pro' },
    }),
  )
  return root
}

test('OAuth import, normalization, VM persistence and summary retain authoritative metadata', (t) => {
  const root = project(t)
  const { importedCredentialFromOauth } = createImportCommit({})
  const imported = importedCredentialFromOauth({ access_token: 'access', ...maxProfile }, {})
  assert.equal(imported.subscription_type, 'max')
  assert.equal(normalizeOauth(imported).rate_limit_tier, 'default_claude_max_20x')
  const vm = persistOauthToVm(path.join(root, 'vms', 'vm-01.json'), imported, { operatorImport: true })
  const summary = summarizeVm(vm)
  assert.equal(summary.subscription_type, 'max')
  assert.equal(summary.rate_limit_tier, 'default_claude_max_20x')
  assert.equal(summary.account_tier, 'pro')
})

test('refresh without metadata preserves plan; a new operator import clears stale plan', (t) => {
  const root = project(t)
  persistVmSubscription(root, 'vm-01', maxProfile)
  const file = path.join(root, 'vms', 'vm-01.json')
  const refreshed = persistOauthToVm(file, { access_token: 'refreshed' })
  assert.equal(refreshed.claude.subscription_type, 'max')
  const imported = persistOauthToVm(file, { access_token: 'other' }, { operatorImport: true })
  assert.equal(imported.claude.subscription_type, undefined)
  assert.equal(imported.claude.rate_limit_tier, undefined)
})

test('profile persistence is independent of legacy Fable scheduling tier and failed reads', (t) => {
  const root = project(t)
  persistVmSubscription(root, 'vm-01', maxProfile)
  assert.equal(persistVmSubscription(root, 'vm-01', { fable: { ok: true } }), null)
  assert.equal(getVm(root, 'vm-01').claude.subscription_type, 'max')
  persistVmSubscription(root, 'vm-01', { subscription_type: 'pro' })
  assert.equal(getVm(root, 'vm-01').claude.rate_limit_tier, null)
})

test('late profile result cannot overwrite a replacement account', (t) => {
  const root = project(t)
  assert.equal(persistVmSubscription(root, 'vm-01', maxProfile, { accountUuid: 'previous-account' }), null)
  assert.equal(getVm(root, 'vm-01').claude.subscription_type, undefined)
})

test('official bootstrap status keeps authoritative subscription separate from legacy usage tier', (t) => {
  const root = project(t)
  const status = writeOfficialCcStatus(root, {
    account_tier: 'pro',
    subscription_type: 'max',
    rate_limit_tier: 'default_claude_max_20x',
  })
  assert.equal(status.subscription_type, 'max')
  assert.equal(status.rate_limit_tier, 'default_claude_max_20x')
})

test('usage check reads profile via the same slot even when Fable is denied', async () => {
  const exec = { vmId: 'vm-01' }
  const result = await probeAccount({
    exec,
    probeUsage: async () => ({ ok: true, usage_has_fable: false, fable: { plan_denied: true } }),
    slotOauth: async (actualExec, op) => {
      assert.equal(actualExec, exec)
      assert.equal(op, 'profile')
      return { ok: true, body: maxProfile }
    },
  })
  assert.equal(result.subscription_type, 'max')
  assert.equal(result.rate_limit_tier, 'default_claude_max_20x')
  assert.equal(result.subscription_error, null)
})

test('profile failure does not manufacture a plan or fail a successful usage check', async () => {
  const result = await probeAccount({
    exec: { vmId: 'vm-01' },
    probeUsage: async () => ({ ok: true, usage_has_fable: true }),
    slotOauth: async () => ({ ok: false, status: 403 }),
  })
  assert.equal(result.ok, true)
  assert.equal(result.subscription_type, null)
  assert.equal(result.subscription_error, 'http_403')
})

test('inference-only usage check does not request profile', async () => {
  const result = await probeAccount({
    exec: { vmId: 'vm-01' },
    probeUsage: async () => ({ ok: false, usage_scope_missing: true }),
    slotOauth: async () => assert.fail('profile scope is missing'),
  })
  assert.equal(result.usage_scope_missing, true)
})

test('official bootstrap collects subscription multiplier without model-based inference', async () => {
  const result = await collectOfficialCcAccount(
    { vmId: 'vm-01' },
    {
      slotOauth: async (_exec, op) => ({ ok: true, body: op === 'profile' ? maxProfile : { data: [] } }),
    },
  )
  assert.equal(result.subscription_type, 'max')
  assert.equal(result.rate_limit_tier, 'default_claude_max_20x')
})

test('panel list and detail expose authoritative subscription separately from scheduling tier', async (t) => {
  const root = project(t)
  persistVmSubscription(root, 'vm-01', maxProfile)
  const cfg = { paths: { project: root }, rewrite: { enabled: false } }
  const accountQuota = { config: {}, snapshot: () => ({ accounts: [] }) }
  const listed = await buildVmList({ cfg, accountQuota, routingConfig: {} })
  const detail = await buildVmDetail({ cfg, accountQuota, id: 'vm-01' })
  for (const vm of [listed.data.items[0], detail.data.vm]) {
    assert.equal(vm.subscription_type, 'max')
    assert.equal(vm.rate_limit_tier, 'default_claude_max_20x')
    assert.equal(vm.account_tier, 'pro')
  }
})

const teamProfile = {
  account: { uuid: 'team-account', has_claude_pro: false, has_claude_max: false },
  organization: {
    uuid: 'team-org',
    organization_type: 'claude_team',
    rate_limit_tier: 'default_claude_max_5x',
    seat_tier: 'team_program_premium',
  },
}

test('official usage reads the profile once and preserves Team Premium without a Fable window', async () => {
  let profileCalls = 0
  const result = await probeAccount({
    exec: { vmId: 'vm-01' },
    includeFable: false,
    probeUsage: (opts) =>
      probeVmUsage({
        ...opts,
        usageGet: async () => ({
          ok: true,
          status: 200,
          body: {
            five_hour: { utilization: 13 },
            seven_day: { utilization: 26 },
          },
        }),
      }),
    slotOauth: async (_exec, op) => {
      assert.equal(op, 'profile')
      profileCalls += 1
      return { ok: true, status: 200, body: teamProfile }
    },
  })
  assert.equal(profileCalls, 1)
  assert.equal(result.subscription_type, 'team')
  assert.equal(result.subscription_profile.seat_tier, 'team_program_premium')
  assert.equal(result.seven_day_oi, null)
})

test('verified seat survives usage and credential mirrors and rejects other organizations and older profiles', async (t) => {
  const root = project(t)
  const file = path.join(root, 'vms', 'vm-01.json')
  persistOauthToVm(
    file,
    {
      access_token: 'fixture',
      account_uuid: 'team-account',
      org_uuid: 'team-org',
      subscription_type: 'pro',
    },
    { operatorImport: true },
  )
  const profile = oauthSubscriptionFromProfile(teamProfile, 200)
  const staleStandard = { ...profile, seat_tier: 'team_standard', observed_at: 100 }
  assert.equal(persistVmSubscriptionProfile(root, 'vm-01', { ...profile, org_uuid: 'wrong-org' }), null)
  assert.equal(persistVmSubscriptionProfile(root, 'vm-01', { ...profile, account_uuid: 'wrong-account' }), null)
  assert.equal(persistVmSubscriptionProfile(root, 'vm-01', null), null)
  assert.equal(persistVmSubscriptionProfile(root, 'vm-01', profile).seat_tier, 'team_program_premium')
  assert.equal(persistVmSubscriptionProfile(root, 'vm-01', staleStandard), null)
  persistOauthToVm(file, { access_token: 'refreshed', subscription_type: 'pro' })

  const cfg = { paths: { project: root }, rewrite: { enabled: false } }
  const accountQuota = { config: {}, snapshot: () => ({ accounts: [] }) }
  const listing = await buildVmList({ cfg, accountQuota, routingConfig: {} })
  const detail = await buildVmDetail({ cfg, accountQuota, id: 'vm-01' })
  for (const vm of [listing.data.items[0], detail.data.vm]) {
    assert.equal(vm.subscription_type, 'team')
    assert.equal(vm.rate_limit_tier, 'default_claude_max_5x')
    assert.equal(vm.account_tier, 'pro')
    assert.deepEqual(vm.verified_subscription, {
      subscription_type: 'team',
      rate_limit_tier: 'default_claude_max_5x',
      seat_tier: 'team_program_premium',
    })
  }

  assert.equal(
    persistVmSubscriptionProfile(root, 'vm-01', { ...staleStandard, observed_at: 300 }).seat_tier,
    'team_standard',
  )
  const changed = persistOauthToVm(
    file,
    {
      access_token: 'replacement',
      account_uuid: 'team-account',
      org_uuid: 'new-org',
    },
    { operatorImport: true },
  )
  assert.equal(summarizeVm(changed).verified_subscription, null)
  assert.equal(persistVmSubscriptionProfile(root, 'vm-01', { ...profile, observed_at: 400 }), null)
})

test('explicit quota refresh saves a matched profile when the usage portion fails', async (t) => {
  const root = project(t)
  const vm = persistOauthToVm(
    path.join(root, 'vms', 'vm-01.json'),
    {
      access_token: 'fixture',
      account_uuid: 'team-account',
      org_uuid: 'team-org',
    },
    { operatorImport: true },
  )
  const query = createActiveUsageQuery({
    probe: async () => ({
      ok: false,
      usage_status: 503,
      subscription_profile: oauthSubscriptionFromProfile(teamProfile),
    }),
  })
  const result = await query({ projectRoot: root, vm, accountQuota: { ensure: () => ({ unified: {} }) } })
  assert.equal(result.status, 502)
  assert.equal(summarizeVm(getVm(root, vm.id)).verified_subscription.seat_tier, 'team_program_premium')
})

test('probeAccount, collectOfficialCcAccount, and persistVmSubscription backfill Anthropic email without touching guest files', async (t) => {
  const root = project(t)
  const profileWithEmail = {
    account: { uuid: 'acc-email-1', email_address: 'alice@anthropic.test', has_claude_max: true },
    organization: { uuid: 'org-email-1', organization_type: 'claude_max', rate_limit_tier: 'default_claude_max_5x' },
  }
  const probed = await probeAccount({
    exec: { vmId: 'vm-01' },
    probeUsage: async () => ({ ok: true }),
    slotOauth: async () => ({ ok: true, body: profileWithEmail }),
  })
  assert.equal(probed.email, 'alice@anthropic.test')
  assert.equal(probed.account_uuid, 'acc-email-1')
  assert.equal(probed.org_uuid, 'org-email-1')

  const collected = await collectOfficialCcAccount(
    { vmId: 'vm-01' },
    { slotOauth: async (_e, op) => ({ ok: true, body: op === 'profile' ? profileWithEmail : { data: [] } }) },
  )
  assert.equal(collected.email, 'alice@anthropic.test')
  assert.equal(collected.account_uuid, 'acc-email-1')
  assert.equal(collected.org_uuid, 'org-email-1')

  persistVmSubscription(root, 'vm-01', {
    email: 'alice@anthropic.test',
    account_uuid: 'acc-email-1',
    org_uuid: 'org-email-1',
  })
  const saved = getVm(root, 'vm-01')
  assert.equal(saved.claude.email, 'alice@anthropic.test')
  assert.equal(saved.claude.account_uuid, 'acc-email-1')
  assert.equal(saved.claude.org_uuid, 'org-email-1')
  // Cross-account response cannot overwrite an existing account_uuid
  assert.equal(persistVmSubscription(root, 'vm-01', { email: 'bob@anthropic.test', account_uuid: 'acc-other' }), null)
  assert.equal(getVm(root, 'vm-01').claude.email, 'alice@anthropic.test')
})

test('panel list and detail attach slot_code, slot_seq, credential_lifecycle, history, and lifecycle lifetime_usage', async (t) => {
  const root = project(t)
  persistVmSubscription(root, 'vm-01', { ...maxProfile, email: 'alice@anthropic.test', account_uuid: 'acc-1' })
  const { createDatabase } = await import('../../src/lib/db/database.mjs')
  const { createSlotIdentityRegistry } = await import('../../src/lib/vm/slot-code.mjs')
  const { createCredentialLifecycleTracker, deriveCredentialKey } = await import(
    '../../src/lib/stats/credential-lifecycle-tracker.mjs'
  )
  const db = createDatabase({ dbPath: path.join(root, 'test.db') })
  t.after(() => db.close())
  const slotRegistry = createSlotIdentityRegistry({ db })
  const lifecycleTracker = createCredentialLifecycleTracker({ db, slotRegistry, flushIntervalMs: 0 })
  slotRegistry.ensureSlot({ rawId: 'vm-01', provider: 'anthropic', email: 'alice@anthropic.test' })
  lifecycleTracker.onCredentialLoaded({
    slotId: 'vm-01',
    provider: 'anthropic',
    credentialKey: deriveCredentialKey({ provider: 'anthropic', accountUuid: 'acc-1', email: 'alice@anthropic.test' }),
    email: 'alice@anthropic.test',
    externalAccountId: 'acc-1',
  })
  lifecycleTracker.recordRequest({
    vm_id: 'vm-01',
    status: 200,
    input_tokens: 1000,
    output_tokens: 500,
    total_cost: 1.25,
    actual_cost: 1.0,
  })
  const cfg = { paths: { project: root }, rewrite: { enabled: false } }
  const accountQuota = { config: {}, snapshot: () => ({ accounts: [] }) }
  const listed = await buildVmList({ cfg, accountQuota, routingConfig: {}, slotRegistry, lifecycleTracker })
  const detail = await buildVmDetail({ cfg, accountQuota, id: 'vm-01', slotRegistry, lifecycleTracker })
  assert.equal(listed.data.items[0].slot_code, 'vm-a-01')
  assert.equal(listed.data.items[0].slot_seq, 1)
  assert.equal(listed.data.items[0].credential_lifecycle.requests, 1)
  assert.equal(listed.data.items[0].lifetime_usage.cost, 1.25)
  assert.equal(listed.data.items[0].lifetime_usage.requests, 1)
  assert.equal(detail.data.vm.slot_code, 'vm-a-01')
  assert.equal(detail.data.credential_lifecycle.requests, 1)
  assert.equal(detail.data.credential_aggregate.requests, 1)
  assert.deepEqual(detail.data.credential_history, [])
})

test('migrateHistoricalVmRecords appends slot_code/slot_seq, resets legacy default names, preserves custom names, mirrors DB, and is idempotent', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm-hist-mig-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-01.json'),
    JSON.stringify({ id: 'vm-01', name: '01', platform: 'anthropic', family: 'claude', claude: {} }),
  )
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-02.json'),
    JSON.stringify({ id: 'vm-02', name: '公司主号', platform: 'anthropic', family: 'claude', claude: {} }),
  )
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-31.json'),
    JSON.stringify({ id: 'vm-31', name: 'vm-31', platform: 'openai', family: 'codex', codex_kernel: true, codex: {} }),
  )

  const { createDatabase } = await import('../../src/lib/db/database.mjs')
  const { VmsRepo } = await import('../../src/lib/db/repos/vms-repo.mjs')
  const { createSlotIdentityRegistry } = await import('../../src/lib/vm/slot-code.mjs')
  const { listVms, migrateHistoricalVmRecords } = await import('../../src/lib/vm/vm-registry.mjs')

  const db = createDatabase({ dbPath: path.join(root, 'hist.sqlite') })
  t.after(() => db.close())
  const vmsRepo = new VmsRepo(db)
  const slotRegistry = createSlotIdentityRegistry({ db })

  const initialVms = listVms(root)
  slotRegistry.backfillSlots({ vms: initialVms })

  let dbSyncCount = 0
  const first = migrateHistoricalVmRecords({
    projectRoot: root,
    vms: initialVms,
    slotRegistry,
    syncVmToDb: (_file, vm) => {
      dbSyncCount += 1
      vmsRepo.upsertFromVmJson(vm)
    },
  })
  assert.deepEqual(first, { checked: 3, migrated: 3, namesReset: 2, codesAppended: 3 })
  assert.equal(dbSyncCount, 3)

  const disk01 = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-01.json'), 'utf8'))
  const disk02 = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-02.json'), 'utf8'))
  const disk31 = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-31.json'), 'utf8'))
  assert.equal(disk01.slot_code, 'vm-a-01')
  assert.equal(disk01.slot_seq, 1)
  assert.equal(disk01.name, 'vm-a-01')
  assert.equal(disk02.slot_code, 'vm-a-02')
  assert.equal(disk02.slot_seq, 2)
  assert.equal(disk02.name, '公司主号')
  assert.equal(disk31.slot_code, 'vm-c-01')
  assert.equal(disk31.slot_seq, 1)
  assert.equal(disk31.name, 'vm-c-01')

  const db01 = vmsRepo.get('vm-01')
  const db02 = vmsRepo.get('vm-02')
  const db31 = vmsRepo.get('vm-31')
  assert.equal(db01.name, 'vm-a-01')
  assert.equal(db01.vm.slot_code, 'vm-a-01')
  assert.equal(db01.vm.slot_seq, 1)
  assert.equal(db02.name, '公司主号')
  assert.equal(db02.vm.slot_code, 'vm-a-02')
  assert.equal(db31.name, 'vm-c-01')
  assert.equal(db31.vm.slot_code, 'vm-c-01')

  assert.equal(summarizeVm(disk01).slot_code, 'vm-a-01')
  assert.equal(summarizeVm(disk01).slot_seq, 1)
  assert.equal(slotRegistry.getBySlotId('vm-01').display_name, 'vm-a-01')
  assert.equal(slotRegistry.getBySlotId('vm-02').display_name, '公司主号')
  assert.equal(slotRegistry.getBySlotId('vm-31').display_name, 'vm-c-01')

  // Idempotency: second run writes zero files and performs zero DB upserts.
  dbSyncCount = 0
  const second = migrateHistoricalVmRecords({
    projectRoot: root,
    vms: listVms(root),
    slotRegistry,
    syncVmToDb: () => {
      dbSyncCount += 1
    },
  })
  assert.deepEqual(second, { checked: 3, migrated: 0, namesReset: 0, codesAppended: 0 })
  assert.equal(dbSyncCount, 0)

  // Rebuild SQLite from disk vms/*.json: persisted codes remain 100% deterministic.
  const db2 = createDatabase({ dbPath: path.join(root, 'rebuild.sqlite') })
  t.after(() => db2.close())
  const rebuiltRegistry = createSlotIdentityRegistry({ db: db2 })
  rebuiltRegistry.backfillSlots({ vms: listVms(root) })
  assert.equal(rebuiltRegistry.getBySlotId('vm-01').slot_code, 'vm-a-01')
  assert.equal(rebuiltRegistry.getBySlotId('vm-02').slot_code, 'vm-a-02')
  assert.equal(rebuiltRegistry.getBySlotId('vm-31').slot_code, 'vm-c-01')
})

test('commitImportedOauth triggers probeUsageOne when official_cc is skipped for canOfficialUsage modes (#3067)', async (t) => {
  const root = project(t)
  const vmId = 'vm-01'
  const vmPath = path.join(root, 'vms', `${vmId}.json`)
  fs.mkdirSync(path.join(root, 'vms', vmId, 'cli-home'), { recursive: true })
  const existing = {
    id: vmId,
    status: 'running',
    dataplane: 'crag',
    runtime: { worker_socket: path.join(root, 'vms', vmId, 'worker.sock') },
    policy: { maxConcurrency: 5, concurrencyOverride: false },
  }
  fs.writeFileSync(vmPath, JSON.stringify(existing))

  const probed = []
  const prevMock = process.env.KIN_CRS_MOCK
  process.env.KIN_CRS_MOCK = '1'
  t.after(() => {
    if (prevMock === undefined) delete process.env.KIN_CRS_MOCK
    else process.env.KIN_CRS_MOCK = prevMock
  })

  const { commitImportedOauth } = createImportCommit({
    cfg: { paths: { project: root } },
    routingConfig: {},
    probeUsageOne: (id) => {
      probed.push(id)
      return Promise.resolve({ ok: true })
    },
  })

  // 1. setup-token mode skips official_cc -> must trigger probeUsageOne
  const setupRes = await commitImportedOauth({
    vmId,
    vmPath,
    existing: { ...existing },
    oauth: {
      type: 'setup-token',
      mode: 'setup-token',
      access_token: 'at-setup',
      refresh_token: 'rt-setup',
      expires_in: 3600,
    },
    fromNativeLogin: true,
  })
  assert.equal(setupRes.ok, true)
  assert.equal(setupRes.official_cc_bootstrap.scheduled, false)
  assert.deepEqual(probed, [vmId])

  // 2. OAuth JSON import with skipOfficialCc: true -> must trigger probeUsageOne
  probed.length = 0
  const jsonRes = await commitImportedOauth({
    vmId,
    vmPath,
    existing: { ...existing },
    oauth: {
      access_token: 'at-oauth',
      refresh_token: 'rt-oauth',
      expires_in: 3600,
    },
    skipOfficialCc: true,
    fromNativeLogin: true,
  })
  assert.equal(jsonRes.ok, true)
  assert.equal(jsonRes.official_cc_bootstrap.scheduled, false)
  assert.deepEqual(probed, [vmId])

  // 3. official-setup-token (inference-only, !canOfficialUsage) -> must NOT trigger probeUsageOne
  probed.length = 0
  const officialSetupRes = await commitImportedOauth({
    vmId,
    vmPath,
    existing: { ...existing },
    oauth: {
      type: 'official-setup-token',
      mode: 'official-setup-token',
      access_token: 'at-inf',
    },
    fromNativeLogin: true,
  })
  assert.equal(officialSetupRes.ok, true)
  assert.deepEqual(probed, [])
})
