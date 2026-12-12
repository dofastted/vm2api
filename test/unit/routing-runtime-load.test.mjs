import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { buildRouting, buildVmDetail } from '../../src/lib/admin/panel-api.mjs'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { createRoutingRuntime } from '../../src/lib/admin/routing-runtime.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { OFFICIAL_CLI_VERSION } from '../../src/lib/identity/vm-identity.mjs'
import { mergeCodexRuntimeIntoVm, setActiveCodexRuntimeStore } from '../../src/lib/pool/codex-runtime-store.mjs'
import { createDailySessionGate } from '../../src/lib/pool/daily-session-gate.mjs'
import { DEFAULT_CODEX_ROUTING } from '../../src/lib/protocol/codex-route.mjs'
import { blockedClientsFromRouting } from '../../src/lib/identity/blocked-clients.mjs'

function runtimeFor(file) {
  return createRoutingRuntime({ routingConfigPath: file })
}

test('panel account cap persists, reloads and rejects values outside the sixteen-account ceiling', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'routing-account-cap-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const file = path.join(root, 'routing.json')
  const routingConfig = { failover: { max_accounts_per_request: 4, max_total_attempts: 12 } }
  fs.writeFileSync(file, JSON.stringify(routingConfig))
  const runtime = createRoutingRuntime({
    cfg: { paths: { project: root } },
    routingConfigPath: file,
    routingConfig,
    stickyRouter: { reloadConfig() {} },
    accountQuota: { reloadConfig() {}, applyTierConcurrency() {}, applyTierRpm() {} },
  })
  for (const cap of [1, 2, 3, 4, 8, 16]) {
    await runtime.persistRoutingPatch({ failover: { max_accounts_per_request: cap } })
    assert.equal(routingConfig.failover.max_accounts_per_request, cap)
    assert.equal(runtime.loadRoutingConfig().failover.max_accounts_per_request, cap)
    assert.equal(routingConfig.failover.max_total_attempts, 12)
  }
  for (const cap of [0, 17, -1, 1.5, '2', null]) {
    const before = fs.readFileSync(file, 'utf8')
    await assert.rejects(runtime.persistRoutingPatch({ failover: { max_accounts_per_request: cap } }), {
      code: 'invalid_failover_account_cap',
      status: 400,
    })
    assert.equal(fs.readFileSync(file, 'utf8'), before)
    assert.equal(routingConfig.failover.max_accounts_per_request, 16)
  }
  for (const cap of [undefined, 0, -1, 'invalid', null]) {
    fs.writeFileSync(file, JSON.stringify({ codex: { quota: {} }, failover: { max_accounts_per_request: cap } }))
    assert.equal(runtime.loadRoutingConfig().failover.max_accounts_per_request, 4)
  }
  fs.writeFileSync(file, JSON.stringify({ codex: { quota: {} }, failover: { max_account_switches: 6 } }))
  assert.equal(runtime.loadRoutingConfig().failover.max_accounts_per_request, 7)
  fs.writeFileSync(file, JSON.stringify({ codex: { quota: {} }, failover: { max_accounts_per_request: 25 } }))
  assert.equal(runtime.loadRoutingConfig().failover.max_accounts_per_request, 16)
})

test('Codex SessionGate config defaults off, normalizes files and rejects non-boolean patches', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'routing-codex-gate-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const file = path.join(root, 'routing.json')
  const routingConfig = { codex: { quota: {} } }
  const runtime = createRoutingRuntime({
    cfg: { paths: { project: root } },
    routingConfigPath: file,
    routingConfig,
  })
  const present = async (config) =>
    (await buildRouting({ routingConfig: config, stickyRouter: { stats: () => ({}) } })).data.codex.skip_session_gate
  const shipped = JSON.parse(fs.readFileSync(new URL('../../src/config/routing.json', import.meta.url)))
  assert.equal(DEFAULT_CODEX_ROUTING.skip_session_gate, false)
  assert.equal(shipped.codex.skip_session_gate, false)
  assert.equal(await present({}), false)
  for (const value of [undefined, false, true, null, 'true', 'false', 0, 1, {}, []]) {
    fs.writeFileSync(file, JSON.stringify({ codex: { quota: {}, skip_session_gate: value } }))
    const loaded = runtime.loadRoutingConfig()
    assert.equal(loaded.codex.skip_session_gate, value === true)
    assert.equal(await present({ codex: { skip_session_gate: value } }), value === true)
    if (value === undefined || typeof value === 'boolean') continue
    const before = fs.readFileSync(file, 'utf8')
    await assert.rejects(runtime.persistRoutingPatch({ codex: { skip_session_gate: value } }), {
      code: 'invalid_codex_skip_session_gate',
    })
    assert.deepEqual(routingConfig, { codex: { quota: {} } })
    assert.equal(fs.readFileSync(file, 'utf8'), before)
  }
})

test('Codex SessionGate config persists partial patches and reloads live', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'routing-codex-gate-patch-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const file = path.join(root, 'routing.json')
  const routingConfig = { codex: { user_agent: 'test-client' } }
  const runtime = createRoutingRuntime({
    cfg: { paths: { project: root } },
    routingConfigPath: file,
    routingConfig,
    stickyRouter: { reloadConfig() {} },
    accountQuota: { reloadConfig() {}, applyTierConcurrency() {}, applyTierRpm() {} },
  })
  const result = {}
  let patch
  const handlePanel = createPanelHandler({
    cfg: { paths: { project: root }, limits: { max_body_bytes: 4096 } },
    routingConfig,
    stickyRouter: { stats: () => ({}) },
    persistRoutingPatch: (body) => runtime.persistRoutingPatch(body),
    readBody: async () => patch,
    requireAuth(req) {
      req.apiKeyKind = 'master'
      req.panelRole = 'admin'
      return true
    },
    json(_res, status, body) {
      Object.assign(result, { status, body })
    },
  })
  const url = new URL('http://localhost/api/panel/routing')
  patch = { codex: { skip_session_gate: 'true' } }
  await handlePanel({ method: 'PUT' }, {}, url)
  assert.equal(result.status, 400)
  assert.equal(result.body.error.code, 'invalid_codex_skip_session_gate')
  for (const toggle of [true, false]) {
    patch = { codex: { skip_session_gate: toggle } }
    await handlePanel({ method: 'PUT' }, {}, url)
    assert.equal(result.status, 200)
    assert.equal(result.body.data.codex.skip_session_gate, toggle)
    assert.equal(routingConfig.codex.skip_session_gate, toggle)
    assert.equal(routingConfig.codex.user_agent, 'test-client')
    assert.equal(JSON.parse(fs.readFileSync(file, 'utf8')).codex.skip_session_gate, toggle)
    assert.equal(runtime.loadRoutingConfig().codex.skip_session_gate, toggle)
    await handlePanel({ method: 'GET' }, {}, url)
    assert.equal(result.status, 200)
    assert.equal(result.body.data.codex.skip_session_gate, toggle)
    await runtime.persistRoutingPatch({ codex: { user_agent: 'test-client' } })
    assert.equal(routingConfig.codex.skip_session_gate, toggle)
  }
})

test('PUT /api/panel/routing merges compatibility.blocked_clients per client instead of replacing the map', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'routing-blocked-clients-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const file = path.join(root, 'routing.json')
  const routingConfig = {
    compatibility: { cache_ttl: '1h', blocked_clients: { openclaw: true, t3_code: true } },
    concurrency: {},
    tiers: {},
  }
  fs.writeFileSync(file, JSON.stringify(routingConfig))
  const runtime = persistHarness(root, file, routingConfig)
  const result = {}
  let patch
  const handlePanel = createPanelHandler({
    cfg: { paths: { project: root }, limits: { max_body_bytes: 4096 } },
    routingConfig,
    stickyRouter: { stats: () => ({}) },
    persistRoutingPatch: (body) => runtime.persistRoutingPatch(body),
    readBody: async () => patch,
    requireAuth(req) {
      req.apiKeyKind = 'master'
      req.panelRole = 'admin'
      return true
    },
    json(_res, status, body) {
      Object.assign(result, { status, body })
    },
  })
  const url = new URL('http://localhost/api/panel/routing')
  const put = async (body) => {
    patch = body
    await handlePanel({ method: 'PUT' }, {}, url)
    assert.equal(result.status, 200, JSON.stringify(result.body))
  }
  const expectBlocked = (map, on) => {
    assert.deepEqual(routingConfig.compatibility.blocked_clients, map)
    assert.deepEqual(JSON.parse(fs.readFileSync(file, 'utf8')).compatibility.blocked_clients, map)
    assert.deepEqual(runtime.loadRoutingConfig().compatibility.blocked_clients, map)
    assert.deepEqual(blockedClientsFromRouting(routingConfig), on)
  }

  // A patch naming one client leaves the other client's switch alone.
  await put({ compatibility: { blocked_clients: { openclaw: false } } })
  expectBlocked({ openclaw: false, t3_code: true }, ['t3_code'])
  assert.equal(routingConfig.compatibility.cache_ttl, '1h')

  // The panel sends the whole map; that still lands exactly as sent.
  await put({ compatibility: { blocked_clients: { openclaw: true, t3_code: false } } })
  expectBlocked({ openclaw: true, t3_code: false }, ['openclaw'])

  // A compatibility patch without blocked_clients keeps the map.
  await put({ compatibility: { cache_ttl: '5m' } })
  expectBlocked({ openclaw: true, t3_code: false }, ['openclaw'])

  // Unknown ids already in the stored map are kept, still ignored at read time.
  routingConfig.compatibility.blocked_clients = { openclaw: true, t3_code: false, retired: true }
  await put({ compatibility: { blocked_clients: { t3_code: true } } })
  expectBlocked({ openclaw: true, t3_code: true, retired: true }, ['openclaw', 't3_code'])
})

test('routing persistence rejects invalid bot URLs before applying other changes', async () => {
  const routingConfig = { sticky: { enabled: true } }
  const runtime = createRoutingRuntime({ routingConfig })
  await assert.rejects(
    runtime.persistRoutingPatch({
      sticky: { enabled: false },
      notify: { feishu: { webhook: 'https://example.test/webhook' } },
    }),
    { code: 'invalid_feishu_webhook' },
  )
  await assert.rejects(
    runtime.persistRoutingPatch({
      sticky: { enabled: false },
      notify: { dingtalk: { webhook: 'https://example.test/webhook' } },
    }),
    { code: 'invalid_dingtalk_webhook' },
  )
  assert.deepEqual(routingConfig, { sticky: { enabled: true } })
})

test('successful model access clears its denial without promoting a Pro account to Max', async () => {
  const { AccountQuota } = await import('../../src/lib/pool/account-quota.mjs')
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'routing-model-tier-'))
  fs.mkdirSync(path.join(root, 'vms'))
  const testDb = await openTestDatabase({ prefix: 'routing_model_tier', global: true })
  const db = testDb.db
  const quota = new AccountQuota({ db })
  quota.ensure({ account_id: 'pro-account' })
  quota.setAccountTier('pro-account', 'pro')
  quota.markModelUnsupported('pro-account', 'claude-fable-5')
  const ctx = {
    cfg: { paths: { project: root } },
    routingConfig: {},
    accountQuota: quota,
    setFailoverRunner(value) {
      this.runner = value
    },
  }
  const runtime = createRoutingRuntime(ctx)
  try {
    runtime.initPoolRuntime()
    const file = path.join(root, 'vms/vm-01.json')
    fs.writeFileSync(file, JSON.stringify({ id: 'vm-01', claude: { account_tier: 'pro' } }))
    const before = fs.readFileSync(file, 'utf8')
    ctx.runner.onFableSuccess({ selected: { accountId: 'pro-account', vmId: 'vm-01' }, model: 'claude-fable-5' })
    const account = quota.repo.get('pro-account')
    assert.equal(account.unified.account_tier, 'pro')
    assert.equal(account.unified.model_denied_until?.['claude-fable-5'], undefined)
    assert.equal(fs.readFileSync(file, 'utf8'), before)
  } finally {
    ctx.poolScheduler?.stopMaintenance()
    await ctx.poolScheduler?.maintenanceFlight
    await testDb.close()
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('loadRoutingConfig fails when routing.json is missing', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-runtime-missing-'))
  try {
    assert.throws(() => runtimeFor(path.join(root, 'routing.json')).loadRoutingConfig(), /Routing config .*not found/)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('loadRoutingConfig fails when routing.json is invalid', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-runtime-invalid-'))
  const file = path.join(root, 'routing.json')
  try {
    fs.writeFileSync(file, '{invalid')
    assert.throws(() => runtimeFor(file).loadRoutingConfig(), /Routing config .*invalid JSON/)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('applyVmSessionSlots updates only native admission policy', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-session-slots-'))
  const vms = path.join(root, 'vms')
  const file = path.join(vms, 'vm-01.json')
  fs.mkdirSync(vms, { recursive: true })
  fs.writeFileSync(file, JSON.stringify({ id: 'vm-01', policy: { maxConcurrency: 8, maxRpm: 60 } }))
  try {
    const runtime = createRoutingRuntime({ cfg: { paths: { project: root } } })
    runtime.applyVmSessionSlots('vm-01', 4, { override: true })
    const saved = JSON.parse(fs.readFileSync(file, 'utf8'))
    assert.equal(saved.policy.sessionSlots, 4)
    assert.equal(saved.policy.sessionSlotsOverride, true)
    assert.equal(saved.policy.maxConcurrency, 8)
    assert.equal(saved.policy.maxRpm, 60)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('persistRoutingPatch reconciles inherited Claude session slots and preserves overrides', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-session-default-'))
  const vms = path.join(root, 'vms')
  const routingFile = path.join(root, 'routing.json')
  fs.mkdirSync(vms, { recursive: true })
  fs.writeFileSync(
    path.join(vms, 'vm-inherited.json'),
    JSON.stringify({
      id: 'vm-inherited',
      claude: { account_uuid: 'account-inherited' },
      policy: { sessionSlots: 20, sessionSlotsOverride: false },
    }),
  )
  fs.writeFileSync(
    path.join(vms, 'vm-override.json'),
    JSON.stringify({
      id: 'vm-override',
      claude: { account_uuid: 'account-override' },
      policy: { sessionSlots: 8, sessionSlotsOverride: true },
    }),
  )
  fs.writeFileSync(
    path.join(vms, 'vm-codex.json'),
    JSON.stringify({
      id: 'vm-codex',
      platform: 'openai',
      family: 'codex',
      codex: {},
      policy: { sessionSlots: 20, sessionSlotsOverride: false },
    }),
  )
  const routingConfig = {
    inference: { session_slots: 4 },
    concurrency: {},
    tiers: {},
  }
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))
  try {
    const runtime = createRoutingRuntime({
      cfg: { paths: { project: root } },
      routingConfigPath: routingFile,
      routingConfig,
      stickyRouter: { reloadConfig() {} },
      accountQuota: {
        setMaxConcurrency() {},
        setMaxRpm() {},
        reloadConfig() {},
        applyTierConcurrency() {},
        applyTierRpm() {},
        repo: { get: () => null },
      },
      requestLog: { setConfig() {} },
    })

    const applied = await runtime.persistRoutingPatch({ inference: { session_slots: 4 } })

    const inherited = JSON.parse(fs.readFileSync(path.join(vms, 'vm-inherited.json'), 'utf8'))
    const overridden = JSON.parse(fs.readFileSync(path.join(vms, 'vm-override.json'), 'utf8'))
    const codex = JSON.parse(fs.readFileSync(path.join(vms, 'vm-codex.json'), 'utf8'))
    assert.deepEqual(applied.session_slots, { updated: 1, skipped: 1 })
    assert.equal(inherited.policy.sessionSlots, 4)
    assert.equal(inherited.policy.sessionSlotsOverride, false)
    assert.equal(overridden.policy.sessionSlots, 8)
    assert.equal(overridden.policy.sessionSlotsOverride, true)
    assert.equal(codex.policy.sessionSlots, 20)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('persistRoutingPatch writes compatibility cache_ttl into Claude kernel configs', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-cache-ttl-'))
  const vms = path.join(root, 'vms')
  const routingFile = path.join(root, 'routing.json')
  fs.mkdirSync(vms, { recursive: true })
  fs.writeFileSync(path.join(vms, 'vm-claude.json'), JSON.stringify({ id: 'vm-claude', claude: {} }))
  fs.writeFileSync(
    path.join(vms, 'vm-codex.json'),
    JSON.stringify({ id: 'vm-codex', platform: 'openai', family: 'codex', codex: {} }),
  )
  const routingConfig = { compatibility: { cache_ttl: '1h' }, concurrency: {}, tiers: {} }
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))
  try {
    const runtime = createRoutingRuntime({
      cfg: { paths: { project: root } },
      routingConfigPath: routingFile,
      routingConfig,
      stickyRouter: { reloadConfig() {} },
      accountQuota: {
        reloadConfig() {},
        applyTierConcurrency() {},
        applyTierRpm() {},
        repo: { get: () => null },
      },
      requestLog: { setConfig() {} },
    })

    await runtime.persistRoutingPatch({ compatibility: { cache_ttl: '5m' } })

    const kernel = JSON.parse(fs.readFileSync(path.join(vms, 'vm-claude', 'run', 'kernel.json'), 'utf8'))
    assert.equal(kernel.default_cache_ttl, '5m')
    assert.equal(fs.existsSync(path.join(vms, 'vm-codex', 'run', 'kernel.json')), false)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('persistRoutingPatch writes a changed stream idle timeout into Claude kernel configs', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-idle-'))
  const vms = path.join(root, 'vms')
  const routingFile = path.join(root, 'routing.json')
  const kernelFile = path.join(vms, 'vm-claude', 'run', 'kernel.json')
  fs.mkdirSync(vms, { recursive: true })
  // Stopped slot: config is written, no kernel restart is queued.
  fs.writeFileSync(path.join(vms, 'vm-claude.json'), JSON.stringify({ id: 'vm-claude', status: 'stopped', claude: {} }))
  const routingConfig = { failover: { stream_idle_timeout_ms: 600000 }, concurrency: {}, tiers: {} }
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))
  try {
    const runtime = createRoutingRuntime({
      cfg: { paths: { project: root } },
      routingConfigPath: routingFile,
      routingConfig,
      stickyRouter: { reloadConfig() {} },
      accountQuota: {
        reloadConfig() {},
        applyTierConcurrency() {},
        applyTierRpm() {},
        repo: { get: () => null },
      },
      requestLog: { setConfig() {} },
    })

    const same = await runtime.persistRoutingPatch({ failover: { stream_idle_timeout_ms: 600000 } })
    assert.equal(same.kernel_persona, null)
    assert.equal(fs.existsSync(kernelFile), false)

    const changed = await runtime.persistRoutingPatch({ failover: { stream_idle_timeout_ms: 900000 } })
    assert.equal(changed.kernel_reload, 0)
    assert.equal(JSON.parse(fs.readFileSync(kernelFile, 'utf8')).idle_timeout_seconds, 900)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('persistRoutingPatch writes a changed request body limit into Claude kernel configs', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-body-'))
  const vms = path.join(root, 'vms')
  const routingFile = path.join(root, 'routing.json')
  const kernelFile = path.join(vms, 'vm-claude', 'run', 'kernel.json')
  fs.mkdirSync(vms, { recursive: true })
  fs.writeFileSync(path.join(vms, 'vm-claude.json'), JSON.stringify({ id: 'vm-claude', status: 'stopped', claude: {} }))
  const routingConfig = { failover: { stream_idle_timeout_ms: 180000 }, concurrency: {}, tiers: {} }
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))
  try {
    const runtime = createRoutingRuntime({
      cfg: { paths: { project: root } },
      routingConfigPath: routingFile,
      routingConfig,
      stickyRouter: { reloadConfig() {} },
      accountQuota: {
        reloadConfig() {},
        applyTierConcurrency() {},
        applyTierRpm() {},
        repo: { get: () => null },
      },
      requestLog: { setConfig() {} },
    })
    const same = await runtime.persistRoutingPatch({ failover: { stream_idle_timeout_ms: 180000 } })
    assert.equal(same.kernel_persona, null)
    assert.equal(fs.existsSync(kernelFile), false)
    const changed = await runtime.persistRoutingPatch({ failover: { max_request_mib: 64 } })
    assert.equal(changed.kernel_reload, 0)
    assert.equal(JSON.parse(fs.readFileSync(kernelFile, 'utf8')).max_request_bytes, 64 * 1024 * 1024)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('persistRoutingPatch writes persona_preset into Claude kernel system_layout', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-persona-kernel-'))
  const vms = path.join(root, 'vms')
  const routingFile = path.join(root, 'routing.json')
  fs.mkdirSync(vms, { recursive: true })
  fs.writeFileSync(path.join(vms, 'vm-claude.json'), JSON.stringify({ id: 'vm-claude', claude: {} }))
  fs.writeFileSync(
    path.join(vms, 'vm-codex.json'),
    JSON.stringify({ id: 'vm-codex', platform: 'openai', family: 'codex', codex: {} }),
  )
  const routingConfig = {
    compatibility: { cache_ttl: '1h', persona_preset: 'official_full' },
    concurrency: {},
    tiers: {},
  }
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))
  try {
    const runtime = createRoutingRuntime({
      cfg: { paths: { project: root } },
      routingConfigPath: routingFile,
      routingConfig,
      stickyRouter: { reloadConfig() {} },
      accountQuota: {
        reloadConfig() {},
        applyTierConcurrency() {},
        applyTierRpm() {},
        repo: { get: () => null },
      },
      requestLog: { setConfig() {} },
    })

    const applied = await runtime.persistRoutingPatch({ compatibility: { persona_preset: 'zero' } })
    assert.equal(applied.kernel_persona.updated, 1)
    assert.equal(applied.kernel_persona.skipped, 0)

    const kernel = JSON.parse(fs.readFileSync(path.join(vms, 'vm-claude', 'run', 'kernel.json'), 'utf8'))
    assert.equal(kernel.system_layout, 'zero')
    assert.equal(kernel.persona_preset, 'zero')
    assert.equal(kernel.default_cache_ttl, '1h')
    assert.equal(kernel.cli_version, OFFICIAL_CLI_VERSION)
    assert.equal(fs.existsSync(path.join(vms, 'vm-codex', 'run', 'kernel.json')), false)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('OpenAI legacy migration preserves effective pins and resumes before canonical routing commit', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-openai-migration-'))
  const vms = path.join(root, 'vms')
  const routingFile = path.join(root, 'routing.json')
  fs.mkdirSync(vms, { recursive: true })
  const legacy = { concurrency: {}, tiers: {}, codex: { enabled: true } }
  const records = [
    {
      id: 'vm-pinned',
      platform: 'openai',
      family: 'codex',
      policy: { maxConcurrency: 1, maxRpm: 37, maxSessions: 999 },
      codex: { extra: { codex_5h_used_percent: 45 } },
      schedulable: false,
      schedule_disabled_reason: 'operator',
    },
    {
      id: 'vm-default',
      platform: 'openai',
      family: 'codex',
      policy: { maxConcurrency: 0, maxRpm: null, maxSessions: '' },
    },
    { id: 'vm-claude', platform: 'anthropic', policy: { maxConcurrency: 8, maxSessions: 999 } },
  ]
  for (const vm of records) fs.writeFileSync(path.join(vms, `${vm.id}.json`), JSON.stringify(vm))
  const read = (id) => JSON.parse(fs.readFileSync(path.join(vms, `${id}.json`), 'utf8'))
  const runtime = () => createRoutingRuntime({ cfg: { paths: { project: root } }, routingConfigPath: routingFile })
  try {
    fs.writeFileSync(routingFile, JSON.stringify(legacy))
    runtime().loadRoutingConfig()
    const pinned = read('vm-pinned')
    assert.deepEqual(pinned.policy, {
      maxConcurrency: 1,
      maxRpm: 37,
      maxSessions: 999,
      concurrencyOverride: true,
      rpmOverride: true,
      sessionsOverride: true,
    })
    assert.equal(pinned.schedulable, false)
    assert.equal(pinned.schedule_disabled_reason, 'operator')
    assert.deepEqual(pinned.codex, records[0].codex)
    assert.deepEqual(read('vm-default').policy, {
      maxConcurrency: 2,
      maxRpm: 0,
      maxSessions: 0,
      concurrencyOverride: false,
      rpmOverride: false,
      sessionsOverride: false,
    })
    assert.deepEqual(read('vm-claude'), records[2])
    const snapshot = records.map((vm) => fs.readFileSync(path.join(vms, `${vm.id}.json`), 'utf8'))
    // Simulate interruption after VM writes but before the routing migration marker.
    fs.writeFileSync(routingFile, JSON.stringify(legacy))
    runtime().loadRoutingConfig()
    assert.deepEqual(
      records.map((vm) => fs.readFileSync(path.join(vms, `${vm.id}.json`), 'utf8')),
      snapshot,
    )
    const canonical = JSON.parse(fs.readFileSync(routingFile, 'utf8'))
    assert.equal(canonical.codex.quota.max_concurrency, 2)
    runtime().loadRoutingConfig()
    assert.deepEqual(
      records.map((vm) => fs.readFileSync(path.join(vms, `${vm.id}.json`), 'utf8')),
      snapshot,
    )
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('shipped routing.json loads as canonical without the OpenAI legacy rewrite', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-shipped-routing-'))
  const routingFile = path.join(root, 'routing.json')
  const shipped = fs.readFileSync(new URL('../../src/config/routing.json', import.meta.url), 'utf8')
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  fs.writeFileSync(routingFile, shipped)
  try {
    const doc = createRoutingRuntime({
      cfg: { paths: { project: root } },
      routingConfigPath: routingFile,
    }).loadRoutingConfig()
    assert.equal(doc.codex.enabled, true)
    assert.equal(doc.codex.protocols['openai.responses'].mode, 'native')
    // A duplicate top-level key would drop codex.quota and make the shipped file look legacy.
    assert.equal(fs.readFileSync(routingFile, 'utf8'), shipped)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('OpenAI per-slot limit writes never invoke the Claude quota holder', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-openai-isolation-'))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  const file = path.join(root, 'vms', 'vm-openai.json')
  fs.writeFileSync(file, JSON.stringify({ id: 'vm-openai', platform: 'openai', family: 'codex', policy: {} }))
  try {
    const runtime = createRoutingRuntime({ cfg: { paths: { project: root } } })
    runtime.applyVmConcurrency('vm-openai', 3)
    runtime.applyVmRpm('vm-openai', 37)
    runtime.applyVmMaxSessions('vm-openai', 4)
    const vm = JSON.parse(fs.readFileSync(file, 'utf8'))
    assert.deepEqual(vm.policy, {
      maxConcurrency: 3,
      concurrencyOverride: true,
      maxRpm: 37,
      rpmOverride: true,
      maxSessions: 4,
      sessionsOverride: true,
    })
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

function persistHarness(root, routingFile, routingConfig) {
  return createRoutingRuntime({
    cfg: { paths: { project: root } },
    routingConfigPath: routingFile,
    routingConfig,
    stickyRouter: { reloadConfig() {} },
    accountQuota: {
      setMaxConcurrency() {},
      setMaxRpm() {},
      reloadConfig() {},
      applyTierConcurrency() {},
      applyTierRpm() {},
      repo: { get: () => null },
    },
    requestLog: { setConfig() {} },
  })
}

test('persistRoutingPatch stores captcha solver secrets privately and preserves them across patches', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-captcha-solver-'))
  const routingFile = path.join(root, 'routing.json')
  const routingConfig = { concurrency: {}, tiers: {}, sticky: {} }
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))
  try {
    const runtime = persistHarness(root, routingFile, routingConfig)
    await runtime.persistRoutingPatch({
      oauth: {
        captcha_solver: { base_url: 'https://solver.example/api', client_key: 'fixture-secret' },
      },
    })
    let saved = JSON.parse(fs.readFileSync(routingFile, 'utf8'))
    assert.deepEqual(saved.oauth.captcha_solver, {
      base_url: 'https://solver.example/api',
      client_key: 'fixture-secret',
    })
    assert.equal(fs.statSync(routingFile).mode & 0o777, 0o600)
    const view = await buildRouting({ routingConfig: saved, stickyRouter: { stats: () => ({}) } })
    assert.deepEqual(view.data.oauth.captcha_solver, {
      base_url: 'https://solver.example/api',
      client_key: '',
      client_key_set: true,
    })
    assert.equal(JSON.stringify(view).includes('fixture-secret'), false)

    await runtime.persistRoutingPatch({ sticky: { session_ttl_seconds: 120 } })
    saved = JSON.parse(fs.readFileSync(routingFile, 'utf8'))
    assert.deepEqual(saved.oauth.captcha_solver, {
      base_url: 'https://solver.example/api',
      client_key: 'fixture-secret',
    })
    await runtime.persistRoutingPatch({
      oauth: {
        captcha_solver: {
          base_url: 'https://new-solver.example',
          client_key: '',
          client_key_set: true,
        },
      },
    })
    saved = JSON.parse(fs.readFileSync(routingFile, 'utf8'))
    assert.equal(saved.sticky.session_ttl_seconds, 120)
    assert.deepEqual(saved.oauth.captcha_solver, {
      base_url: 'https://new-solver.example',
      client_key: 'fixture-secret',
    })

    const beforeInvalid = fs.readFileSync(routingFile, 'utf8')
    await assert.rejects(
      runtime.persistRoutingPatch({
        oauth: { captcha_solver: { base_url: 'not-a-url', client_key: 'key' } },
      }),
      { code: 'invalid_captcha_solver' },
    )
    assert.equal(fs.readFileSync(routingFile, 'utf8'), beforeInvalid)

    await runtime.persistRoutingPatch({
      oauth: {
        captcha_solver: { base_url: '', client_key: '', clear_client_key: true },
      },
    })
    saved = JSON.parse(fs.readFileSync(routingFile, 'utf8'))
    assert.deepEqual(saved.oauth.captcha_solver, { base_url: '', client_key: '' })
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('persistRoutingPatch keeps sticky.ttl_seconds and sticky.session_ttl_seconds in sync in both directions (#2793)', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-sticky-sync-'))
  const routingFile = path.join(root, 'routing.json')
  const routingConfig = {
    concurrency: {},
    tiers: {},
    sticky: { enabled: true, ttl_seconds: 86_400, machine_ttl_seconds: 172_800 },
  }
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))
  try {
    const runtime = persistHarness(root, routingFile, routingConfig)
    const saved = () => JSON.parse(fs.readFileSync(routingFile, 'utf8')).sticky

    // 只写 session_ttl_seconds：旧键 ttl_seconds 跟随。
    await runtime.persistRoutingPatch({ sticky: { session_ttl_seconds: 1_800 } })
    assert.equal(saved().session_ttl_seconds, 1_800)
    assert.equal(saved().ttl_seconds, 1_800)
    assert.equal(saved().machine_ttl_seconds, 172_800)

    // 只写 ttl_seconds，且存量里已有 session_ttl_seconds：新键跟随。
    await runtime.persistRoutingPatch({ sticky: { ttl_seconds: 3_600 } })
    assert.equal(saved().ttl_seconds, 3_600)
    assert.equal(saved().session_ttl_seconds, 3_600)

    // 两个键同时写：各取各的，不互相覆盖（UI 保存两键相等，API 调用方可以让它们分叉）。
    await runtime.persistRoutingPatch({ sticky: { ttl_seconds: 7_200, session_ttl_seconds: 900 } })
    assert.equal(saved().ttl_seconds, 7_200)
    assert.equal(saved().session_ttl_seconds, 900)

    // 与 TTL 无关的补丁不碰这两个键。
    await runtime.persistRoutingPatch({ sticky: { enabled: false } })
    assert.equal(saved().ttl_seconds, 7_200)
    assert.equal(saved().session_ttl_seconds, 900)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('persistRoutingPatch only mirrors ttl_seconds into session_ttl_seconds when the new key already exists', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-sticky-legacy-'))
  const routingFile = path.join(root, 'routing.json')
  const routingConfig = { concurrency: {}, tiers: {}, sticky: { enabled: true } }
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))
  try {
    const runtime = persistHarness(root, routingFile, routingConfig)
    await runtime.persistRoutingPatch({ sticky: { ttl_seconds: 3_600 } })
    const sticky = JSON.parse(fs.readFileSync(routingFile, 'utf8')).sticky
    assert.equal(sticky.ttl_seconds, 3_600)
    assert.equal(Object.hasOwn(sticky, 'session_ttl_seconds'), false)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('loadRoutingConfig normalizes a missing or invalid vm section', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-vm-load-'))
  const file = path.join(root, 'routing.json')
  try {
    fs.writeFileSync(
      file,
      JSON.stringify({
        codex: { quota: { max_concurrency: 2 } },
        vm: { memory: '5g', vcpus: 99, allow_tcg: 'yes' },
      }),
    )
    const doc = runtimeFor(file).loadRoutingConfig()
    assert.equal(doc.vm.memory, '512m')
    assert.equal(doc.vm.vcpus, 2)
    assert.equal(doc.vm.default_runtime, 'docker')
    assert.equal(doc.vm.allow_tcg, false)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('persistRoutingPatch merges a valid vm patch', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-vm-persist-'))
  const routingFile = path.join(root, 'routing.json')
  const routingConfig = { concurrency: {}, tiers: {}, vm: { memory: '1g', vcpus: 2 } }
  fs.mkdirSync(root, { recursive: true })
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))
  try {
    const runtime = persistHarness(root, routingFile, routingConfig)
    await runtime.persistRoutingPatch({ vm: { memory: '4g', vcpus: 4, smbios: { product: 'Precision 5860' } } })
    const saved = JSON.parse(fs.readFileSync(routingFile, 'utf8'))
    assert.equal(saved.vm.memory, '4g')
    assert.equal(saved.vm.vcpus, 4)
    assert.equal(saved.vm.smbios.product, 'Precision 5860')
    assert.equal(saved.vm.smbios.manufacturer, 'Dell Inc.')
    assert.equal(saved.vm.allow_tcg, false)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('native interval publication reports an unreachable remote VM as failed, not queued success', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-telemetry-'))
  const vms = path.join(root, 'vms')
  const routingFile = path.join(root, 'routing.json')
  const user = 'cd'.repeat(32)
  const seed = { telemetry_disabled: true }
  for (const [id, extra] of [
    ['vm-claude', {}],
    ['vm-node', { node_id: 'node-test' }],
    ['vm-codex', { platform: 'openai', family: 'codex' }],
  ]) {
    fs.mkdirSync(path.join(vms, id, 'run'), { recursive: true })
    fs.mkdirSync(path.join(vms, id, 'cli-home', '.claude'), { recursive: true })
    fs.writeFileSync(path.join(vms, `${id}.json`), JSON.stringify({ id, seed_policy: seed, ...extra }))
    fs.writeFileSync(path.join(vms, id, 'run', 'worker.json'), JSON.stringify({ vm_id: id }))
    fs.writeFileSync(path.join(vms, id, 'cli-home', '.claude', '.claude.json'), JSON.stringify({ userID: user }))
  }
  const routingConfig = { concurrency: {}, tiers: {} }
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))
  const kernel = (id) => JSON.parse(fs.readFileSync(path.join(vms, id, 'run', 'kernel.json'), 'utf8')).telemetry
  try {
    const runtime = persistHarness(root, routingFile, routingConfig)
    const changed = await runtime.persistRoutingPatch({ telemetry: { upload_interval_seconds: 3600 } })
    assert.deepEqual(changed.telemetry_sync, { updated: 1, queued: 0, skipped: 0, failed: ['vm-node'] })
    assert.equal(JSON.parse(fs.readFileSync(routingFile, 'utf8')).telemetry.upload_interval_seconds, 3600)
    assert.equal(kernel('vm-claude').upload_interval_seconds, 3600)
    const localSeed = JSON.parse(
      fs.readFileSync(path.join(vms, 'vm-claude', 'cli-home', '.claude', 'kin-seed.json'), 'utf8'),
    )
    assert.equal(localSeed.seed_policy.telemetry_disabled, true)
    assert.equal(fs.existsSync(path.join(vms, 'vm-claude', 'cli-home', '.claude', 'settings.json')), true)
    assert.equal(fs.existsSync(path.join(vms, 'vm-claude', 'cli-home', '.claude', 'claude.setting')), true)
    assert.equal(fs.existsSync(path.join(vms, 'vm-codex', 'run', 'kernel.json')), false)
    assert.equal(
      (await runtime.persistRoutingPatch({ telemetry: { upload_interval_seconds: 3600 } })).telemetry_sync,
      null,
    )
    assert.equal((await runtime.persistRoutingPatch({ sticky: {} })).telemetry_sync, null)
    assert.equal(JSON.parse(fs.readFileSync(routingFile, 'utf8')).telemetry.upload_interval_seconds, 3600)
    const opted = await runtime.persistRoutingPatch({ telemetry: { default_enabled: true } })
    assert.equal(opted.telemetry_sync.updated, 1)
    assert.deepEqual(opted.telemetry_sync.failed, ['vm-node'])
    assert.equal(
      JSON.parse(fs.readFileSync(path.join(vms, 'vm-claude.json'), 'utf8')).seed_policy.telemetry_disabled,
      false,
    )
    assert.equal(
      JSON.parse(fs.readFileSync(path.join(vms, 'vm-codex.json'), 'utf8')).seed_policy.telemetry_disabled,
      true,
    )
    assert.equal(
      (await runtime.persistRoutingPatch({ telemetry: { default_enabled: false } })).telemetry_sync.updated,
      1,
    )
    assert.equal(
      JSON.parse(fs.readFileSync(path.join(vms, 'vm-claude.json'), 'utf8')).seed_policy.telemetry_disabled,
      false,
    )
    const suppressed = await runtime.persistRoutingPatch({ telemetry: { disable_nonessential_traffic: true } })
    assert.equal(suppressed.telemetry_sync.updated, 1)
    assert.equal(JSON.parse(fs.readFileSync(routingFile, 'utf8')).telemetry.disable_nonessential_traffic, true)
    assert.equal(
      JSON.parse(fs.readFileSync(path.join(vms, 'vm-claude', 'cli-home', '.claude', 'settings.json'), 'utf8')).env
        .CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC,
      '1',
    )
    const unsuppressed = await runtime.persistRoutingPatch({ telemetry: { disable_nonessential_traffic: false } })
    assert.equal(unsuppressed.telemetry_sync.updated, 1)
    assert.equal(JSON.parse(fs.readFileSync(routingFile, 'utf8')).telemetry.disable_nonessential_traffic, false)
    assert.equal(
      JSON.parse(fs.readFileSync(path.join(vms, 'vm-claude', 'cli-home', '.claude', 'settings.json'), 'utf8')).env
        .CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC,
      undefined,
    )
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('PUT /api/panel/routing rejects an invalid vm patch before persist', async () => {
  const response = {}
  const handlePanel = createPanelHandler({
    cfg: { paths: { project: os.tmpdir() }, limits: { max_body_bytes: 4096 } },
    routingConfig: {},
    stickyRouter: { stats: () => ({}) },
    persistRoutingPatch() {
      throw new Error('must not persist invalid vm')
    },
    requireAuth(req) {
      req.apiKeyKind = 'master'
      req.panelRole = 'admin'
      return true
    },
    json(_res, status, payload) {
      response.status = status
      response.body = payload
      return true
    },
    readBody: async () => ({ vm: { memory: '5g' } }),
  })
  await handlePanel({ method: 'PUT' }, {}, new URL('http://localhost/api/panel/routing'))
  assert.equal(response.status, 400)
  assert.equal(response.body?.error?.code, 'invalid_vm_config')
  assert.match(response.body?.error?.message, /memory/)
})

test('CRAG audit retention persists in routing and in the next kernel launch configuration', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-audit-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const routingFile = path.join(root, 'routing.json')
  const vmId = 'vm-crag'
  const slotDir = path.join(root, 'vms', vmId)
  fs.mkdirSync(path.join(slotDir, 'run'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'vms', `${vmId}.json`),
    JSON.stringify({ id: vmId, dataplane: 'crag', status: 'stopped' }),
  )
  const routingConfig = { concurrency: {}, tiers: {} }
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))
  const runtime = persistHarness(root, routingFile, routingConfig)
  await runtime.persistRoutingPatch({ telemetry: { audit_retention_days: 30 } })
  const saved = JSON.parse(fs.readFileSync(routingFile, 'utf8'))
  const kernel = JSON.parse(fs.readFileSync(path.join(slotDir, 'run', 'kernel.json'), 'utf8'))
  assert.equal(saved.telemetry.audit_retention_days, 30)
  assert.equal(kernel.telemetry.audit_retention_days, 30)
  const publicRouting = await buildRouting({ routingConfig: saved, stickyRouter: { stats: () => ({}) } })
  assert.equal(publicRouting.data.telemetry.audit_retention_days, 30)
})

test('PUT /api/panel/routing returns telemetry publication failures to the panel', async () => {
  const response = {}
  const handlePanel = createPanelHandler({
    cfg: { paths: { project: os.tmpdir() }, limits: { max_body_bytes: 4096 } },
    routingConfig: { telemetry: { default_enabled: false, upload_interval_seconds: 600 } },
    stickyRouter: { stats: () => ({}) },
    persistRoutingPatch: async () => ({
      concurrency: { skipped: 0 },
      rpm: { skipped: 0 },
      session_slots: { updated: 0, skipped: 0 },
      telemetry_sync: { updated: 1, queued: 0, skipped: 0, failed: ['vm-node'] },
    }),
    requireAuth(req) {
      req.apiKeyKind = 'master'
      req.panelRole = 'admin'
      return true
    },
    json(_res, status, payload) {
      response.status = status
      response.body = payload
      return true
    },
    readBody: async () => ({ telemetry: { default_enabled: true } }),
  })
  await handlePanel({ method: 'PUT' }, {}, new URL('http://localhost/api/panel/routing'))
  assert.equal(response.status, 200)
  assert.deepEqual(response.body?.data?.telemetry_sync?.failed, ['vm-node'])
})

test('persistRoutingPatch round-trips websocket gates and analytics', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-ws-persist-'))
  const routingFile = path.join(root, 'routing.json')
  const routingConfig = { concurrency: {}, tiers: {}, codex: { enabled: true } }
  fs.mkdirSync(root, { recursive: true })
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))
  try {
    const runtime = persistHarness(root, routingFile, routingConfig)
    await runtime.persistRoutingPatch({
      websocket: { enabled: false },
      codex: {
        websocket: { enabled: false },
        upstream_transport: 'http',
        user_agent: 'codex_cli_rs/9.9.9 (linux x86_64)',
        client_features: { enabled: true },
        analytics: { enabled: true },
      },
    })
    const saved = JSON.parse(fs.readFileSync(routingFile, 'utf8'))
    assert.equal(saved.websocket.enabled, false)
    assert.equal(saved.codex.websocket.enabled, false)
    assert.equal(saved.codex.upstream_transport, 'http')
    assert.equal(saved.codex.user_agent, 'codex_cli_rs/9.9.9 (linux x86_64)')
    assert.equal(saved.codex.client_features.enabled, true)
    assert.equal(saved.codex.analytics.enabled, true)
    const loaded = runtimeFor(routingFile).loadRoutingConfig()
    assert.equal(loaded.websocket.enabled, false)
    assert.equal(loaded.codex.analytics.enabled, true)
    assert.equal(loaded.codex.upstream_transport, 'http')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('persistRoutingPatch replaces codex.model_mappings with the full table the panel sends', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-mappings-'))
  const routingFile = path.join(root, 'routing.json')
  const routingConfig = {
    concurrency: {},
    tiers: {},
    codex: { model_mappings: { 'codex-auto-review': 'gpt-6-sol', 'my-fast': 'gpt-6-luna' } },
  }
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))
  try {
    const runtime = persistHarness(root, routingFile, routingConfig)
    await runtime.persistRoutingPatch({
      codex: { model_mappings: { 'codex-auto-review': 'gpt-5.5', 'my-fast': 'gpt-6-luna', other: 'gpt-6-sol' } },
    })
    let saved = JSON.parse(fs.readFileSync(routingFile, 'utf8'))
    assert.deepEqual(saved.codex.model_mappings, {
      'codex-auto-review': 'gpt-5.5',
      'my-fast': 'gpt-6-luna',
      other: 'gpt-6-sol',
    })
    // Restoring the default removes the key; the default target comes back on normalize.
    await runtime.persistRoutingPatch({ codex: { model_mappings: { 'my-fast': 'gpt-6-luna' } } })
    saved = JSON.parse(fs.readFileSync(routingFile, 'utf8'))
    assert.deepEqual(saved.codex.model_mappings, { 'codex-auto-review': 'gpt-6-luna', 'my-fast': 'gpt-6-luna' })
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('persistRoutingPatch merges and normalizes batch_group and loadRoutingConfig normalizes persisted batch_group', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-batch-group-'))
  const routingFile = path.join(root, 'routing.json')
  const routingConfig = { concurrency: {}, tiers: {} }
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))
  try {
    const runtime = persistHarness(root, routingFile, routingConfig)
    await runtime.persistRoutingPatch({
      batch_group: { enabled: true, keys: ['k-1', '', 'k-2'], min: 2, max: 6, per_member_concurrency: 4 },
    })
    let saved = JSON.parse(fs.readFileSync(routingFile, 'utf8'))
    assert.deepEqual(saved.batch_group, {
      enabled: true,
      enabled_for_all: false,
      keys: ['k-1', 'k-2'],
      min: 2,
      max: 6,
      per_member_concurrency: 4,
      idle_ttl_s: 900,
      observe: false,
    })
    await runtime.persistRoutingPatch({ batch_group: { observe: true } })
    saved = JSON.parse(fs.readFileSync(routingFile, 'utf8'))
    assert.equal(saved.batch_group.enabled, true)
    assert.equal(saved.batch_group.observe, true)
    assert.deepEqual(saved.batch_group.keys, ['k-1', 'k-2'])

    fs.writeFileSync(
      routingFile,
      JSON.stringify({
        codex: { quota: { max_concurrency: 2 } },
        batch_group: { enabled: 1, min: -3, per_member_concurrency: 0 },
      }),
    )
    const loaded = runtimeFor(routingFile).loadRoutingConfig()
    assert.deepEqual(loaded.batch_group, {
      enabled: false,
      enabled_for_all: false,
      keys: [],
      min: 1,
      max: 0,
      per_member_concurrency: 3,
      idle_ttl_s: 900,
      observe: false,
    })
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('daily_session_gate: loadRoutingConfig normalizes, persistRoutingPatch deep-merges & reloads, PUT /api/panel/routing nudges telemetry & rolls back on error', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-dsg-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const routingFile = path.join(root, 'routing.json')
  fs.writeFileSync(
    routingFile,
    JSON.stringify({ concurrency: {}, tiers: {}, codex: { quota: { max_concurrency: 2 } } }),
  )

  // 1. loadRoutingConfig & buildRouting always expose normalized quota.daily_session_gate
  const loaded = runtimeFor(routingFile).loadRoutingConfig()
  assert.deepEqual(loaded.quota.daily_session_gate, {
    enabled: false,
    reset_timezone: 'UTC',
    tier_limits: { default: 0, pro: 0, max_5x: 0, max_20x: 0, team: 0, enterprise: 0 },
  })
  const built = await buildRouting({ routingConfig: {}, stickyRouter: { stats: () => ({}) } })
  assert.deepEqual(built.data.quota.daily_session_gate, loaded.quota.daily_session_gate)

  // 2. persistRoutingPatch deep-merges partial daily_session_gate patches and reloads dailySessionGate
  const testDb = await openTestDatabase({ prefix: 'routing_daily_gate' })
  t.after(() => testDb.close())
  const db = testDb.db
  let routingConfig = loaded
  const dailySessionGate = createDailySessionGate({ getRoutingConfig: () => routingConfig, db })
  const runtime = createRoutingRuntime({
    cfg: { paths: { project: root } },
    routingConfigPath: routingFile,
    routingConfig,
    dailySessionGate,
    stickyRouter: { reloadConfig() {} },
    accountQuota: {
      reloadConfig() {},
      applyTierConcurrency() {},
      applyTierRpm() {},
      repo: { get: () => null },
    },
    requestLog: { setConfig() {} },
  })

  await runtime.persistRoutingPatch({
    quota: { daily_session_gate: { enabled: true, tier_limits: { pro: 20 } } },
  })
  await runtime.persistRoutingPatch({
    quota: { daily_session_gate: { reset_timezone: 'Asia/Shanghai', tier_limits: { max_5x: 50 } } },
  })
  const saved = JSON.parse(fs.readFileSync(routingFile, 'utf8'))
  assert.deepEqual(saved.quota.daily_session_gate, {
    enabled: true,
    reset_timezone: 'Asia/Shanghai',
    tier_limits: { default: 0, pro: 20, max_5x: 50, max_20x: 0, team: 0, enterprise: 0 },
  })
  assert.deepEqual(dailySessionGate.getConfig(), saved.quota.daily_session_gate)

  // 3. PUT /api/panel/routing nudges pushTelemetryNow on success, and restores dailySessionGate on persist error
  let telemetryPushes = 0
  let shouldFail = false
  const reloadSnapshots = []
  const trackedGate = {
    reloadConfig(cfg) {
      reloadSnapshots.push(structuredClone(cfg?.quota?.daily_session_gate))
      dailySessionGate.reloadConfig(cfg)
    },
  }
  const panelCtx = {
    cfg: { paths: { project: root }, limits: { max_body_bytes: 8192 } },
    stickyRouter: { stats: () => ({}), reloadConfig() {} },
    accountQuota: { reloadConfig() {}, applyTierConcurrency() {}, applyTierRpm() {} },
    requestLog: { setConfig() {} },
    dailySessionGate: trackedGate,
    schedulerRuntime: {
      async pushTelemetryNow() {
        telemetryPushes += 1
        return { ok: true }
      },
    },
    async persistRoutingPatch(body) {
      if (shouldFail) {
        routingConfig.quota.daily_session_gate.enabled = false
        trackedGate.reloadConfig(routingConfig)
        throw new Error('disk_full')
      }
      return runtime.persistRoutingPatch(body)
    },
    requireAuth(req) {
      req.apiKeyKind = 'master'
      req.panelRole = 'admin'
      return true
    },
  }

  const callPut = async (body) => {
    const out = {}
    const handler = createPanelHandler({
      ...panelCtx,
      get routingConfig() {
        return routingConfig
      },
      set routingConfig(v) {
        routingConfig = v
      },
      readBody: async () => body,
      json(_res, status, payload) {
        out.status = status
        out.body = payload
        return true
      },
    })
    await handler({ method: 'PUT' }, {}, new URL('http://localhost/api/panel/routing'))
    return out
  }

  const okPut = await callPut({ quota: { daily_session_gate: { tier_limits: { team: 80 } } } })
  assert.equal(okPut.status, 200)
  assert.equal(telemetryPushes, 1)
  assert.equal(routingConfig.quota.daily_session_gate.tier_limits.team, 80)

  shouldFail = true
  const failPut = await callPut({ quota: { daily_session_gate: { enabled: false } } })
  assert.equal(failPut.status, 503)
  assert.equal(telemetryPushes, 2, 'rollback should also nudge scheduler telemetry')
  assert.equal(
    routingConfig.quota.daily_session_gate.enabled,
    true,
    'restoreRoutingRuntime must roll back routingConfig',
  )
  assert.equal(dailySessionGate.getConfig().enabled, true, 'restoreRoutingRuntime must roll back dailySessionGate')
  assert.equal(reloadSnapshots.at(-1)?.enabled, true)
})

test('PATCH /api/panel/vms/:id daily_session_limit override (null/0/N, Codex forbidden) and buildVmDetail daily_sessions & restriction_reason', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-vm-dsg-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })

  const claudeVm = {
    id: 'vm-claude-1',
    name: 'Claude Pro',
    status: 'running',
    schedulable: true,
    claude: {
      account_uuid: 'acc-pro-1',
      subscription_type: 'pro',
      has_access: true,
      has_refresh: true,
    },
    policy: { maxConcurrency: 2 },
  }
  const codexVm = {
    id: 'vm-codex-1',
    name: 'Codex Slot',
    platform: 'openai',
    family: 'codex',
    status: 'running',
    schedulable: true,
    codex: { has_token: true },
    policy: { maxConcurrency: 2 },
  }
  fs.writeFileSync(path.join(root, 'vms', 'vm-claude-1.json'), JSON.stringify(claudeVm))
  fs.writeFileSync(path.join(root, 'vms', 'vm-codex-1.json'), JSON.stringify(codexVm))

  const testDb = await openTestDatabase({ prefix: 'routing_daily_gate_detail' })
  t.after(() => testDb.close())
  const db = testDb.db

  const routingConfig = {
    quota: {
      daily_session_gate: {
        enabled: true,
        reset_timezone: 'UTC',
        tier_limits: { default: 0, pro: 1, max_5x: 5, max_20x: 10, team: 0, enterprise: 0 },
      },
    },
    tiers: {},
    concurrency: {},
  }
  const dailySessionGate = createDailySessionGate({ getRoutingConfig: () => routingConfig, db })
  dailySessionGate.hydrate()

  dailySessionGate.tryReserveNewSession({ vm: claudeVm, sessionId: 'sess-used-1', leaseToken: 'lt-used-1' })
  dailySessionGate.commitReservation('lt-used-1')

  const fakeAccountQuota = {
    config: routingConfig.quota,
    snapshot: () => ({ accounts: [], safety_ratio: 0.85, tiers: {} }),
    snapshotAsync: async () => ({ accounts: [], safety_ratio: 0.85, tiers: {} }),
    setVmQuotaOverride() {},
    repo: { get: () => null },
  }
  const routingRt = createRoutingRuntime({
    cfg: { paths: { project: root } },
    routingConfig,
    accountQuota: fakeAccountQuota,
    dailySessionGate,
  })

  // 1. Initial detail: capped at 1/1 -> restricted with daily_session_limit + reset_at_ms
  const initialDetail = await buildVmDetail({
    cfg: { paths: { project: root } },
    accountQuota: fakeAccountQuota,
    id: 'vm-claude-1',
    routingConfig,
    dailySessionGate,
    slotProcessStatus: () => ({ running: true }),
  })
  assert.equal(initialDetail.ok, true)
  const d0 = initialDetail.data.vm
  assert.equal(d0.quota_inherited.daily_session_limit, 1)
  assert.equal(d0.quota_policy.daily_session_limit, 1)
  assert.equal(d0.daily_sessions.used, 1)
  assert.equal(d0.daily_sessions.limit, 1)
  assert.equal(d0.daily_sessions.remaining, 0)
  assert.equal(d0.daily_sessions.blocked, true)
  assert.equal(d0.daily_sessions.tier_key, 'pro')
  assert.equal(d0.daily_sessions.source, 'tier')
  assert.equal(d0.availability_state, 'available')
  assert.equal(d0.restricted, true)
  assert.equal(d0.schedule_state, 'on')
  assert.ok(d0.restrict_reasons.includes('new_sessions_blocked'))
  assert.equal(d0.restriction_scope, 'new_session')
  assert.equal(d0.restriction_reason, 'daily_session_limit')
  assert.equal(d0.restriction_text, '今日新会话上限')
  assert.equal(d0.restriction_until, d0.daily_sessions.reset_at_ms)

  // Codex VM detail has daily_sessions === null
  const codexDetail = await buildVmDetail({
    cfg: { paths: { project: root } },
    accountQuota: fakeAccountQuota,
    id: 'vm-codex-1',
    routingConfig,
    dailySessionGate,
    slotProcessStatus: () => ({ running: true }),
  })
  assert.equal(codexDetail.data.vm.daily_sessions, null)

  // 2. PATCH /api/panel/vms/:id override 0 -> unlimited & unblocked, nudges telemetry
  let telemetryPushes = 0
  const callPatch = async (vmId, body) => {
    const out = {}
    const handler = createPanelHandler({
      cfg: { paths: { project: root }, limits: { max_body_bytes: 8192 } },
      routingConfig,
      accountQuota: fakeAccountQuota,
      stickyRouter: { stats: () => ({}) },
      dailySessionGate,
      schedulerRuntime: {
        async pushTelemetryNow() {
          telemetryPushes += 1
          return { ok: true }
        },
      },
      applyVmQuotaOverride: routingRt.applyVmQuotaOverride,
      readBody: async () => body,
      requireAuth(req) {
        req.apiKeyKind = 'master'
        req.panelRole = 'admin'
        return true
      },
      json(_res, status, payload) {
        out.status = status
        out.body = payload
        return true
      },
    })
    await handler({ method: 'PATCH' }, {}, new URL(`http://localhost/api/panel/vms/${vmId}`))
    return out
  }

  const patchZero = await callPatch('vm-claude-1', { quota_override: { daily_session_limit: 0 } })
  assert.equal(patchZero.status, 200)
  assert.equal(telemetryPushes, 1)
  assert.equal(patchZero.body.data.vm.quota_override.daily_session_limit, 0)
  assert.equal(patchZero.body.data.vm.quota_policy.daily_session_limit, 0)
  assert.equal(patchZero.body.data.vm.quota_inherited.daily_session_limit, 1)
  assert.equal(patchZero.body.data.vm.daily_sessions.active, false)
  assert.equal(patchZero.body.data.vm.daily_sessions.blocked, false)
  assert.equal(patchZero.body.data.vm.daily_sessions.source, 'override')
  assert.equal(patchZero.body.data.vm.schedule_state, 'on')

  // 3. PATCH override N=5 -> active cap 5, remaining 4, unblocked
  const patchFive = await callPatch('vm-claude-1', { quota_override: { daily_session_limit: 5 } })
  assert.equal(patchFive.status, 200)
  assert.equal(telemetryPushes, 2)
  assert.equal(patchFive.body.data.vm.quota_policy.daily_session_limit, 5)
  assert.equal(patchFive.body.data.vm.daily_sessions.limit, 5)
  assert.equal(patchFive.body.data.vm.daily_sessions.remaining, 4)
  assert.equal(patchFive.body.data.vm.daily_sessions.blocked, false)

  // 4. PATCH override null -> restores inherited Pro tier cap 1 -> restricted again
  const patchNull = await callPatch('vm-claude-1', { quota_override: { daily_session_limit: null } })
  assert.equal(patchNull.status, 200)
  assert.equal(telemetryPushes, 3)
  assert.equal(patchNull.body.data.vm.quota_override, null)
  assert.equal(patchNull.body.data.vm.quota_policy.daily_session_limit, 1)
  assert.equal(patchNull.body.data.vm.daily_sessions.blocked, true)
  assert.equal(patchNull.body.data.vm.restriction_reason, 'daily_session_limit')

  const setWindows = await callPatch('vm-codex-1', { quota_override: { limit_5h: 0.83 } })
  assert.equal(setWindows.status, 200)
  assert.deepEqual(setWindows.body.data.vm.quota_override, { limit_5h: 0.83 })
  assert.equal(setWindows.body.data.vm.openai_quota_policy.limit_5h, 0.83)
  const clearWindows = await callPatch('vm-codex-1', { quota_override: null })
  assert.equal(clearWindows.status, 200)
  assert.equal(clearWindows.body.data.vm.quota_override, null)
  assert.equal(clearWindows.body.data.vm.openai_quota_policy.limit_5h, clearWindows.body.data.vm.openai_quota_inherited.limit_5h)

  // 5. Codex VM rejects quota_override.daily_session_limit with 400 gpt_quota_override_forbidden
  const patchCodex = await callPatch('vm-codex-1', { quota_override: { daily_session_limit: 5 } })
  assert.equal(patchCodex.status, 400)
  assert.equal(patchCodex.body.error.code, 'gpt_quota_override_forbidden')
})

test('applyRoutingOpenAIQuota and legacy OpenAI migration read disk VM without persisting CodexRuntimeStore overlay (m2)', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-codex-overlay-'))
  const vmsDir = path.join(root, 'vms')
  const routingFile = path.join(root, 'routing.json')
  const vmFile = path.join(vmsDir, 'vm-codex-m2.json')
  fs.mkdirSync(vmsDir, { recursive: true })
  const diskVm = {
    id: 'vm-codex-m2',
    name: 'codex-m2',
    platform: 'openai',
    family: 'codex',
    codex_kernel: true,
    status: 'running',
    refresh_error: 'disk_refresh_err',
    codex: {
      email: 'disk@example.com',
      plan_type: 'plus',
      refresh_error: 'disk_refresh_err',
      refresh_error_at: '2026-01-01T00:00:00.000Z',
    },
    policy: { maxConcurrency: 2, maxRpm: 0, maxSessions: 0 },
  }
  fs.writeFileSync(vmFile, JSON.stringify(diskVm, null, 2))
  fs.writeFileSync(routingFile, JSON.stringify({ codex: {} }))

  const runtimeRecord = {
    vm_id: 'vm-codex-m2',
    email: 'runtime-overlay@example.com',
    plan_type: 'pro',
    refresh_error: null,
    refresh_error_at: null,
    extra: {
      codex_5h_used_percent: 42,
      codex_7d_used_percent: 15,
    },
    used_5h_pct: 42,
    used_7d_pct: 15,
    usage_updated_at: '2026-02-01T00:00:00.000Z',
    updated_at: '2026-02-01T00:00:00.000Z',
  }
  setActiveCodexRuntimeStore({
    mergeVm(vm) {
      return vm?.id === 'vm-codex-m2' ? mergeCodexRuntimeIntoVm(vm, runtimeRecord) : vm
    },
  })

  try {
    const runtime = createRoutingRuntime({
      cfg: { paths: { project: root } },
      routingConfigPath: routingFile,
      routingConfig: { codex: { quota: { max_concurrency: 5, max_rpm: 30, max_sessions: 4 } } },
    })

    // 1. Legacy migration via loadRoutingConfig (routing.json lacks codex.quota)
    runtime.loadRoutingConfig()
    let saved = JSON.parse(fs.readFileSync(vmFile, 'utf8'))
    assert.equal(saved.refresh_error, 'disk_refresh_err')
    assert.equal(saved.codex.refresh_error, 'disk_refresh_err')
    assert.equal(saved.codex.refresh_error_at, '2026-01-01T00:00:00.000Z')
    assert.equal(saved.codex.email, 'disk@example.com')
    assert.equal(saved.codex.plan_type, 'plus')
    assert.equal(saved.codex.usage, undefined)
    assert.equal(saved.codex.extra, undefined)

    // 2. applyRoutingOpenAIQuota updates policy without leaking runtime overlay into vm.json
    const applied = runtime.applyRoutingOpenAIQuota({ max_concurrency: 5, max_rpm: 30, max_sessions: 4 })
    assert.equal(applied.concurrency, 1)
    assert.equal(applied.rpm, 1)
    assert.equal(applied.sessions, 1)
    saved = JSON.parse(fs.readFileSync(vmFile, 'utf8'))
    assert.equal(saved.policy.maxConcurrency, 5)
    assert.equal(saved.policy.maxRpm, 30)
    assert.equal(saved.policy.maxSessions, 4)
    assert.equal(saved.refresh_error, 'disk_refresh_err')
    assert.equal(saved.codex.refresh_error, 'disk_refresh_err')
    assert.equal(saved.codex.refresh_error_at, '2026-01-01T00:00:00.000Z')
    assert.equal(saved.codex.email, 'disk@example.com')
    assert.equal(saved.codex.plan_type, 'plus')
    assert.equal(saved.codex.usage, undefined)
    assert.equal(saved.codex.extra, undefined)
  } finally {
    setActiveCodexRuntimeStore(null)
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('P4: persistRoutingPatch serializes concurrent patches in FIFO order and avoids mutating live routingConfig on failure', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'routing-p4-queue-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const routingFile = path.join(root, 'routing.json')
  const routingConfig = { sticky: { enabled: true }, gemini: { pool: { circuit_failure_threshold: 3 } } }
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))

  let releaseFirstGemini = null
  const firstGeminiGate = new Promise((resolve) => {
    releaseFirstGemini = resolve
  })
  const hostCalls = []

  const runtime = createRoutingRuntime({
    cfg: { paths: { project: root } },
    routingConfigPath: routingFile,
    routingConfig,
    stickyRouter: { reloadConfig() {} },
    accountQuota: { reloadConfig() {}, applyTierConcurrency() {}, applyTierRpm() {} },
    requestLog: { setConfig() {} },
    callGeminiHost: async (op, payload) => {
      hostCalls.push({ op, threshold: payload?.policy?.pool?.circuit_failure_threshold })
      if (hostCalls.length === 1) await firstGeminiGate
      return { shards_updated: 1, shards_total: 1 }
    },
  })

  // Launch two concurrent patches: first awaits callGeminiHost while second touches sticky
  const p1 = runtime.persistRoutingPatch({ gemini: { pool: { circuit_failure_threshold: 7 } } })
  const p2 = runtime.persistRoutingPatch({ sticky: { enabled: false } })
  await new Promise((r) => setTimeout(r, 15))
  // Second patch must still be queued behind first patch
  assert.equal(routingConfig.sticky.enabled, true, 'concurrent patch #2 must not interleave before patch #1 finishes')
  releaseFirstGemini()
  await Promise.all([p1, p2])

  // Both patches preserved cleanly on disk and in live routingConfig
  const saved = JSON.parse(fs.readFileSync(routingFile, 'utf8'))
  assert.equal(saved.gemini.pool.circuit_failure_threshold, 7)
  assert.equal(saved.sticky.enabled, false)
  assert.equal(routingConfig.gemini.pool.circuit_failure_threshold, 7)
  assert.equal(routingConfig.sticky.enabled, false)

  // Failed persistence (invalid path target = directory) must leave live routingConfig completely untouched
  const badDirPath = path.join(root, 'is-a-directory')
  fs.mkdirSync(badDirPath)
  const snapshotBefore = structuredClone(routingConfig)
  const failingRuntime = createRoutingRuntime({
    cfg: { paths: { project: root } },
    routingConfigPath: badDirPath,
    routingConfig,
    stickyRouter: { reloadConfig() {} },
    accountQuota: { reloadConfig() {}, applyTierConcurrency() {}, applyTierRpm() {} },
    requestLog: { setConfig() {} },
  })
  await assert.rejects(failingRuntime.persistRoutingPatch({ sticky: { enabled: true } }))
  assert.deepEqual(routingConfig, snapshotBefore, 'failed disk persist must not half-mutate ctx.routingConfig')

  // Production `setRoutingConfig` replacement branch (matches server.mjs:485) + queue recovery:
  // when queued patch #1 rejects, queued patch #2 must still run and atomically replace liveRef.
  const prodFile = path.join(root, 'routing-prod.json')
  let liveRef = { sticky: { enabled: true }, logging: { mode: 'normal', retain_days: 7 } }
  fs.writeFileSync(prodFile, JSON.stringify(liveRef))
  const initialRef = liveRef
  const prodRuntime = createRoutingRuntime({
    cfg: { paths: { project: root } },
    routingConfigPath: prodFile,
    getRoutingConfig: () => liveRef,
    setRoutingConfig: (next) => {
      liveRef = next
    },
    stickyRouter: { reloadConfig() {} },
    accountQuota: { reloadConfig() {}, applyTierConcurrency() {}, applyTierRpm() {} },
    requestLog: { setConfig() {} },
  })
  const badPatch = prodRuntime.persistRoutingPatch({ logging: { mode: 'invalid_mode' } })
  const goodPatch = prodRuntime.persistRoutingPatch({ sticky: { enabled: false } })
  await assert.rejects(badPatch, /logging\.mode/)
  await goodPatch
  assert.notEqual(liveRef, initialRef, 'setRoutingConfig branch must replace liveRef with new snapshot')
  assert.equal(liveRef.sticky.enabled, false, 'patch #2 must succeed after patch #1 rejects')
  assert.equal(liveRef.logging.mode, 'normal', 'rejected patch #1 must not leak into subsequent patch')
  assert.equal(JSON.parse(fs.readFileSync(prodFile, 'utf8')).sticky.enabled, false)
})

test('PG2: initPoolRuntime skips synchronous attemptsRepo.cleanup when DB engine is postgres', async (t) => {
  const { getDb } = await import('../../src/lib/db/database.mjs')
  const { AccountQuota } = await import('../../src/lib/pool/account-quota.mjs')
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'routing-pg2-init-'))
  fs.mkdirSync(path.join(root, 'vms'))
  const testDb = await openTestDatabase({ prefix: 'routing_pg2_init', global: true })
  const db = testDb.db
  const quota = new AccountQuota({ db })
  const origEngine = db.engine
  let attemptsCleanupRan = false
  const origPrepare = db.prepare.bind(db)
  db.prepare = (sql) => {
    const stmt = origPrepare(sql)
    if (String(sql).includes('DELETE FROM request_attempts WHERE started_at < ?')) {
      const origRun = stmt.run.bind(stmt)
      stmt.run = (...args) => {
        attemptsCleanupRan = true
        return origRun(...args)
      }
    }
    return stmt
  }
  const ctx = {
    cfg: { paths: { project: root } },
    routingConfig: { logging: { retain_days: 7 } },
    accountQuota: quota,
  }
  const runtime = createRoutingRuntime(ctx)
  t.after(async () => {
    db.engine = origEngine
    ctx.poolScheduler?.stopMaintenance()
    await ctx.poolScheduler?.maintenanceFlight
    await testDb.close()
    fs.rmSync(root, { recursive: true, force: true })
  })

  // Under PG engine: initPoolRuntime must NOT execute sync DELETE FROM request_attempts
  getDb().engine = 'postgres'
  runtime.initPoolRuntime()
  assert.equal(attemptsCleanupRan, false, 'PG mode must skip blocking startup attemptsRepo.cleanup')

  // Under SQLite engine: startup cleanup still runs
  getDb().engine = 'sqlite'
  runtime.initPoolRuntime()
  assert.equal(attemptsCleanupRan, true, 'SQLite mode retains startup attemptsRepo.cleanup')
})

test('issue #2201: PoolScheduler.startMaintenance defers initial tick and initPoolRuntime honors startMaintenance=false', async (t) => {
  const { getDb } = await import('../../src/lib/db/database.mjs')
  const { AccountQuota } = await import('../../src/lib/pool/account-quota.mjs')
  const { PoolScheduler } = await import('../../src/lib/pool/pool-scheduler.mjs')
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'routing-2201-maint-'))
  fs.mkdirSync(path.join(root, 'vms'))
  const testDb = await openTestDatabase({ prefix: 'routing_2201_maint', global: true })
  const db = testDb.db
  const quota = new AccountQuota({ db })
  const origEngine = db.engine
  const schedulers = []
  t.after(async () => {
    db.engine = origEngine
    for (const s of schedulers) {
      s?.stopMaintenance?.()
      await s?.maintenanceFlight
    }
    await testDb.close()
    fs.rmSync(root, { recursive: true, force: true })
  })

  // 1) Direct PoolScheduler with PG pool: startMaintenance() must NOT query synchronously;
  //    stopMaintenance() before the next tick cancels the kickoff cleanly.
  let cancelledQueries = 0
  const cancelledPgPool = {
    async query() {
      cancelledQueries += 1
      return { rows: [] }
    },
  }
  const cancelledPool = new PoolScheduler({
    projectRoot: root,
    accountQuota: quota,
    pgPool: cancelledPgPool,
    config: { worker_health_ttl_ms: 60_000 },
  })
  schedulers.push(cancelledPool)
  cancelledPool.startMaintenance()
  assert.equal(cancelledPool.maintenanceFlight, null, 'startMaintenance must not run maintain() synchronously')
  assert.equal(cancelledQueries, 0, 'startMaintenance must not query pgPool synchronously')
  cancelledPool.stopMaintenance()
  await new Promise((resolve) => setImmediate(resolve))
  assert.equal(cancelledQueries, 0, 'stopMaintenance must cancel pending setImmediate kickoff before it touches pgPool')

  // 2) When not stopped, the deferred initial tick executes on the next event-loop turn.
  let liveQueries = 0
  const livePgPool = {
    async query() {
      liveQueries += 1
      return { rows: [] }
    },
  }
  const livePool = new PoolScheduler({
    projectRoot: root,
    accountQuota: quota,
    pgPool: livePgPool,
    config: { worker_health_ttl_ms: 60_000 },
  })
  schedulers.push(livePool)
  livePool.startMaintenance()
  assert.equal(livePool.maintenanceFlight, null, 'initial tick must remain deferred on calling turn')
  assert.equal(liveQueries, 0, 'pgPool must remain untouched on calling turn')
  await new Promise((resolve) => setImmediate(resolve))
  await livePool.maintenanceFlight
  assert.ok(liveQueries > 0, 'deferred initial tick must execute PG maintenance on next turn')

  // 3) initPoolRuntime({ startMaintenance: false }) skips scheduling maintenance during boot;
  //    default initPoolRuntime() schedules maintenance with deferred initial tick.
  getDb().engine = 'postgres'
  const ctx = {
    cfg: { paths: { project: root } },
    routingConfig: { logging: { retain_days: 7 } },
    accountQuota: quota,
  }
  const runtime = createRoutingRuntime(ctx)
  runtime.initPoolRuntime({ startMaintenance: false })
  schedulers.push(ctx.poolScheduler)
  assert.equal(ctx.poolScheduler.maintenanceTimer, null, 'startMaintenance=false must not arm interval timer')
  assert.equal(ctx.poolScheduler.maintenanceKickoff, null, 'startMaintenance=false must not arm kickoff')
  assert.equal(ctx.poolScheduler.maintenanceFlight, null)

  runtime.initPoolRuntime()
  schedulers.push(ctx.poolScheduler)
  assert.ok(ctx.poolScheduler.maintenanceTimer, 'default initPoolRuntime must arm maintenance interval')
  assert.ok(ctx.poolScheduler.maintenanceKickoff, 'default initPoolRuntime must defer initial tick via kickoff')
  assert.equal(
    ctx.poolScheduler.maintenanceFlight,
    null,
    'default initPoolRuntime must not start maintain synchronously',
  )
})

test('issue #2201: server.mjs defers requestLog cleanup and pool maintenance into server.listen background activation', () => {
  const src = fs.readFileSync(new URL('../../src/server.mjs', import.meta.url), 'utf8')
  const listenIdx = src.indexOf('server.listen(cfg.port, cfg.host,')
  const bgIdx = src.indexOf("runAtActivation('background'", listenIdx)
  const endIdx = src.indexOf('const addr = server.address()', bgIdx)
  assert.ok(listenIdx > 0 && bgIdx > listenIdx && endIdx > bgIdx, 'server.listen background block must exist')
  const beforeListen = src.slice(0, listenIdx)
  const bgBlock = src.slice(bgIdx, endIdx)

  assert.equal(
    beforeListen.includes('requestLog.cleanup('),
    false,
    'requestLog.cleanup must not execute before server.listen',
  )
  assert.equal(
    beforeListen.includes('requestLog.startCleanupScheduler('),
    false,
    'requestLog.startCleanupScheduler must not execute before server.listen',
  )
  assert.ok(
    beforeListen.includes('initPoolRuntime({ startMaintenance: false })'),
    'top-level boot initPoolRuntime must defer pool maintenance until server.listen',
  )
  assert.ok(bgBlock.includes('requestLog.cleanup()'), 'background activation must run initial requestLog.cleanup()')
  assert.ok(
    bgBlock.includes('requestLog.startCleanupScheduler()'),
    'background activation must start requestLog cleanup scheduler',
  )
  assert.ok(
    bgBlock.includes('onLeaderStop(() => requestLog.stopCleanupScheduler())'),
    'background activation must stop requestLog cleanup scheduler on leader handover/shutdown',
  )
  assert.ok(
    bgBlock.includes('poolScheduler?.startMaintenance?.()'),
    'background activation must start poolScheduler maintenance after listen',
  )
  assert.ok(
    bgBlock.includes('onLeaderStop(() => poolScheduler?.stopMaintenance?.())'),
    'background activation must stop poolScheduler maintenance on leader handover/shutdown',
  )
})

test('persistRoutingPatch skips kernel/Gemini sync on notify-only patch and reports zero skipped on Codex-only kernel sync', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-notify-codex-'))
  const vms = path.join(root, 'vms')
  const routingFile = path.join(root, 'routing.json')
  fs.mkdirSync(vms, { recursive: true })
  fs.writeFileSync(
    path.join(vms, 'vm-codex-1.json'),
    JSON.stringify({ id: 'vm-codex-1', platform: 'openai', family: 'codex', codex: {} }),
  )
  fs.writeFileSync(
    path.join(vms, 'vm-codex-2.json'),
    JSON.stringify({ id: 'vm-codex-2', platform: 'openai', family: 'codex', codex: {} }),
  )
  const routingConfig = {
    compatibility: { cache_ttl: '1h', persona_preset: 'official_full' },
    concurrency: {},
    tiers: {},
  }
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))
  let geminiHostCalls = 0
  try {
    const runtime = createRoutingRuntime({
      cfg: { paths: { project: root } },
      routingConfigPath: routingFile,
      routingConfig,
      stickyRouter: { reloadConfig() {} },
      accountQuota: {
        reloadConfig() {},
        applyTierConcurrency() {},
        applyTierRpm() {},
        repo: { get: () => null },
      },
      requestLog: { setConfig() {} },
      callGeminiHost: async () => {
        geminiHostCalls += 1
        return { shards_updated: 2, shards_total: 2 }
      },
    })

    const notifyOnly = await runtime.persistRoutingPatch({ notify: { quota_scope: 'all' } })
    assert.equal(notifyOnly.kernel_persona, null)
    assert.equal(notifyOnly.gemini_sync, null)
    assert.equal(geminiHostCalls, 0)

    const compatOnCodexOnly = await runtime.persistRoutingPatch({ compatibility: { persona_preset: 'zero' } })
    assert.deepEqual(compatOnCodexOnly.kernel_persona, { updated: 0, skipped: 0 })
    assert.equal(compatOnCodexOnly.gemini_sync, null)
    assert.equal(geminiHostCalls, 0)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('credential_health: defaults enforce, loadRoutingConfig normalizes, persistRoutingPatch merges & rejects invalid modes', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-cred-health-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const routingFile = path.join(root, 'routing.json')
  const shipped = JSON.parse(fs.readFileSync(new URL('../../src/config/routing.json', import.meta.url), 'utf8'))
  assert.deepEqual(shipped.credential_health, { claude: 'enforce', codex: 'enforce', gemini: 'enforce' })

  fs.writeFileSync(
    routingFile,
    JSON.stringify({ concurrency: {}, tiers: {}, codex: { quota: { max_concurrency: 2 } } }),
  )
  const loaded = runtimeFor(routingFile).loadRoutingConfig()
  assert.deepEqual(loaded.credential_health, { claude: 'enforce', codex: 'enforce', gemini: 'enforce' })

  const built = await buildRouting({ routingConfig: {}, stickyRouter: { stats: () => ({}) } })
  assert.deepEqual(built.data.credential_health, { claude: 'enforce', codex: 'enforce', gemini: 'enforce' })

  const routingConfig = loaded
  const runtime = createRoutingRuntime({
    cfg: { paths: { project: root } },
    routingConfigPath: routingFile,
    routingConfig,
    stickyRouter: { reloadConfig() {} },
    accountQuota: { reloadConfig() {}, applyTierConcurrency() {}, applyTierRpm() {} },
    requestLog: { setConfig() {} },
  })

  await runtime.persistRoutingPatch({ credential_health: { gemini: 'shadow' } })
  assert.deepEqual(routingConfig.credential_health, { claude: 'enforce', codex: 'enforce', gemini: 'shadow' })
  assert.deepEqual(JSON.parse(fs.readFileSync(routingFile, 'utf8')).credential_health, {
    claude: 'enforce',
    codex: 'enforce',
    gemini: 'shadow',
  })

  const before = fs.readFileSync(routingFile, 'utf8')
  for (const bad of ['off', [], { unknown: 'off' }, { claude: 'bogus' }]) {
    await assert.rejects(runtime.persistRoutingPatch({ credential_health: bad }), {
      code: 'invalid_credential_health',
      status: 400,
    })
    assert.equal(fs.readFileSync(routingFile, 'utf8'), before)
  }
})
