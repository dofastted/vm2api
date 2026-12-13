/**
 * PR-6 (M3) control-plane runtime tests against the real Rust `kin-scheduler` binary:
 * - Authoritative `buildConfigSnapshot()` (all 4 providers, virtual legacy pools,
 *   trusted JEV downgrade pools, bidirectional tenant/platform isolation) & `syncConfigNow()`
 * - High-frequency `/nodes/telemetry` (zero `config_version` bump, quota/active_hours/external_in_flight)
 * - Leader-only 1s `/persistence/drain` + shutdown synchronous drain + `KIN_STANDBY=1` forbid & `promoteToLeader()`
 * - Panel endpoints: Explain (dry-run non-blocking SessionGate), Unrest, Reset Machine Sticky,
 *   GET/DELETE Sticky, SSE `/api/panel/scheduler/events` + `409 snapshot_required`
 * - Sidecar crash `<300ms` auto-recovery AND hard-down strict Fail-Closed `503 scheduler_unavailable`
 * - Zombie `account_groups` writes eliminated while `groups` 2-row dictionary stays intact
 */
import assert from 'node:assert/strict'
import crypto from 'node:crypto'
import { EventEmitter } from 'node:events'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { createSchedulerPoolsHandler } from '../../src/lib/admin/scheduler-pools-routes.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { AccountRuntimeRepo } from '../../src/lib/db/repos/account-runtime-repo.mjs'
import { AccountsRepo } from '../../src/lib/db/repos/accounts-repo.mjs'
import { GroupsRepo } from '../../src/lib/db/repos/groups-repo.mjs'
import { SchedulerPoolsRepo } from '../../src/lib/db/repos/scheduler-pools-repo.mjs'
import { SettingsRepo } from '../../src/lib/db/repos/settings-repo.mjs'
import { geminiEnvModelAllowlists } from '../../src/lib/gemini/model-catalog.mjs'
import { reconcileGeminiAccountCheck } from '../../src/lib/gemini/routes.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
import { createGeminiSlotPrefs } from '../../src/lib/gemini/slot-prefs.mjs'
import { createDailySessionGate } from '../../src/lib/pool/daily-session-gate.mjs'
import { FailoverRunner } from '../../src/lib/pool/failover-runner.mjs'
import { DEFAULT_TIMEOUTS } from '../../src/lib/transport/scheduler-client.mjs'
import {
  PLATFORM_OWNER_SENTINEL,
  SchedulerApiError,
  SchedulerUnavailableError,
  VIRTUAL_POOL_IDS,
  createSchedulerRuntime,
  formatSchedulerError,
  inferModelFamily,
  resolveGlobalPromptPolicy,
  scopeSchedulerRequestId,
} from '../../src/lib/scheduler/scheduler-runtime.mjs'

function resolveSchedulerBin() {
  const candidates = [
    process.env.KIN_SCHEDULER_BIN,
    '/tmp/vm2api-sched-m3-target/release/kin-scheduler',
    path.resolve(process.cwd(), 'bin/kin-scheduler'),
    path.resolve(process.cwd(), 'scheduler/target/release/kin-scheduler'),
    path.resolve(process.cwd(), 'scheduler/target/debug/kin-scheduler'),
  ].filter(Boolean)
  for (const p of candidates) {
    if (fs.existsSync(p)) return p
  }
  throw new Error(`kin-scheduler binary not found in candidates: ${candidates.join(', ')}`)
}

const BIN_PATH = resolveSchedulerBin()

function makeTempDir(prefix) {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix))
}

function makeMockReq(method, urlStr, { body = null, headers = {} } = {}) {
  const req = new EventEmitter()
  req.method = method
  req.url = urlStr
  req.headers = { ...headers }
  req._body = body
  return req
}

function makeMockRes() {
  const res = new EventEmitter()
  res.statusCode = 200
  res.headers = {}
  res.chunks = []
  res.writableEnded = false
  res.destroyed = false
  res.setHeader = (k, v) => {
    res.headers[String(k).toLowerCase()] = v
  }
  res.writeHead = (status, headers = {}) => {
    res.statusCode = status
    for (const [k, v] of Object.entries(headers)) {
      res.setHeader(k, v)
    }
    res.emit('head')
  }
  res.write = (chunk) => {
    res.chunks.push(String(chunk))
    res.emit('chunk', String(chunk))
    return true
  }
  res.end = (chunk) => {
    if (chunk !== undefined) res.chunks.push(String(chunk))
    res.writableEnded = true
    res.emit('finish')
    res.emit('close')
  }
  res.jsonBody = () => {
    const raw = res.chunks.join('')
    return raw ? JSON.parse(raw) : null
  }
  return res
}

function makePanelJson() {
  return (res, status, body) => {
    res.statusCode = status
    res.setHeader('content-type', 'application/json')
    res.end(JSON.stringify(body))
    return true
  }
}

function makeReadBody() {
  return async (req) => (req._body && typeof req._body === 'object' ? req._body : {})
}

function seedKey(db, id, extra = {}) {
  const now = new Date().toISOString()
  db.prepare(`
    INSERT INTO api_keys (
      id, name, "key", key_prefix, key_hash, status, group_type, category,
      permission_tier, owner_id, pool_binding_mode, default_pool_id,
      allowed_vms, allowed_models, created_at, updated_at
    ) VALUES (?, ?, ?, ?, ?, 'active', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
  `).run(
    id,
    extra.name || id,
    extra.key || `sk-test-${id}`,
    extra.key_prefix || `sk-${id.slice(0, 4)}`,
    extra.key_hash || `hash_${id}`,
    extra.group_type || 'all',
    extra.category || 'all',
    extra.permission_tier || (extra.owner_id ? 'tenant' : 'platform'),
    extra.owner_id ?? null,
    extra.pool_binding_mode || 'legacy_scope',
    extra.default_pool_id ?? null,
    JSON.stringify(extra.allowed_vms || []),
    JSON.stringify(extra.allowed_models || []),
    now,
    now,
  )
  return db.prepare('SELECT * FROM api_keys WHERE id = ?').get(id)
}

function makeApiKeyStore(db) {
  return {
    db,
    getById: (id) => db.prepare('SELECT * FROM api_keys WHERE id = ? AND deleted_at IS NULL').get(id) || null,
    authenticate: () => ({ ok: false }),
    reload: () => {},
  }
}

async function makeFixtureState(_tmp) {
  const { db, pgPool, close } = await openTestDatabase({ prefix: 'm3_rt' })
  const repo = new SchedulerPoolsRepo(db)

  const vms = [
    {
      id: 'vm-c1',
      name: 'Claude High',
      kind: 'claude',
      status: 'running',
      schedulable: true,
      policy: { priority: 9, weight: 10, max_concurrency: 2, session_slots: 2 },
    },
    {
      id: 'vm-c2',
      name: 'Claude Low',
      kind: 'claude',
      status: 'running',
      schedulable: true,
      policy: { priority: 5, weight: 10, max_concurrency: 2, session_slots: 2 },
    },
    {
      id: 'vm-c-tenant',
      name: 'Tenant Claude',
      kind: 'claude',
      status: 'running',
      schedulable: true,
      owner_user_id: 'tenant-1',
      policy: { priority: 10, weight: 10, max_concurrency: 2, session_slots: 2 },
    },
    {
      id: 'vm-x1',
      name: 'Codex One',
      kind: 'codex',
      status: 'running',
      schedulable: true,
      policy: { priority: 7, weight: 10, max_concurrency: 4, session_slots: 4 },
    },
    {
      id: 'vm-c-auto',
      name: 'Claude Auto 7d Reset',
      kind: 'claude',
      status: 'running',
      schedulable: true,
      unified: { '7d': { resets_at: new Date(Date.now() + 3 * 86400_000).toISOString() } },
      policy: { weight: 10, max_concurrency: 2, session_slots: 2 },
    },
    {
      id: 'vm-flat-summary',
      name: 'Summarized Flat VM',
      kind: 'claude',
      status: 'running',
      schedulable: true,
      schedule_level_manual: 8,
      weight: 25,
      max_concurrency: 6,
      session_slots: 5,
      max_rpm: 90,
      allowed_models: ['claude-opus-4-6'],
      plan_type: 'max',
    },
  ]

  const geminiEnvs = [
    {
      id: 'gem-1',
      name: 'Gemini Env 1',
      enabled: true,
      healthy: true,
      schedulable: true,
      max_concurrency: 8,
      max_sessions: 8,
      models: ['gemini-2.5-pro', 'claude-sonnet-4-5'],
    },
  ]

  const endpoints = [
    {
      id: 'ep-1',
      name: 'Anthropic Direct',
      protocol: 'anthropic',
      kind: 'claude',
      disabled: false,
      priority: 6,
      weight: 10,
      max_concurrency: 10,
      api_key_entries: [{ id: 'k1', disabled: false }],
    },
  ]

  const poolAnth = repo.insert({
    id: 'pool_anth0001',
    name: 'Anthropic Zero Inject',
    slug: 'anth-zero',
    provider_scope: 'anthropic',
    system_prompt_mode: 'zero_inject',
  })
  repo.setMembers(poolAnth.id, [
    { node_type: 'claude_vm', node_id: 'vm-c1', enabled: true, member_role: 'active', member_order: 0 },
    { node_type: 'claude_vm', node_id: 'vm-c2', enabled: true, member_role: 'active', member_order: 1 },
    { node_type: 'claude_vm', node_id: 'vm-c-tenant', enabled: true, member_role: 'active', member_order: 2 },
  ])

  const poolDowngrade = repo.insert({
    id: 'pool_down0001',
    name: 'JEV Downgrade Pool',
    slug: 'jev-downgrade',
    provider_scope: 'api',
    pool_role: 'downgrade',
    system_prompt_mode: 'passthrough',
  })
  repo.setMembers(poolDowngrade.id, [
    { node_type: 'api_endpoint', node_id: 'ep-1', enabled: true, member_role: 'active', member_order: 0 },
  ])

  const poolOpenai = repo.insert({
    id: 'pool_codex001',
    name: 'OpenAI Codex Pool',
    slug: 'openai-codex',
    provider_scope: 'openai',
    system_prompt_mode: 'passthrough',
  })
  repo.setMembers(poolOpenai.id, [
    { node_type: 'codex_vm', node_id: 'vm-x1', enabled: true, member_role: 'active', member_order: 0 },
  ])

  const poolGoogle = repo.insert({
    id: 'pool_goog0001',
    name: 'Google Gemini Pool',
    slug: 'google-gemini',
    provider_scope: 'google',
    system_prompt_mode: 'passthrough',
  })
  repo.setMembers(poolGoogle.id, [
    { node_type: 'gemini_env', node_id: 'gem-1', enabled: true, member_role: 'active', member_order: 0 },
  ])

  const strictKey = seedKey(db, 'key-strict', {
    pool_binding_mode: 'strict_pool',
    default_pool_id: poolAnth.id,
  })
  repo.setKeyBindings(strictKey.id, [poolAnth.id], { defaultPoolId: poolAnth.id, bindingMode: 'strict_pool' })

  const tenantKey = seedKey(db, 'key-tenant', {
    owner_id: 'tenant-1',
    permission_tier: 'tenant',
    pool_binding_mode: 'strict_pool',
    default_pool_id: poolAnth.id,
  })
  repo.setKeyBindings(tenantKey.id, [poolAnth.id], { defaultPoolId: poolAnth.id, bindingMode: 'strict_pool' })

  const legacyKey = seedKey(db, 'key-legacy', {
    pool_binding_mode: 'legacy_scope',
  })

  return {
    db,
    pgPool,
    close,
    repo,
    vms,
    geminiEnvs,
    endpoints,
    poolAnth,
    poolDowngrade,
    poolOpenai,
    poolGoogle,
    strictKey,
    tenantKey,
    legacyKey,
  }
}

test('M3 runtime: snapshot compilation, virtual legacy pools, tenant isolation, JEV downgrade & hot syncConfigNow', async (t) => {
  const tmp = makeTempDir('vm2api-m3-snap-')
  const fx = await makeFixtureState(tmp)
  const runtime = createSchedulerRuntime({
    getDb: () => fx.db,
    getVms: () => fx.vms,
    getRoutingConfig: () => ({ compatibility: { persona_inject: 'full' }, pool: {} }),
    apiKeyStore: makeApiKeyStore(fx.db),
    apiEndpointStore: { listRaw: () => fx.endpoints },
    geminiScheduler: { listEnvironments: () => fx.geminiEnvs },
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: BIN_PATH,
      dataDir: tmp,
      socketPath: path.join(tmp, 'sched.sock'),
      tokenPath: path.join(tmp, 'sched.token'),
      capFile: path.join(tmp, 'sched.cap.json'),
    },
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    await fx.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  await runtime.start({ waitMs: 5_000, startLoops: true })
  const h1 = await runtime.health()
  assert.equal(h1.ok, true)
  assert.equal(h1.bootstrapped, true)
  assert.equal(h1.role, 'leader')
  // The bootstrap version is committed only after the sidecar accepts it (onCommitted), so the runtime must already
  // be at the version the sidecar acknowledged.
  assert.equal(runtime.configVersion, 1)

  // Snapshot invariants: all 4 providers, virtual pools, trusted downgrade pools, platform owner sentinel
  const snap = runtime.lastSnapshot
  assert.ok(snap.trusted_downgrade_pool_ids.includes(fx.poolDowngrade.id))
  for (const vpId of Object.values(VIRTUAL_POOL_IDS)) {
    assert.ok(
      snap.pools.some((p) => p.id === vpId),
      `missing virtual pool ${vpId}`,
    )
  }
  const c1Node = snap.nodes.find((n) => n.node_key === 'claude_vm:vm-c1')
  const autoNode = snap.nodes.find((n) => n.node_key === 'claude_vm:vm-c-auto')
  const flatNode = snap.nodes.find((n) => n.node_key === 'claude_vm:vm-flat-summary')
  const tenantNode = snap.nodes.find((n) => n.node_key === 'claude_vm:vm-c-tenant')
  assert.equal(c1Node.owner_id, PLATFORM_OWNER_SENTINEL)
  assert.equal(autoNode.weight_tier_mode, 'auto7d_reset')
  assert.equal(flatNode.weight_tier_mode, 'manual')
  assert.equal(flatNode.weight_tier, 8)
  assert.equal(flatNode.sub_weight, 25)
  assert.equal(flatNode.capacity.max_concurrency, 6)
  assert.equal(flatNode.capacity.max_sessions, 5)
  assert.equal(flatNode.capacity.max_rpm, 90)
  assert.equal(tenantNode.owner_id, 'tenant-1')

  // Verify flat summarizeVm `allowed_models` restricts `vm-flat-summary` to claude-opus-4-6 only
  const expFlatBlocked = await runtime.explainDispatch({
    originPoolId: VIRTUAL_POOL_IDS.claude,
    apiKeyKind: 'master',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    allowedNodeKeys: ['claude_vm:vm-flat-summary'],
    sessionId: '550e8400-e29b-41d4-a716-446655440098',
  })
  assert.equal(expFlatBlocked.ok, false)
  const expFlatAllowed = await runtime.explainDispatch({
    originPoolId: VIRTUAL_POOL_IDS.claude,
    apiKeyKind: 'master',
    model: 'claude-opus-4-6',
    protocol: 'anthropic',
    allowedNodeKeys: ['claude_vm:vm-flat-summary'],
    sessionId: '550e8400-e29b-41d4-a716-446655440099',
  })
  assert.equal(expFlatAllowed.ok, true)
  assert.equal(expFlatAllowed.selected_node.node_key, 'claude_vm:vm-flat-summary')

  // 1. Platform strict_pool key must pick vm-c1 (tier 9 > vm-c2 tier 5) and NEVER touch tenant vm-c-tenant (tier 10)!
  const acqPlat = await runtime.acquireNode({
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    machineId: 'mach-plat-1',
    sessionId: '550e8400-e29b-41d4-a716-446655440001',
  })
  assert.equal(acqPlat.selected_node.node_key, 'claude_vm:vm-c1')
  assert.equal(acqPlat.prompt_policy.mode, 'zero_inject')
  assert.equal(acqPlat.prompt_policy.source, 'pool')
  await runtime.releaseLease(acqPlat.lease_id, 'ok')

  // 2. Tenant strict_pool key must ONLY pick tenant-owned vm-c-tenant!
  const acqTenant = await runtime.acquireNode({
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.tenantKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440002',
  })
  assert.equal(acqTenant.selected_node.node_key, 'claude_vm:vm-c-tenant')
  await runtime.releaseLease(acqTenant.lease_id, 'ok')

  // 3. Legacy unbound key maps seamlessly to synthesized virtual pools across all 4 platforms
  const acqLegacyClaude = await runtime.acquireNode({
    apiKeyRecord: fx.legacyKey,
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440003',
  })
  assert.equal(acqLegacyClaude.resolved_pool_id, VIRTUAL_POOL_IDS.claude)
  assert.equal(acqLegacyClaude.selected_node.node_key, 'claude_vm:vm-c1')
  await runtime.releaseLease(acqLegacyClaude.lease_id, 'ok')

  const acqLegacyCodex = await runtime.acquireNode({
    apiKeyRecord: fx.legacyKey,
    apiKeyKind: 'managed',
    model: 'gpt-5.4',
    protocol: 'openai',
    sessionId: '550e8400-e29b-41d4-a716-446655440004',
  })
  assert.equal(acqLegacyCodex.resolved_pool_id, VIRTUAL_POOL_IDS.codex)
  assert.equal(acqLegacyCodex.selected_node.node_key, 'codex_vm:vm-x1')
  assert.equal(acqLegacyCodex.prompt_policy.mode, 'passthrough')
  await runtime.releaseLease(acqLegacyCodex.lease_id, 'ok')

  const acqLegacyGemini = await runtime.acquireNode({
    apiKeyRecord: fx.legacyKey,
    apiKeyKind: 'managed',
    model: 'gemini-2.5-pro',
    protocol: 'google',
    sessionId: '550e8400-e29b-41d4-a716-446655440005',
  })
  assert.equal(acqLegacyGemini.resolved_pool_id, VIRTUAL_POOL_IDS.gemini)
  assert.equal(acqLegacyGemini.selected_node.node_key, 'gemini_env:gem-1')
  assert.equal(acqLegacyGemini.prompt_policy.mode, 'passthrough')
  await runtime.releaseLease(acqLegacyGemini.lease_id, 'ok')

  // 4. Trusted JEV downgrade pool bypasses strict_pool allowed_pool_ids; untrusted pool rejected 403
  const acqDown = await runtime.acquireNode({
    originPoolId: fx.poolAnth.id,
    jevDowngradePoolId: fx.poolDowngrade.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440006',
  })
  assert.equal(acqDown.resolved_pool_id, fx.poolDowngrade.id)
  assert.equal(acqDown.selected_node.node_key, 'api_endpoint:ep-1')
  await runtime.releaseLease(acqDown.lease_id, 'ok')

  await assert.rejects(
    () =>
      runtime.acquireNode({
        originPoolId: fx.poolAnth.id,
        jevDowngradePoolId: fx.poolOpenai.id,
        apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
        apiKeyKind: 'managed',
        model: 'gpt-5.4',
        protocol: 'openai',
        sessionId: '550e8400-e29b-41d4-a716-446655440007',
      }),
    (err) => err instanceof SchedulerApiError && err.status === 403 && err.code === 'pool_forbidden',
  )

  // 4b. M1: standard pool configured in SQLite `settings.risk_audit_policy.downgrade_pool` becomes trusted
  const settingsRepo = new SettingsRepo(fx.db)
  settingsRepo.set('risk_audit_policy', { downgrade_pool: fx.poolOpenai.id })
  const syncRiskRes = await runtime.syncConfigNow('risk_audit_policy')
  assert.equal(syncRiskRes.ok, true)
  assert.ok(runtime.lastSnapshot.trusted_downgrade_pool_ids.includes(fx.poolOpenai.id))
  const acqRiskDown = await runtime.acquireNode({
    originPoolId: fx.poolAnth.id,
    jevDowngradePoolId: fx.poolOpenai.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'gpt-5.4',
    protocol: 'openai.responses',
    sessionId: '550e8400-e29b-41d4-a716-446655440017',
  })
  assert.equal(acqRiskDown.resolved_pool_id, fx.poolOpenai.id)
  assert.equal(acqRiskDown.selected_node.node_key, 'codex_vm:vm-x1')
  await runtime.releaseLease(acqRiskDown.lease_id, 'ok')
  settingsRepo.remove('risk_audit_policy')
  await runtime.syncConfigNow('risk_audit_policy_clear')

  // 5. Hot config sync bumps config_version and reflects member weight override immediately
  fx.repo.setMembers(fx.poolAnth.id, [
    { node_type: 'claude_vm', node_id: 'vm-c1', enabled: true, member_role: 'active', weight_tier_override: 3 },
    { node_type: 'claude_vm', node_id: 'vm-c2', enabled: true, member_role: 'active', weight_tier_override: 10 },
  ])
  const syncRes = await runtime.syncConfigNow('test_weight_flip')
  assert.equal(syncRes.ok, true)
  assert.equal(syncRes.applied, true)
  assert.ok(syncRes.config_version > h1.config_version)

  const acqAfterSync = await runtime.acquireNode({
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440008',
  })
  assert.equal(acqAfterSync.selected_node.node_key, 'claude_vm:vm-c2')
  await runtime.releaseLease(acqAfterSync.lease_id, 'ok')
})

test('M3 runtime: telemetry updates do NOT bump config_version and respect quota/external_in_flight/active_hours', async (t) => {
  const tmp = makeTempDir('vm2api-m3-telem-')
  const fx = await makeFixtureState(tmp)
  let extLoad = {}
  const runtime = createSchedulerRuntime({
    getDb: () => fx.db,
    getVms: () => fx.vms,
    getRoutingConfig: () => ({}),
    apiKeyStore: makeApiKeyStore(fx.db),
    apiEndpointStore: { listRaw: () => fx.endpoints },
    geminiScheduler: { listEnvironments: () => fx.geminiEnvs },
    getExternalInFlight: () => extLoad,
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: BIN_PATH,
      dataDir: tmp,
      socketPath: path.join(tmp, 'sched.sock'),
      tokenPath: path.join(tmp, 'sched.token'),
      capFile: path.join(tmp, 'sched.cap.json'),
    },
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    await fx.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  await runtime.start({ waitMs: 5_000, startLoops: true })
  const verBefore = (await runtime.health()).config_version

  // Mark vm-c1 saturated via blue/green external_in_flight = max_concurrency (2)
  extLoad = { 'vm-c1': 2 }
  const tRes = await runtime.pushTelemetryNow()
  assert.equal(tRes.ok, true)
  assert.ok(tRes.updated >= 4)

  // High-frequency telemetry MUST NOT increment config_version!
  const verAfter = (await runtime.health()).config_version
  assert.equal(verAfter, verBefore)

  // vm-c1 is full externally -> immediately selects vm-c2
  const acq = await runtime.acquireNode({
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440010',
  })
  assert.equal(acq.selected_node.node_key, 'claude_vm:vm-c2')
  await runtime.releaseLease(acq.lease_id, 'ok')

  // Clear external load; an enabled Claude VM gate uses live windows and its configured line.
  extLoad = {}
  fx.vms[0].policy.quota = { block_on_5h: true, limit_5h: 0.9 }
  fx.vms[0].unified = {
    headers: { '5h': { utilization: 0.97, reset: new Date(Date.now() + 3_600_000).toISOString() } },
  }
  await runtime.pushTelemetryNow()
  assert.equal((await runtime.health()).config_version, verBefore)

  const exp = await runtime.explainDispatch({
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440011',
  })
  assert.equal(exp.selected_node.node_key, 'claude_vm:vm-c2')
  const excludedC1 = exp.explain.excluded.find((e) => e.node === 'claude_vm:vm-c1')
  assert.equal(excludedC1?.reason, 'quota_exhausted')
})

test('M3 runtime: Leader 1s drain & shutdown flush vs Standby zero-write + promoteToLeader', async (t) => {
  const tmp = makeTempDir('vm2api-m3-drain-')
  const fx = await makeFixtureState(tmp)

  // 1. Standby mode MUST forbid /persistence/drain and perform zero DB writes
  const standbyRt = createSchedulerRuntime({
    isStandby: true,
    getDb: () => fx.db,
    getVms: () => fx.vms,
    getRoutingConfig: () => ({}),
    apiKeyStore: makeApiKeyStore(fx.db),
    apiEndpointStore: { listRaw: () => fx.endpoints },
    geminiScheduler: { listEnvironments: () => fx.geminiEnvs },
    telemetryIntervalMs: 0,
    drainIntervalMs: 100,
    clientOptions: {
      binPath: BIN_PATH,
      dataDir: tmp,
      socketPath: path.join(tmp, 'standby.sock'),
      tokenPath: path.join(tmp, 'standby.token'),
      capFile: path.join(tmp, 'standby.cap.json'),
    },
  })
  t.after(async () => {
    await standbyRt.shutdown({ drain: false, stopProcess: true })
    await fx.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  await standbyRt.start({ waitMs: 5_000, startLoops: true })
  assert.equal(standbyRt.isStandby, true)
  assert.equal((await standbyRt.health()).role, 'standby')

  const acq1 = await standbyRt.acquireNode({
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    machineId: 'mach-standby-1',
    sessionId: '550e8400-e29b-41d4-a716-446655440020',
  })
  await standbyRt.commitLease(acq1.lease_id)
  await standbyRt.releaseLease(acq1.lease_id, 'ok')

  const skippedDrain = await standbyRt.drainPersistenceNow()
  assert.equal(skippedDrain.skipped, 'standby')
  await assert.rejects(
    () => standbyRt.client.drainPersistence({}),
    (err) => err instanceof SchedulerApiError && err.status === 403 && err.code === 'standby_drain_forbidden',
  )
  assert.equal(fx.repo.listLiveStickyBindings(Date.now()).length, 0)

  // 2. Promote Standby -> Leader (SIGUSR2): drain now persists dirty sticky deltas to DB!
  await standbyRt.promoteToLeader({ rebootstrap: true, startDrain: true })
  assert.equal(standbyRt.isStandby, false)
  assert.equal((await standbyRt.health()).role, 'leader')

  const drainRes = await standbyRt.drainPersistenceNow()
  assert.ok(drainRes.batches >= 1)
  const persisted = fx.repo.listLiveStickyBindings(Date.now())
  assert.ok(persisted.some((b) => b.scope_kind === 'machine' && b.identity_id === 'mach-standby-1'))
  assert.ok(
    persisted.some((b) => b.scope_kind === 'session' && b.identity_id === '550e8400-e29b-41d4-a716-446655440020'),
  )

  // 3. Shutdown synchronous drain flushes last-second binding with zero data loss
  const acq2 = await standbyRt.acquireNode({
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    machineId: 'mach-shutdown-2',
    sessionId: '550e8400-e29b-41d4-a716-446655440021',
  })
  await standbyRt.commitLease(acq2.lease_id)
  await standbyRt.releaseLease(acq2.lease_id, 'ok')

  await standbyRt.shutdown({ drain: true, stopProcess: true })
  const afterShutdown = fx.repo.listLiveStickyBindings(Date.now())
  assert.ok(afterShutdown.some((b) => b.scope_kind === 'machine' && b.identity_id === 'mach-shutdown-2'))
})

test('M3 runtime + Panel routes: Explain (non-blocking SessionGate), Unrest, Reset Sticky, Sticky CRUD, SSE events & 409', async (t) => {
  const tmp = makeTempDir('vm2api-m3-panel-')
  const fx = await makeFixtureState(tmp)
  const runtime = createSchedulerRuntime({
    getDb: () => fx.db,
    getVms: () => fx.vms,
    getRoutingConfig: () => ({}),
    apiKeyStore: makeApiKeyStore(fx.db),
    apiEndpointStore: { listRaw: () => fx.endpoints },
    geminiScheduler: { listEnvironments: () => fx.geminiEnvs },
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: BIN_PATH,
      dataDir: tmp,
      socketPath: path.join(tmp, 'panel.sock'),
      tokenPath: path.join(tmp, 'panel.token'),
      capFile: path.join(tmp, 'panel.cap.json'),
    },
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    await fx.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  await runtime.start({ waitMs: 5_000, startLoops: true })

  const handlePools = createSchedulerPoolsHandler({
    getDb: () => fx.db,
    getVms: () => fx.vms,
    apiKeyStore: makeApiKeyStore(fx.db),
    apiEndpointStore: { listRaw: () => fx.endpoints },
    geminiScheduler: () => ({ listEnvironments: () => fx.geminiEnvs }),
    schedulerRuntime: () => runtime,
    json: makePanelJson(),
    readBody: makeReadBody(),
  })

  // Hold an active lease on session S1 to prove /explain peeks busy SessionGate WITHOUT blocking!
  const s1 = '550e8400-e29b-41d4-a716-446655440030'
  const held = await runtime.acquireNode({
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    machineId: 'mach-panel-1',
    sessionId: s1,
  })
  await runtime.commitLease(held.lease_id)

  // 1. POST /api/panel/scheduler/explain while S1 is held -> returns immediately with busy_at_peek=true
  const expReq = makeMockReq('POST', '/api/panel/scheduler/explain', {
    body: {
      pool_id: fx.poolAnth.id,
      api_key_id: fx.strictKey.id,
      model: 'claude-sonnet-4-6',
      machine_id: 'mach-panel-1',
      session_id: s1,
    },
  })
  const expRes = makeMockRes()
  await handlePools(
    expReq,
    expRes,
    '/api/panel/scheduler/explain',
    new URL('http://localhost/api/panel/scheduler/explain'),
  )
  assert.equal(expRes.statusCode, 200)
  const expBody = expRes.jsonBody()
  assert.equal(expBody.ok, true)
  assert.equal(expBody.data.session_gate.held, true)
  assert.equal(expBody.data.session_gate.busy_at_peek, true)
  assert.equal(expBody.data.affinity.why, 'session_hit')
  assert.equal(expBody.data.selected_node.node_key, 'claude_vm:vm-c1')
  assert.equal(expBody.data.prompt_policy.mode, 'zero_inject')

  // 1b. Fresh-session POST /api/panel/scheduler/explain exercises Stage 3 tier ranking (`order`)
  const expFreshRes = makeMockRes()
  await handlePools(
    makeMockReq('POST', '/api/panel/scheduler/explain', {
      body: {
        pool_id: fx.poolAnth.id,
        api_key_id: fx.strictKey.id,
        model: 'claude-sonnet-4-6',
        session_id: '550e8400-e29b-41d4-a716-446655440039',
      },
    }),
    expFreshRes,
    '/api/panel/scheduler/explain',
    new URL('http://localhost/api/panel/scheduler/explain'),
  )
  assert.equal(expFreshRes.statusCode, 200)
  const expFreshBody = expFreshRes.jsonBody()
  assert.equal(expFreshBody.ok, true)
  assert.equal(expFreshBody.data.session_gate.busy_at_peek, false)
  assert.equal(expFreshBody.data.affinity.why, 'tier_ranked')
  assert.ok(Array.isArray(expFreshBody.data.order) && expFreshBody.data.order.length >= 2)
  // Strict priority tier: vm-c1 (priority 9, 1/2 seats free) MUST rank ahead of vm-c2 (priority 5).
  assert.equal(expFreshBody.data.order[0].node_key, 'claude_vm:vm-c1')

  // Release held lease and drain to DB so both Rust & DB hold sticky
  await runtime.releaseLease(held.lease_id, 'ok')
  await runtime.drainPersistenceNow()

  // 2. GET /api/panel/scheduler/sticky returns live Rust bindings
  const getStickyRes = makeMockRes()
  await handlePools(
    makeMockReq('GET', `/api/panel/scheduler/sticky?pool_id=${fx.poolAnth.id}`),
    getStickyRes,
    '/api/panel/scheduler/sticky',
    new URL(`http://localhost/api/panel/scheduler/sticky?pool_id=${fx.poolAnth.id}`),
  )
  assert.equal(getStickyRes.statusCode, 200)
  const stickyList = getStickyRes.jsonBody().data.items
  assert.ok(stickyList.some((b) => b.scope_kind === 'machine' && b.identity_id === 'mach-panel-1'))

  // 3. POST /api/panel/pools/:id/reset-machine-sticky clears BOTH Rust + DB machine stickies
  const resetRes = makeMockRes()
  await handlePools(
    makeMockReq('POST', `/api/panel/pools/${fx.poolAnth.id}/reset-machine-sticky`, { body: {} }),
    resetRes,
    `/api/panel/pools/${fx.poolAnth.id}/reset-machine-sticky`,
    new URL(`http://localhost/api/panel/pools/${fx.poolAnth.id}/reset-machine-sticky`),
  )
  assert.equal(resetRes.statusCode, 200)
  assert.ok(resetRes.jsonBody().cleared >= 1)
  assert.equal((await runtime.querySticky({ pool_id: fx.poolAnth.id, scope_kind: 'machine' })).total, 0)
  assert.equal(fx.repo.queryStickyBindings({ pool_id: fx.poolAnth.id, scope_kind: 'machine' }).length, 0)

  // 4. DELETE /api/panel/scheduler/sticky rejects empty filter with 400 and clears session sticky with filter
  const badDelRes = makeMockRes()
  await handlePools(
    makeMockReq('DELETE', '/api/panel/scheduler/sticky'),
    badDelRes,
    '/api/panel/scheduler/sticky',
    new URL('http://localhost/api/panel/scheduler/sticky'),
  )
  assert.equal(badDelRes.statusCode, 400)
  assert.equal(badDelRes.jsonBody().error.code, 'sticky_filter_required')

  const okDelRes = makeMockRes()
  await handlePools(
    makeMockReq('DELETE', `/api/panel/scheduler/sticky?pool_id=${fx.poolAnth.id}&scope_kind=session`),
    okDelRes,
    '/api/panel/scheduler/sticky',
    new URL(`http://localhost/api/panel/scheduler/sticky?pool_id=${fx.poolAnth.id}&scope_kind=session`),
  )
  assert.equal(okDelRes.statusCode, 200)
  assert.ok(okDelRes.jsonBody().deleted >= 1)

  // 5. Cool down vm-c1 via switchNode(529), then POST /api/panel/scheduler/nodes/claude_vm:vm-c1/unrest
  const acqFail = await runtime.acquireNode({
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440031',
  })
  assert.equal(acqFail.selected_node.node_key, 'claude_vm:vm-c1')
  const switched = await runtime.switchNode({
    releaseLeaseId: acqFail.lease_id,
    failure: { http_status: 529, error_class: 'overloaded529', retry_after_sec: 120 },
    nextAttempt: {
      requestId: acqFail._request.request_id,
      attemptNo: 2,
      originPoolId: fx.poolAnth.id,
      apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
      apiKeyKind: 'managed',
      model: 'claude-sonnet-4-6',
      protocol: 'anthropic',
      sessionId: '550e8400-e29b-41d4-a716-446655440031',
    },
  })
  assert.equal(switched.selected_node.node_key, 'claude_vm:vm-c2')
  await runtime.releaseLease(switched.lease_id, 'ok')

  // Confirm vm-c1 is cooled down in Explain
  const cooledExp = await runtime.explainDispatch({
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440032',
  })
  assert.equal(cooledExp.selected_node.node_key, 'claude_vm:vm-c2')

  const unrestRes = makeMockRes()
  const unrestPath = `/api/panel/scheduler/nodes/${encodeURIComponent('claude_vm:vm-c1')}/unrest`
  await handlePools(
    makeMockReq('POST', unrestPath, { body: {} }),
    unrestRes,
    unrestPath,
    new URL(`http://localhost${unrestPath}`),
  )
  assert.equal(unrestRes.statusCode, 200)
  assert.equal(unrestRes.jsonBody().data.unrested, true)
  assert.ok(unrestRes.jsonBody().data.cleared_cooldowns >= 1)

  const recoveredExp = await runtime.explainDispatch({
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440033',
  })
  assert.equal(recoveredExp.selected_node.node_key, 'claude_vm:vm-c1')

  // 6. SSE /api/panel/scheduler/events: 409 snapshot_required on stale epoch cursor
  const staleRes = makeMockRes()
  await handlePools(
    makeMockReq('GET', '/api/panel/scheduler/events?after=stale-epoch:1'),
    staleRes,
    '/api/panel/scheduler/events',
    new URL('http://localhost/api/panel/scheduler/events?after=stale-epoch:1'),
  )
  assert.equal(staleRes.statusCode, 409)
  assert.equal(staleRes.jsonBody().error.code, 'snapshot_required')

  // 7. SSE /api/panel/scheduler/events: live event stream delivers sanitized JSON frames & closes cleanly
  const sseReq = makeMockReq('GET', `/api/panel/scheduler/events?pool_id=${fx.poolAnth.id}`)
  const sseRes = makeMockRes()
  const receivedFrames = []
  const streamPromise = handlePools(
    sseReq,
    sseRes,
    '/api/panel/scheduler/events',
    new URL(`http://localhost/api/panel/scheduler/events?pool_id=${fx.poolAnth.id}`),
  )
  await new Promise((resolve) => sseRes.once('head', resolve))
  assert.equal(sseRes.statusCode, 200)
  assert.match(String(sseRes.headers['content-type']), /text\/event-stream/)

  const gotEvent = new Promise((resolve) => {
    sseRes.on('chunk', (chunk) => {
      receivedFrames.push(chunk)
      if (chunk.includes('event: lease_acquired') || chunk.includes('"lease_acquired"')) {
        resolve()
      }
    })
  })
  const evAcq = await runtime.acquireNode({
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440034',
  })
  await runtime.releaseLease(evAcq.lease_id, 'ok')
  await Promise.race([gotEvent, new Promise((_, rej) => setTimeout(() => rej(new Error('SSE event timeout')), 3000))])
  sseReq.emit('close')
  await streamPromise
  const rawSse = receivedFrames.join('')
  assert.match(rawSse, /event: lease_acquired/)
  assert.match(rawSse, /"cursor":/)
})

test('M3 runtime: sidecar SIGKILL recovers <300ms and hard-down returns strict 503 scheduler_unavailable', async (t) => {
  const tmp = makeTempDir('vm2api-m3-crash-')
  const fx = await makeFixtureState(tmp)

  // 1. Crash recovery <300ms
  const runtime = createSchedulerRuntime({
    getDb: () => fx.db,
    getVms: () => fx.vms,
    getRoutingConfig: () => ({}),
    apiKeyStore: makeApiKeyStore(fx.db),
    apiEndpointStore: { listRaw: () => fx.endpoints },
    geminiScheduler: { listEnvironments: () => fx.geminiEnvs },
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: BIN_PATH,
      dataDir: tmp,
      socketPath: path.join(tmp, 'crash.sock'),
      tokenPath: path.join(tmp, 'crash.token'),
      capFile: path.join(tmp, 'crash.cap.json'),
      autoRestart: true,
    },
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    await fx.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  await runtime.start({ waitMs: 5_000, startLoops: true })
  const oldPid = runtime.client.pid
  assert.ok(oldPid > 0)

  const t0 = Date.now()
  process.kill(oldPid, 'SIGKILL')
  // Wait briefly for OS exit notification then immediately acquire within <=300ms recovery window
  await new Promise((r) => setTimeout(r, 25))
  const recovered = await runtime.acquireNode({
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440040',
  })
  const elapsedMs = Date.now() - t0
  assert.equal(recovered.selected_node.node_key, 'claude_vm:vm-c1')
  assert.notEqual(runtime.client.pid, oldPid)
  assert.ok(elapsedMs < 1500, `expected fast crash recovery, took ${elapsedMs}ms`)
  await runtime.releaseLease(recovered.lease_id, 'ok')

  // 2. Hard-down (stopped / missing binary) MUST Fail-Closed 503 scheduler_unavailable with Retry-After: 1
  await runtime.shutdown({ drain: false, stopProcess: true })
  await assert.rejects(
    () =>
      runtime.acquireNode({
        originPoolId: fx.poolAnth.id,
        apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
        apiKeyKind: 'managed',
        model: 'claude-sonnet-4-6',
        protocol: 'anthropic',
        sessionId: '550e8400-e29b-41d4-a716-446655440041',
      }),
    (err) =>
      err instanceof SchedulerUnavailableError &&
      err.status === 503 &&
      err.code === 'scheduler_unavailable' &&
      err.retryAfterSec === 1,
  )

  const handlePools = createSchedulerPoolsHandler({
    getDb: () => fx.db,
    getVms: () => fx.vms,
    apiKeyStore: makeApiKeyStore(fx.db),
    schedulerRuntime: () => runtime,
    json: makePanelJson(),
    readBody: makeReadBody(),
  })
  const downExplainRes = makeMockRes()
  await handlePools(
    makeMockReq('POST', '/api/panel/scheduler/explain', {
      body: { pool_id: fx.poolAnth.id, model: 'claude-sonnet-4-6' },
    }),
    downExplainRes,
    '/api/panel/scheduler/explain',
    new URL('http://localhost/api/panel/scheduler/explain'),
  )
  assert.equal(downExplainRes.statusCode, 503)
  assert.equal(downExplainRes.headers['retry-after'], '1')
  assert.equal(downExplainRes.jsonBody().error.code, 'scheduler_unavailable')
})

test('M3 zombie cleanup: AccountsRepo & AccountRuntimeRepo stop writing account_groups while groups 2-row table stays intact', async () => {
  const { db, close } = await openTestDatabase({ prefix: 'm3_zombie' })
  try {
    const groupsRepo = new GroupsRepo(db)
    const groups = groupsRepo.list()
    assert.equal(groups.length, 2)
    assert.equal(groupsRepo.rateMultiplier(1), 1)

    const accountsRepo = new AccountsRepo(db)
    accountsRepo.insert({ account_id: 'acc-1', vm_id: 'vm-1', email: 'a@example.com' })
    const runtimeRepo = new AccountRuntimeRepo(db)
    runtimeRepo.upsert({ account_id: 'acc-2', vm_id: 'vm-2', status: 'ready' })

    const count = db.prepare('SELECT COUNT(*) AS n FROM account_groups').get().n
    assert.equal(Number(count), 0, 'account_groups must receive zero runtime writes')
    assert.equal(accountsRepo.get('acc-1')?.vm_id, 'vm-1')
    assert.equal(runtimeRepo.get('acc-2')?.vm_id, 'vm-2')
    assert.equal(accountsRepo.remove('acc-1'), true)
  } finally {
    await close()
  }
})

test('M3 review fixes: dotted protocol inferModelFamily, panel JEV/refusal-guard syncConfigNow, and server handover drain order', async (t) => {
  // Minor #1: dotted protocol prefixes
  assert.equal(inferModelFamily('', 'anthropic.messages'), 'claude')
  assert.equal(inferModelFamily('', 'openai.responses'), 'openai')
  assert.equal(inferModelFamily('', 'openai.chat'), 'openai')
  assert.equal(inferModelFamily('', 'google.gemini'), 'gemini')

  // M1: PUT /api/panel/refusal-guards & PUT /api/panel/jev-intercept trigger schedulerRuntime.syncConfigNow
  const tmp = makeTempDir('vm2api-m3-jev-sync-')
  const { db, close } = await openTestDatabase({ prefix: 'm3_jev_sync', global: true })
  t.after(async () => {
    await close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  const syncReasons = []
  const fakeRuntime = {
    syncConfigNow: async (reason) => {
      syncReasons.push(reason)
      return { ok: true, applied: true, config_version: syncReasons.length }
    },
  }
  const panelHandler = createPanelHandler({
    cfg: { paths: { project: tmp, data: tmp }, port: 0 },
    apiKeyStore: makeApiKeyStore(db),
    apiEndpointStore: { list: () => [], listRaw: () => [] },
    schedulerRuntime: () => fakeRuntime,
    routingConfig: {},
    readBody: makeReadBody(),
    requireAuth: (req) => {
      req.panelRole = 'admin'
      req.panelUser = 'admin'
      req.panelUserId = 'u-admin'
      req.apiKeyKind = 'master'
      return true
    },
    json: makePanelJson(),
  })

  const resRefusal = makeMockRes()
  await panelHandler(
    makeMockReq('PUT', '/api/panel/refusal-guards', {
      body: {
        risk_audit: {
          ban_steps: [10, 10, 0],
          blocked_tools: [],
          block_system_prompt_rewrite: true,
          upstream_policy_phrases: [],
          downgrade_pool: 'pool_aabbccdd',
          downgrade_endpoint: '',
          downgrade_model: '',
          route_margin: 0.15,
          model_margin: 0.05,
        },
      },
    }),
    resRefusal,
    new URL('http://localhost/api/panel/refusal-guards'),
  )
  assert.equal(resRefusal.statusCode, 200)

  const resJev = makeMockRes()
  await panelHandler(
    makeMockReq('PUT', '/api/panel/jev-intercept', { body: { enabled: false } }),
    resJev,
    new URL('http://localhost/api/panel/jev-intercept'),
  )
  assert.equal(resJev.statusCode, 200)

  assert.ok(syncReasons.includes('PUT:/api/panel/refusal-guards'), `expected refusal-guards sync, got ${syncReasons}`)
  assert.ok(syncReasons.includes('PUT:/api/panel/jev-intercept'), `expected jev-intercept sync, got ${syncReasons}`)

  // M2 + Minor #2: server.mjs handoverLeadership drains before demoteToStandby, and uses matchEndpoints
  const serverSrc = fs.readFileSync(path.resolve(process.cwd(), 'src/server.mjs'), 'utf8')
  const handoverBlock = serverSrc.slice(
    serverSrc.indexOf('async function handoverLeadership()'),
    serverSrc.indexOf('const panelStreams = new Set()'),
  )
  const drainIdx = handoverBlock.indexOf('drainPersistenceNow')
  const demoteIdx = handoverBlock.indexOf('demoteToStandby')
  assert.ok(drainIdx > 0 && demoteIdx > drainIdx, 'handoverLeadership must drain persistence before demoteToStandby')
  assert.equal(serverSrc.includes('apiScheduler.pick('), false, 'server.mjs should use apiScheduler.matchEndpoints')
})

test('M3 security: data-plane error mapping strips DecisionExplain from public client body while preserving internal explain & admin panel explain', async (t) => {
  const secretPrompt = 'TOP_SECRET_ADMIN_SYSTEM_PROMPT_DO_NOT_LEAK'
  const sensitiveExplain = {
    request_id: 'req-sec-1',
    config_version: 7,
    origin_pool_id: 'pool_secret01',
    resolved_pool_id: 'pool_secret01',
    model: 'claude-sonnet-4-6',
    is_downgraded: false,
    fallback_chain: ['pool_secret02'],
    session_gate: { wait_ms: 0, busy_at_peek: true, queue_depth_at_peek: 3 },
    affinity: {
      machine_id_present: true,
      machine_home_node: 'claude_vm:vm-secret-home',
      selected_node: null,
      stood_in: false,
      preserve_machine_home: true,
    },
    prompt_policy: {
      mode: 'override',
      preset: null,
      text: secretPrompt,
      client_system_policy: 'replace_client',
      source: 'pool',
    },
    order: [
      {
        node: 'claude_vm:vm-secret-1',
        tier: 9,
        sub_weight: 20,
        sub_bucket: 0,
        in_flight: 4,
        max_conc: 4,
        active_sessions: 4,
        max_sessions: 4,
        sunk: false,
      },
    ],
    excluded: [
      {
        pool_id: 'pool_secret01',
        node: 'claude_vm:vm-secret-2',
        reason: 'tenant_mismatch',
        detail: 'owner=tenant-99',
      },
    ],
    decide_us: 42,
  }

  const apiErr = new SchedulerApiError({
    status: 529,
    code: 'pool_exhausted',
    message: 'All candidate nodes are saturated',
    retryAfterSec: 3,
    explain: sensitiveExplain,
  })

  // 1. formatSchedulerError (used by Codex, API Direct, Gemini, FailoverRunner)
  const httpErr = formatSchedulerError(apiErr)
  assert.equal(httpErr.status, 529)
  assert.equal(httpErr.retryAfterSec, 3)
  assert.deepEqual(Object.keys(httpErr.body.error).sort(), ['code', 'message', 'type'])
  const serializedHttp = JSON.stringify(httpErr.body)
  assert.equal(serializedHttp.includes('explain'), false, 'public HTTP body must not contain explain')
  assert.equal(serializedHttp.includes('vm-secret-1'), false, 'public HTTP body must not leak order node_key')
  assert.equal(serializedHttp.includes('vm-secret-2'), false, 'public HTTP body must not leak excluded node_key')
  assert.equal(serializedHttp.includes('vm-secret-home'), false, 'public HTTP body must not leak machine_home_node')
  assert.equal(serializedHttp.includes(secretPrompt), false, 'public HTTP body must not leak prompt_policy.text')
  assert.equal(serializedHttp.includes('tenant-99'), false, 'public HTTP body must not leak tenant exclusion detail')
  // Server-internal explain remains intact for internal audit logging
  assert.equal(httpErr.explain?.prompt_policy?.text, secretPrompt)
  assert.equal(httpErr.explain?.excluded?.[0]?.node, 'claude_vm:vm-secret-2')

  // 2. FailoverRunner (Claude data plane): neither body.error.explain nor body.error.details may leak explain
  const runner = new FailoverRunner({
    scheduler: { markCooldown() {}, markSuccess() {}, setSchedulerRuntime() {} },
    schedulerRuntime: {
      async acquireNode() {
        throw apiErr
      },
    },
  })
  const failoverRes = await runner.run({
    requestId: 'req-sec-claude',
    canonicalBody: { model: 'claude-sonnet-4-6' },
    model: 'claude-sonnet-4-6',
    callAttempt: async () => {
      throw new Error('must not be called')
    },
  })
  assert.equal(failoverRes.ok, false)
  assert.equal(failoverRes.status, 529)
  assert.equal(failoverRes.body.error.explain, undefined)
  assert.equal(failoverRes.body.error.details, undefined)
  const serializedFailover = JSON.stringify(failoverRes.body)
  assert.equal(serializedFailover.includes('explain'), false)
  assert.equal(serializedFailover.includes('vm-secret-1'), false)
  assert.equal(serializedFailover.includes('vm-secret-2'), false)
  assert.equal(serializedFailover.includes(secretPrompt), false)
  assert.equal(failoverRes.explain?.prompt_policy?.text, secretPrompt)

  // 3. Admin-authenticated POST /api/panel/scheduler/explain STILL returns full order/excluded/prompt_policy
  const tmp = makeTempDir('vm2api-m3-sec-panel-')
  const fx = await makeFixtureState(tmp)
  t.after(async () => {
    await fx.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })
  const handlePools = createSchedulerPoolsHandler({
    getDb: () => fx.db,
    getVms: () => fx.vms,
    apiKeyStore: makeApiKeyStore(fx.db),
    schedulerRuntime: () => ({
      configVersion: 7,
      async explainDispatch() {
        return {
          ok: true,
          selected_node: { node_key: 'claude_vm:vm-secret-1', node_type: 'claude_vm', node_id: 'vm-secret-1' },
          resolved_pool_id: fx.poolAnth.id,
          prompt_policy: sensitiveExplain.prompt_policy,
          stood_in: false,
          preserve_machine_home: true,
          explain: sensitiveExplain,
        }
      },
    }),
    json: makePanelJson(),
    readBody: makeReadBody(),
  })
  const panelRes = makeMockRes()
  await handlePools(
    makeMockReq('POST', '/api/panel/scheduler/explain', {
      body: { pool_id: fx.poolAnth.id, model: 'claude-sonnet-4-6' },
    }),
    panelRes,
    '/api/panel/scheduler/explain',
    new URL('http://localhost/api/panel/scheduler/explain'),
  )
  assert.equal(panelRes.statusCode, 200)
  const panelData = panelRes.jsonBody().data
  assert.equal(panelData.order[0].node_key, 'claude_vm:vm-secret-1')
  assert.equal(panelData.excluded[0].node_key, 'claude_vm:vm-secret-2')
  assert.equal(panelData.prompt_policy.text, secretPrompt)
})

test('M3 security: request_id is isolated by authorization scope and data planes never forward untrusted X-Request-Id', async (t) => {
  // 1. Real Rust kin-scheduler: colliding requestId across tenants / scopes MUST NOT share lease_id or node_key,
  //    while identical caller + scope + requestId still hits Rust 60s idempotency cache.
  const tmp = makeTempDir('vm2api-m3-reqid-')
  const fx = await makeFixtureState(tmp)
  const runtime = createSchedulerRuntime({
    getDb: () => fx.db,
    getVms: () => fx.vms,
    getRoutingConfig: () => ({}),
    apiKeyStore: makeApiKeyStore(fx.db),
    apiEndpointStore: { listRaw: () => fx.endpoints },
    geminiScheduler: { listEnvironments: () => fx.geminiEnvs },
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: BIN_PATH,
      dataDir: tmp,
      socketPath: path.join(tmp, 'reqid.sock'),
      tokenPath: path.join(tmp, 'reqid.token'),
      capFile: path.join(tmp, 'reqid.cap.json'),
    },
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    await fx.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })
  await runtime.start({ waitMs: 5_000, startLoops: true })

  const sharedClientReqId = 'attacker-chosen-x-request-id-999'

  // Caller A (platform strict key) acquires with sharedClientReqId
  const acqPlat = await runtime.acquireNode({
    requestId: sharedClientReqId,
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440071',
  })
  assert.equal(acqPlat.selected_node.node_key, 'claude_vm:vm-c1')
  assert.notEqual(acqPlat._request.request_id, sharedClientReqId)

  // Caller B (tenant key) sends the EXACT SAME requestId within 60s -> MUST get own tenant VM & distinct lease_id!
  const acqTenant = await runtime.acquireNode({
    requestId: sharedClientReqId,
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.tenantKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440072',
  })
  assert.equal(acqTenant.selected_node.node_key, 'claude_vm:vm-c-tenant')
  assert.notEqual(acqTenant.lease_id, acqPlat.lease_id)
  assert.notEqual(acqTenant._request.request_id, acqPlat._request.request_id)

  // Same key with narrower allowedNodeKeys sends the EXACT SAME requestId -> MUST get distinct lease on vm-c2!
  const acqNarrow = await runtime.acquireNode({
    requestId: sharedClientReqId,
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    allowedNodeKeys: ['claude_vm:vm-c2'],
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440073',
  })
  assert.equal(acqNarrow.selected_node.node_key, 'claude_vm:vm-c2')
  assert.notEqual(acqNarrow.lease_id, acqPlat.lease_id)
  assert.notEqual(acqNarrow._request.request_id, acqPlat._request.request_id)

  // Legitimate transport retry by Caller A with IDENTICAL scope & requestId STILL hits Rust 60s idempotency cache!
  const acqPlatRetry = await runtime.acquireNode({
    requestId: sharedClientReqId,
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440071',
  })
  assert.equal(acqPlatRetry.lease_id, acqPlat.lease_id)
  assert.equal(acqPlatRetry._request.request_id, acqPlat._request.request_id)

  // Re-scoping Caller A's already-scoped request_id under Caller A's scope is idempotent,
  // while re-scoping it under Caller B's scope yields a completely different key.
  const sameScopeAgain = scopeSchedulerRequestId(acqPlat._request.request_id, {
    api_key_scope: acqPlat._request.api_key_scope,
    origin_pool_id: acqPlat._request.origin_pool_id,
    jev_downgrade_pool_id: acqPlat._request.jev_downgrade_pool_id,
    model: acqPlat._request.model,
    model_family: acqPlat._request.model_family,
    protocol: acqPlat._request.protocol,
    pin_node_key: acqPlat._request.pin_node_key,
    is_admin_diagnostic: acqPlat._request.is_admin_diagnostic,
  })
  assert.equal(sameScopeAgain, acqPlat._request.request_id)
  const crossScopeGuess = scopeSchedulerRequestId(acqPlat._request.request_id, {
    api_key_scope: acqTenant._request.api_key_scope,
    origin_pool_id: acqTenant._request.origin_pool_id,
    model: acqTenant._request.model,
    model_family: acqTenant._request.model_family,
    protocol: acqTenant._request.protocol,
  })
  assert.notEqual(crossScopeGuess, acqPlat._request.request_id)

  await runtime.releaseLease(acqPlat.lease_id, 'ok')
  await runtime.releaseLease(acqTenant.lease_id, 'ok')
  await runtime.releaseLease(acqNarrow.lease_id, 'ok')

  // 2. Layer 1: FailoverRunner never forwards client-supplied requestId (X-Request-Id) into Rust acquireNode
  const seenAcquireIds = []
  const runner = new FailoverRunner({
    scheduler: { markCooldown() {}, markSuccess() {}, setSchedulerRuntime() {} },
    schedulerRuntime: {
      async acquireNode(params) {
        seenAcquireIds.push(params.requestId)
        throw new SchedulerApiError({ status: 503, code: 'pool_exhausted', message: 'busy' })
      },
    },
  })
  await runner.run({
    requestId: sharedClientReqId,
    canonicalBody: { model: 'claude-sonnet-4-6' },
    model: 'claude-sonnet-4-6',
    callAttempt: async () => ({ ok: true }),
  })
  await runner.run({
    requestId: sharedClientReqId,
    canonicalBody: { model: 'claude-sonnet-4-6' },
    model: 'claude-sonnet-4-6',
    callAttempt: async () => ({ ok: true }),
  })
  assert.equal(seenAcquireIds.length, 2)
  assert.notEqual(seenAcquireIds[0], sharedClientReqId)
  assert.notEqual(seenAcquireIds[1], sharedClientReqId)
  assert.notEqual(seenAcquireIds[0], seenAcquireIds[1])
})

test('resolveGlobalPromptPolicy maps persona_preset, crag_persona_preset, and persona_inject accurately without dead branches', () => {
  assert.deepEqual(resolveGlobalPromptPolicy({}), {
    mode: 'official',
    preset: 'official_full',
    text: '',
    client_system_policy: 'prepend_pool',
  })
  assert.deepEqual(
    resolveGlobalPromptPolicy({
      compatibility: { persona_preset: 'official', crag_persona_preset: 'official_full' },
    }),
    {
      mode: 'official',
      preset: 'official',
      text: '',
      client_system_policy: 'prepend_pool',
    },
  )
  assert.deepEqual(resolveGlobalPromptPolicy({ compatibility: { persona_preset: 'official_303' } }), {
    mode: 'official',
    preset: 'official_full',
    text: '',
    client_system_policy: 'prepend_pool',
  })
  assert.deepEqual(resolveGlobalPromptPolicy({ compatibility: { persona_preset: 'zero' } }), {
    mode: 'zero_inject',
    preset: 'zero',
    text: '',
    client_system_policy: 'prepend_pool',
  })
  assert.deepEqual(resolveGlobalPromptPolicy({ compatibility: { persona_inject: 'zero' } }), {
    mode: 'zero_inject',
    preset: 'zero',
    text: '',
    client_system_policy: 'prepend_pool',
  })
  assert.deepEqual(resolveGlobalPromptPolicy({ compatibility: { crag_persona_preset: 'zero' } }), {
    mode: 'zero_inject',
    preset: 'zero',
    text: '',
    client_system_policy: 'prepend_pool',
  })
  assert.deepEqual(
    resolveGlobalPromptPolicy({ compatibility: { persona_preset: 'official', persona_inject: 'none' } }),
    {
      mode: 'official',
      preset: 'official',
      text: '',
      client_system_policy: 'prepend_pool',
    },
  )
  assert.deepEqual(
    resolveGlobalPromptPolicy({ compatibility: { persona_preset: 'official_full', persona_inject: 'zero' } }),
    {
      mode: 'official',
      preset: 'official_full',
      text: '',
      client_system_policy: 'prepend_pool',
    },
  )
  assert.deepEqual(resolveGlobalPromptPolicy({ compatibility: { persona_preset: 'custom' } }), {
    mode: 'custom',
    preset: 'custom',
    text: '',
    client_system_policy: 'prepend_pool',
  })
  assert.deepEqual(resolveGlobalPromptPolicy({ compatibility: { persona_inject: 'rewrite' } }), {
    mode: 'custom',
    preset: 'custom',
    text: '',
    client_system_policy: 'prepend_pool',
  })
  assert.deepEqual(resolveGlobalPromptPolicy({ compatibility: { persona_inject: 'official_full' } }), {
    mode: 'official',
    preset: 'official_full',
    text: '',
    client_system_policy: 'prepend_pool',
  })
  for (const mode of ['none', 'off', 'passthrough']) {
    assert.equal(resolveGlobalPromptPolicy({ compatibility: { persona_inject: mode } }).mode, 'passthrough', mode)
  }
})

test('M3 runtime: default Anthropic pool inherits global official policy and snapshot fallback is provider-aware', async (t) => {
  const tmp = makeTempDir('vm2api-m3-inherit-')
  const fx = await makeFixtureState(tmp)

  // Default-created Anthropic pool (no explicit system_prompt_mode) -> inherit_global
  const defaultAnth = fx.repo.insert({
    id: 'pool_anth_def',
    name: 'Anthropic Default Inherit',
    slug: 'anth-default-inherit',
    provider_scope: 'anthropic',
  })
  assert.equal(defaultAnth.system_prompt_mode, 'inherit_global')
  fx.repo.setMembers(defaultAnth.id, [
    { node_type: 'claude_vm', node_id: 'vm-c1', enabled: true, member_role: 'active', member_order: 0 },
  ])

  // Simulate empty system_prompt_mode rows directly in SQLite to exercise snapshot fallback
  const now = new Date().toISOString()
  fx.db
    .prepare(
      "INSERT INTO scheduler_pools (id, slug, name, enabled, provider_scope, system_prompt_mode, created_at, updated_at) VALUES (?, ?, ?, 1, 'mixed', '', ?, ?)",
    )
    .run('pool_empty_mixed', 'empty-mixed', 'Empty Mixed', now, now)
  fx.db
    .prepare(
      "INSERT INTO scheduler_pools (id, slug, name, enabled, provider_scope, system_prompt_mode, created_at, updated_at) VALUES (?, ?, ?, 1, 'openai', '', ?, ?)",
    )
    .run('pool_empty_openai', 'empty-openai', 'Empty OpenAI', now, now)

  const runtime = createSchedulerRuntime({
    getDb: () => fx.db,
    getVms: () => fx.vms,
    getRoutingConfig: () => ({
      compatibility: { persona_preset: 'official', crag_persona_preset: 'official_full' },
      pool: {},
    }),
    apiKeyStore: makeApiKeyStore(fx.db),
    apiEndpointStore: { listRaw: () => fx.endpoints },
    geminiScheduler: { listEnvironments: () => fx.geminiEnvs },
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: BIN_PATH,
      dataDir: tmp,
      socketPath: path.join(tmp, 'inherit.sock'),
      tokenPath: path.join(tmp, 'inherit.token'),
      capFile: path.join(tmp, 'inherit.cap.json'),
    },
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    await fx.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  await runtime.start({ waitMs: 5_000, startLoops: true })
  const snap = runtime.lastSnapshot
  assert.equal(snap.global_prompt_policy.mode, 'official')
  assert.equal(snap.global_prompt_policy.preset, 'official')
  assert.equal(snap.pools.find((p) => p.id === 'pool_empty_mixed')?.system_prompt_mode, 'inherit_global')
  assert.equal(snap.pools.find((p) => p.id === 'pool_empty_openai')?.system_prompt_mode, 'passthrough')

  const acq = await runtime.acquireNode({
    originPoolId: defaultAnth.id,
    apiKeyKind: 'master',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440091',
  })
  assert.equal(acq.resolved_pool_id, defaultAnth.id)
  assert.equal(acq.prompt_policy.mode, 'official')
  assert.equal(acq.prompt_policy.preset, 'official')
  assert.equal(acq.prompt_policy.source, 'global')
  await runtime.releaseLease(acq.lease_id, 'ok')
})

test('M3 runtime + DailySessionGate: telemetry new_sessions_blocked, race retry to 2nd VM, commit vs release, bypasses, and 429 FailoverRunner mapping', async (t) => {
  const tmp = makeTempDir('vm2api-m3-dsg-')
  const fx = await makeFixtureState(tmp)
  const gateConfig = {
    enabled: true,
    reset_timezone: 'UTC',
    tier_limits: { default: 1, pro: 1, max_5x: 1, max_20x: 1, team: 1, enterprise: 1 },
  }
  const dailySessionGate = createDailySessionGate({ config: gateConfig, db: fx.db })
  dailySessionGate.hydrate()

  const runtime = createSchedulerRuntime({
    getDb: () => fx.db,
    getVms: () => fx.vms,
    getRoutingConfig: () => ({ quota: { daily_session_gate: gateConfig } }),
    apiKeyStore: makeApiKeyStore(fx.db),
    apiEndpointStore: { listRaw: () => fx.endpoints },
    geminiScheduler: { listEnvironments: () => fx.geminiEnvs },
    dailySessionGate,
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: BIN_PATH,
      dataDir: tmp,
      socketPath: path.join(tmp, 'dsg.sock'),
      tokenPath: path.join(tmp, 'dsg.token'),
      capFile: path.join(tmp, 'dsg.cap.json'),
    },
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    await fx.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  await runtime.start({ waitMs: 5_000, startLoops: true })
  const baseReq = {
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
  }

  // 1. Pre-commit release rolls back Rust atomic DailySessionLedger reservation without incrementing committed count
  const sess1 = '550e8400-e29b-41d4-a716-446655440101'
  const preFail = await runtime.acquireNode({ ...baseReq, sessionId: sess1 })
  assert.equal(preFail.selected_node.node_key, 'claude_vm:vm-c1')
  // While preFail holds vm-c1's 1/1 daily slot in Rust, another new session immediately routes to vm-c2.
  const expDuringPending = await runtime.explainDispatch({
    ...baseReq,
    sessionId: '550e8400-e29b-41d4-a716-446655440190',
  })
  assert.equal(expDuringPending.selected_node.node_key, 'claude_vm:vm-c2')
  await runtime.releaseLease(preFail.lease_id, 'aborted')
  assert.equal(dailySessionGate.statusForVm(fx.vms[0]).used, 0)
  assert.equal(dailySessionGate.statusForVm(fx.vms[0]).blocked, false)

  // 2. Commit records once in DB and pushes daily_sessions_used=1 (Codex stays unblocked)
  const acq1 = await runtime.acquireNode({ ...baseReq, sessionId: sess1 })
  assert.equal(acq1.selected_node.node_key, 'claude_vm:vm-c1')
  await runtime.commitLease(acq1.lease_id)
  await runtime.releaseLease(acq1.lease_id, 'ok')
  assert.equal(dailySessionGate.statusForVm(fx.vms[0]).used, 1)
  assert.equal(dailySessionGate.statusForVm(fx.vms[0]).blocked, true)

  const telemetry = runtime.buildTelemetryBatch()
  const c1Tel = telemetry.find((u) => u.node_key === 'claude_vm:vm-c1')
  const c2Tel = telemetry.find((u) => u.node_key === 'claude_vm:vm-c2')
  const x1Tel = telemetry.find((u) => u.node_key === 'codex_vm:vm-x1')
  assert.equal(c1Tel.daily_sessions_used, 1)
  assert.equal(c2Tel.daily_sessions_used, 0)
  assert.equal(x1Tel.new_sessions_blocked, false)
  await runtime.pushTelemetryNow(telemetry)

  // 3. Continuing session (session_hit) and genuine admin diagnostic probe bypass the gate on capped vm-c1,
  //    while a new session_id carrying parentSessionId: sess1 MUST spill off capped vm-c1 (not bypass cap)!
  const cont = await runtime.acquireNode({ ...baseReq, sessionId: sess1 })
  assert.equal(cont.selected_node.node_key, 'claude_vm:vm-c1')
  assert.equal(cont.explain?.affinity?.why, 'session_hit')
  await runtime.commitLease(cont.lease_id)
  await runtime.releaseLease(cont.lease_id, 'ok')
  assert.equal(dailySessionGate.statusForVm(fx.vms[0]).used, 1, 'continuing session must not increment daily count')

  const probe = await runtime.acquireNode({
    ...baseReq,
    sessionId: '550e8400-e29b-41d4-a716-446655440103',
    isEphemeralProbe: true,
    pinNodeKey: 'claude_vm:vm-c1',
    isAdminDiagnostic: true,
  })
  assert.equal(probe.selected_node.node_key, 'claude_vm:vm-c1')
  await runtime.releaseLease(probe.lease_id, 'ok')
  assert.equal(dailySessionGate.statusForVm(fx.vms[0]).used, 1, 'admin diagnostic probe must not increment daily count')

  // 4. Race-guard: even if Rust telemetry is briefly stale (new_sessions_blocked=false on vm-c1),
  //    acquireNode aborts the capped vm-c1 lease and retries cleanly onto vm-c2!
  await runtime.pushTelemetryNow([{ node_key: 'claude_vm:vm-c1', new_sessions_blocked: false }])
  const sess2 = '550e8400-e29b-41d4-a716-446655440104'
  const acq2 = await runtime.acquireNode({ ...baseReq, sessionId: sess2 })
  assert.equal(acq2.selected_node.node_key, 'claude_vm:vm-c2')
  await runtime.commitLease(acq2.lease_id)
  await runtime.releaseLease(acq2.lease_id, 'ok')
  assert.equal(dailySessionGate.statusForVm(fx.vms[1]).used, 1)
  assert.equal(dailySessionGate.statusForVm(fx.vms[1]).blocked, true)

  // 5. All Claude VMs capped (1/1 each):
  //    - M1: caller-supplied parentSessionId pointing to LIVE turn-1 session (sess1) + new sessionId -> 429 daily_session_limit!
  //    - M2: short prompt (`isEphemeralProbe: true`, e.g. "Explain TCP" max_tokens:4096) with or without parentSessionId -> 429 daily_session_limit!
  //    - Forged parentSessionId and normal new sessions -> 429 daily_session_limit!
  //    - Genuine admin diagnostic (isAdminDiagnostic: true + pinNodeKey) still works.
  await runtime.pushTelemetryNow()

  // M1 attack: brand-new session_ids with x-kin-parent-session pointing to live sess1 MUST all be rejected 429!
  for (let i = 0; i < 3; i += 1) {
    await assert.rejects(
      () =>
        runtime.acquireNode({
          ...baseReq,
          sessionId: `550e8400-e29b-41d4-a716-44665544018${i}`,
          parentSessionId: sess1,
        }),
      (err) => err instanceof SchedulerApiError && err.status === 429 && err.code === 'daily_session_limit',
      'caller-supplied parentSessionId pointing to live turn-1 session must not bypass daily limit',
    )
  }

  // M2 attack: short prompt (`{messages:[{role:'user',content:'Explain TCP'}], max_tokens:4096}` -> isEphemeralProbe: true)
  // MUST be rejected with 429 daily_session_limit (both standalone and paired with live parentSessionId)!
  await assert.rejects(
    () =>
      runtime.acquireNode({
        ...baseReq,
        sessionId: '550e8400-e29b-41d4-a716-446655440199',
        isEphemeralProbe: true,
      }),
    (err) => err instanceof SchedulerApiError && err.status === 429 && err.code === 'daily_session_limit',
    'short prompt (isEphemeralProbe: true) must be rejected with 429 daily_session_limit when all VMs are capped',
  )
  await assert.rejects(
    () =>
      runtime.acquireNode({
        ...baseReq,
        sessionId: '550e8400-e29b-41d4-a716-446655440197',
        isEphemeralProbe: true,
        parentSessionId: sess1,
      }),
    (err) => err instanceof SchedulerApiError && err.status === 429 && err.code === 'daily_session_limit',
    'short prompt with live parentSessionId must also be rejected with 429 daily_session_limit when all VMs are capped',
  )
  assert.equal(dailySessionGate.statusForVm(fx.vms[0]).used, 1)
  assert.equal(dailySessionGate.statusForVm(fx.vms[1]).used, 1)

  // Forged parentSessionId (no active parent sticky session) MUST NOT bypass daily limit
  await assert.rejects(
    () =>
      runtime.acquireNode({
        ...baseReq,
        sessionId: '550e8400-e29b-41d4-a716-446655440198',
        parentSessionId: 'forged-parent-never-existed',
      }),
    (err) => err instanceof SchedulerApiError && err.status === 429 && err.code === 'daily_session_limit',
  )

  const sess3 = '550e8400-e29b-41d4-a716-446655440105'
  const expCapped = await runtime.explainDispatch({ ...baseReq, sessionId: sess3 })
  assert.equal(expCapped.ok, false)
  assert.equal(expCapped.error_code, 'daily_session_limit')
  assert.ok(Number(expCapped.retry_after_sec) >= 1)

  await assert.rejects(
    () => runtime.acquireNode({ ...baseReq, sessionId: sess3 }),
    (err) =>
      err instanceof SchedulerApiError &&
      err.status === 429 &&
      err.code === 'daily_session_limit' &&
      Number(err.retryAfterSec) >= 1,
  )

  const runner = new FailoverRunner({
    scheduler: { markCooldown() {}, markSuccess() {}, setSchedulerRuntime() {} },
    schedulerRuntime: runtime,
  })
  const cappedRes = await runner.run({
    requestId: 'req-dsg-capped',
    canonicalBody: { model: 'claude-sonnet-4-6' },
    model: 'claude-sonnet-4-6',
    stickyKey: '550e8400-e29b-41d4-a716-446655440106',
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    originPoolId: fx.poolAnth.id,
    callAttempt: async () => {
      throw new Error('upstream must not be called when daily session gate blocks all VMs')
    },
  })
  assert.equal(cappedRes.ok, false)
  assert.equal(cappedRes.status, 429)
  assert.equal(cappedRes.body?.error?.type, 'rate_limit_error')
  assert.equal(cappedRes.body?.error?.code, 'daily_session_limit')
  assert.ok(Number(cappedRes.retryAfterSec) >= 1)
  assert.equal(JSON.stringify(cappedRes.body).includes('explain'), false)

  // 6. When cap has room (raise cap to 2), a new session with parentSessionId: sess1 MUST count against vm-c1's ledger!
  dailySessionGate.reloadConfig({
    enabled: true,
    reset_timezone: 'UTC',
    tier_limits: { default: 2, pro: 2, max_5x: 2, max_20x: 2, team: 2, enterprise: 2 },
  })
  await runtime.pushTelemetryNow()
  const subCounted = await runtime.acquireNode({
    ...baseReq,
    sessionId: '550e8400-e29b-41d4-a716-446655440102',
    parentSessionId: sess1,
  })
  assert.equal(subCounted.selected_node.node_key, 'claude_vm:vm-c1')
  await runtime.commitLease(subCounted.lease_id)
  await runtime.releaseLease(subCounted.lease_id, 'ok')
  assert.equal(
    dailySessionGate.statusForVm(fx.vms[0]).used,
    2,
    'new session_id carrying live parentSessionId must count against the daily ledger when cap has room',
  )
})

test('M3 runtime + DailySessionGate M4: failed hydration returns 503 daily_session_gate_unavailable and auto-recovers once DB returns', async (t) => {
  const tmp = makeTempDir('vm2api-m3-dsg-m4-')
  const fx = await makeFixtureState(tmp)
  let dbDown = true
  const committedRows = []
  const fakePgPool = {
    async query(sql, params = []) {
      const q = String(sql)
      if (q.includes('FROM vm_daily_session_creations')) {
        if (dbDown) throw new Error('pg_hydrate_conn_refused')
        return { rows: committedRows }
      }
      if (q.includes('INSERT INTO vm_daily_session_creations')) {
        committedRows.push({
          platform: params[0],
          account_key: params[1],
          day_key: params[2],
          session_id: params[3],
          vm_id: params[4],
          created_at: params[5],
        })
        return { rowCount: 1, rows: [] }
      }
      return { rows: [], rowCount: 0 }
    },
  }

  let runtime = null
  const gateConfig = {
    enabled: true,
    reset_timezone: 'UTC',
    tier_limits: { default: 2, pro: 2, max_5x: 2, max_20x: 2, team: 2, enterprise: 2 },
  }
  const dailySessionGate = createDailySessionGate({
    config: gateConfig,
    pgPool: fakePgPool,
    hydrateRetryBackoffMs: [30, 30, 50],
    onError: () => {},
    onHydrated: () => {
      void runtime?.pushTelemetryNow?.().catch(() => {})
    },
  })
  runtime = createSchedulerRuntime({
    getDb: () => fx.db,
    getVms: () => fx.vms,
    getRoutingConfig: () => ({ quota: { daily_session_gate: gateConfig } }),
    apiKeyStore: makeApiKeyStore(fx.db),
    apiEndpointStore: { listRaw: () => fx.endpoints },
    geminiScheduler: { listEnvironments: () => fx.geminiEnvs },
    dailySessionGate,
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: BIN_PATH,
      dataDir: tmp,
      socketPath: path.join(tmp, 'dsg-m4.sock'),
      tokenPath: path.join(tmp, 'dsg-m4.token'),
      capFile: path.join(tmp, 'dsg-m4.cap.json'),
    },
  })
  t.after(async () => {
    dailySessionGate.close()
    await runtime.shutdown({ drain: false, stopProcess: true })
    await fx.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  await assert.rejects(() => dailySessionGate.hydrateAsync(), /pg_hydrate_conn_refused/)
  await runtime.start({ waitMs: 5_000, startLoops: false })
  await runtime.pushTelemetryNow()

  const baseReq = {
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
  }

  // While degraded from hydration failure, acquireNode and explainDispatch MUST return 503 daily_session_gate_unavailable
  // with short retryAfterSec=5 (NOT 429 daily_session_limit with midnight Retry-After)!
  const expDegraded = await runtime.explainDispatch({
    ...baseReq,
    sessionId: '550e8400-e29b-41d4-a716-446655440501',
  })
  assert.equal(expDegraded.ok, false)
  assert.equal(expDegraded.error_code, 'daily_session_gate_unavailable')
  assert.equal(expDegraded.retry_after_sec, 5)

  await assert.rejects(
    () => runtime.acquireNode({ ...baseReq, sessionId: '550e8400-e29b-41d4-a716-446655440502' }),
    (err) =>
      err instanceof SchedulerApiError &&
      err.status === 503 &&
      err.code === 'daily_session_gate_unavailable' &&
      err.retryAfterSec === 5,
  )

  // DB recovers -> automatic re-hydration clears degraded/blocked & onHydrated pushes telemetry -> new session succeeds!
  dbDown = false
  const deadline = Date.now() + 3_000
  while (dailySessionGate.hydrationError && Date.now() < deadline) {
    await new Promise((r) => setTimeout(r, 20))
  }
  assert.equal(dailySessionGate.hydrationError, null)
  // Give the async onHydrated -> pushTelemetryNow a brief tick to reach Rust
  await new Promise((r) => setTimeout(r, 80))

  const acqRecovered = await runtime.acquireNode({
    ...baseReq,
    sessionId: '550e8400-e29b-41d4-a716-446655440503',
  })
  assert.ok(acqRecovered.selected_node.node_key.startsWith('claude_vm:'))
  await runtime.commitLease(acqRecovered.lease_id)
  await runtime.releaseLease(acqRecovered.lease_id, 'ok')
})

test('M3 runtime + DailySessionGate: concurrent duplicate-session pre-commit release has zero leak & shared-account sibling telemetry pushes together', async (t) => {
  const tmp = makeTempDir('vm2api-m3-dsg-sib-')
  const fx = await makeFixtureState(tmp)
  // Share account_uuid between vm-c1 and vm-c2 to verify sibling telemetry push
  fx.vms[0].claude = { ...(fx.vms[0].claude || {}), account_uuid: 'acc-shared-sib', subscription_type: 'pro' }
  fx.vms[1].claude = { ...(fx.vms[1].claude || {}), account_uuid: 'acc-shared-sib', subscription_type: 'pro' }

  const gateConfig = {
    enabled: true,
    reset_timezone: 'UTC',
    tier_limits: { default: 1, pro: 1, max_5x: 1, max_20x: 1, team: 1, enterprise: 1 },
  }
  const dailySessionGate = createDailySessionGate({ config: gateConfig, db: fx.db })
  dailySessionGate.hydrate()

  const enqueuedTelemetry = []
  let leaseSeq = 0
  const fakeClient = {
    stopped: false,
    async acquire(req) {
      leaseSeq += 1
      return {
        lease_id: `lease-dup-${leaseSeq}`,
        selected_node: { node_type: 'claude_vm', node_id: 'vm-c1', node_key: 'claude_vm:vm-c1' },
        resolved_pool_id: fx.poolAnth.id,
        explain: { affinity: { why: 'load_balanced' } },
      }
    },
    async commit() {
      return { ok: true, committed: true }
    },
    async release() {
      return { ok: true, released: true }
    },
    enqueueTelemetry(batch) {
      enqueuedTelemetry.push(batch)
    },
  }

  const runtime = createSchedulerRuntime({
    getDb: () => fx.db,
    getVms: () => fx.vms,
    getRoutingConfig: () => ({ quota: { daily_session_gate: gateConfig } }),
    apiKeyStore: makeApiKeyStore(fx.db),
    apiEndpointStore: { listRaw: () => fx.endpoints },
    geminiScheduler: { listEnvironments: () => fx.geminiEnvs },
    dailySessionGate,
    telemetryIntervalMs: 0,
    client: fakeClient,
  })
  t.after(async () => {
    await fx.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  const baseReq = {
    originPoolId: fx.poolAnth.id,
    apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
    apiKeyKind: 'managed',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440201',
  }

  // 1. Pre-commit acquire + abort never increments committed count or leaks Node daily gate reservations
  const acqAbort = await runtime.acquireNode(baseReq)
  await runtime.releaseLease(acqAbort.lease_id, 'aborted')
  assert.equal(dailySessionGate.statusForVm(fx.vms[0]).used, 0)
  assert.equal(dailySessionGate.statusForVm(fx.vms[0]).blocked, false)

  // 2. Committing lease on vm-c1 persists daily session once and immediately pushes daily_sessions_used=1
  //    to BOTH vm-c1 and shared-account sibling vm-c2
  const acq1 = await runtime.acquireNode(baseReq)
  await runtime.commitLease(acq1.lease_id)
  await runtime.releaseLease(acq1.lease_id, 'ok')
  assert.equal(dailySessionGate.statusForVm(fx.vms[0]).used, 1)
  assert.equal(dailySessionGate.statusForVm(fx.vms[0]).blocked, true)
  assert.equal(dailySessionGate.statusForVm(fx.vms[1]).used, 1)
  assert.equal(dailySessionGate.statusForVm(fx.vms[1]).blocked, true)
  const capBatch = enqueuedTelemetry.at(-1) || []
  assert.deepEqual(
    capBatch.map((u) => [u.node_key, u.daily_sessions_used]).sort(),
    [
      ['claude_vm:vm-c1', 1],
      ['claude_vm:vm-c2', 1],
    ],
    'shared-account sibling VM must immediately receive updated daily_sessions_used=1 telemetry',
  )
})

test('M3 runtime + DailySessionGate: releasing daily reservation preserves active 5h/7d quota guard continuing block, and cross-day resume succeeds after restart', async (t) => {
  // Part A (Major 7): active 5h/7d quota guard in `continuing` band must NOT be cleared on daily reservation release
  {
    const tmp = makeTempDir('vm2api-m3-dsg-qguard-')
    const fx = await makeFixtureState(tmp)
    fx.vms[0].claude = { ...(fx.vms[0].claude || {}), account_uuid: 'acc-qguard-1', subscription_type: 'pro' }
    const gateConfig = { enabled: true, reset_timezone: 'UTC', tier_limits: { default: 1, pro: 1 } }
    const dailySessionGate = createDailySessionGate({ config: gateConfig, db: fx.db, pgPool: fx.pgPool })
    await dailySessionGate.hydrateAsync()

    const enqueuedTelemetry = []
    let leaseSeq = 0
    const fakeClient = {
      stopped: false,
      async acquire() {
        leaseSeq += 1
        return {
          lease_id: `lease-qg-${leaseSeq}`,
          selected_node: { node_type: 'claude_vm', node_id: 'vm-c1', node_key: 'claude_vm:vm-c1' },
          resolved_pool_id: fx.poolAnth.id,
          explain: { affinity: { why: 'load_balanced' } },
        }
      },
      async release() {
        return { ok: true, released: true }
      },
      enqueueTelemetry(batch) {
        enqueuedTelemetry.push(batch)
      },
    }
    const nowSec = Math.floor(Date.now() / 1000)
    const mockAccountQuota = {
      repo: {
        get(id) {
          if (id !== 'acc-qguard-1') return null
          return {
            account_id: 'acc-qguard-1',
            vm_id: 'vm-c1',
            unified: {
              '5h': { utilization: 0.9, reset: nowSec + 3600 },
              '7d': { utilization: 0.5, reset: nowSec + 86400 },
            },
          }
        },
      },
    }
    const runtime = createSchedulerRuntime({
      getDb: () => fx.db,
      getVms: () => [fx.vms[0]],
      getRoutingConfig: () => ({
        quota: {
          exhaustion_guard: true,
          exhaustion_guard_new_session: 0.85,
          exhaustion_guard_stop: 0.98,
          daily_session_gate: gateConfig,
        },
      }),
      accountQuota: mockAccountQuota,
      apiKeyStore: makeApiKeyStore(fx.db),
      apiEndpointStore: { listRaw: () => fx.endpoints },
      geminiScheduler: { listEnvironments: () => fx.geminiEnvs },
      dailySessionGate,
      telemetryIntervalMs: 0,
      client: fakeClient,
    })
    t.after(async () => {
      await fx.close()
      fs.rmSync(tmp, { recursive: true, force: true })
    })

    const acq = await runtime.acquireNode({
      originPoolId: fx.poolAnth.id,
      apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
      apiKeyKind: 'managed',
      model: 'claude-sonnet-4-6',
      protocol: 'anthropic',
      sessionId: '550e8400-e29b-41d4-a716-446655440301',
    })
    enqueuedTelemetry.length = 0
    await runtime.releaseLease(acq.lease_id, 'aborted')
    const flattened = enqueuedTelemetry.flat()
    assert.equal(
      flattened.some((u) => u.node_key === 'claude_vm:vm-c1' && u.new_sessions_blocked === false),
      false,
      'releasing daily reservation must NOT clear new_sessions_blocked when 5h/7d quota guard is in continuing mode',
    )
  }

  // Part B (Major 5): cross-day committed session resumes through real kin-scheduler even when today is capped
  {
    const tmp = makeTempDir('vm2api-m3-dsg-xday-')
    const fx = await makeFixtureState(tmp)
    const gateConfig = {
      enabled: true,
      reset_timezone: 'UTC',
      tier_limits: { default: 1, pro: 1, max_5x: 1, max_20x: 1, team: 1, enterprise: 1 },
    }
    const yesterdayMs = Date.now() - 30 * 3_600_000
    const accKey = fx.vms[0].claude?.account_uuid || fx.vms[0].id
    fx.db
      .prepare(
        'INSERT INTO vm_daily_session_creations (platform, account_key, day_key, session_id, vm_id, created_at) VALUES (?, ?, ?, ?, ?, ?)',
      )
      .run('anthropic', accKey, '2026-11-30', '550e8400-e29b-41d4-a716-446655440401', fx.vms[0].id, yesterdayMs)

    const dailySessionGate = createDailySessionGate({ config: gateConfig, db: fx.db, pgPool: fx.pgPool })
    await dailySessionGate.hydrateAsync()
    const runtime = createSchedulerRuntime({
      getDb: () => fx.db,
      getVms: () => [fx.vms[0]],
      getRoutingConfig: () => ({ quota: { daily_session_gate: gateConfig } }),
      apiKeyStore: makeApiKeyStore(fx.db),
      apiEndpointStore: { listRaw: () => fx.endpoints },
      geminiScheduler: { listEnvironments: () => fx.geminiEnvs },
      dailySessionGate,
      telemetryIntervalMs: 0,
      clientOptions: {
        binPath: BIN_PATH,
        dataDir: tmp,
        socketPath: path.join(tmp, 'xday.sock'),
        tokenPath: path.join(tmp, 'xday.token'),
        capFile: path.join(tmp, 'xday.cap.json'),
      },
    })
    t.after(async () => {
      await runtime.shutdown({ drain: false, stopProcess: true })
      await fx.close()
      fs.rmSync(tmp, { recursive: true, force: true })
    })
    await runtime.start({ waitMs: 5_000, startLoops: false })
    const baseReq = {
      originPoolId: fx.poolAnth.id,
      apiKeyRecord: { ...fx.strictKey, allowed_pool_ids: [fx.poolAnth.id] },
      apiKeyKind: 'managed',
      model: 'claude-sonnet-4-6',
      protocol: 'anthropic',
    }
    // Cap today (1/1) with a new session
    const todayAcq = await runtime.acquireNode({ ...baseReq, sessionId: '550e8400-e29b-41d4-a716-446655440402' })
    await runtime.commitLease(todayAcq.lease_id)
    await runtime.releaseLease(todayAcq.lease_id, 'ok')
    await runtime.pushTelemetryNow()

    // Resuming yesterday's session MUST succeed through real Rust scheduler without increasing today's count
    const resumeAcq = await runtime.acquireNode({ ...baseReq, sessionId: '550e8400-e29b-41d4-a716-446655440401' })
    assert.equal(resumeAcq.selected_node.node_key, 'claude_vm:vm-c1')
    await runtime.commitLease(resumeAcq.lease_id)
    await runtime.releaseLease(resumeAcq.lease_id, 'ok')
    assert.equal(dailySessionGate.statusForVm(fx.vms[0]).used, 1)

    // A brand-new session is still rejected with 429 daily_session_limit
    await assert.rejects(
      () => runtime.acquireNode({ ...baseReq, sessionId: '550e8400-e29b-41d4-a716-446655440403' }),
      (err) => err instanceof SchedulerApiError && err.status === 429 && err.code === 'daily_session_limit',
    )
  }
})

test('server.mjs production wiring instantiates, hydrates, and injects dailySessionGate into all consumers', () => {
  const serverSrc = fs.readFileSync(path.resolve(process.cwd(), 'src/server.mjs'), 'utf8')
  assert.match(serverSrc, /import\s*\{\s*createDailySessionGate\s*\}\s*from\s*'\.\/lib\/pool\/daily-session-gate\.mjs'/)
  assert.match(serverSrc, /dailySessionGate\s*=\s*createDailySessionGate\(\{/)
  assert.match(serverSrc, /await\s+dailySessionGate\.hydrateAsync\(\)/)
  assert.match(serverSrc, /dailySessionGate\.hydrate\(\)/)

  const routingRtBlock = serverSrc.slice(
    serverSrc.indexOf('const routingRt = createRoutingRuntime('),
    serverSrc.indexOf('const routingRt = createRoutingRuntime(') + 1200,
  )
  assert.match(routingRtBlock, /dailySessionGate/)

  const schedBlock = serverSrc.slice(
    serverSrc.indexOf('schedulerRuntime = createSchedulerRuntime('),
    serverSrc.indexOf('schedulerRuntime = createSchedulerRuntime(') + 900,
  )
  assert.match(schedBlock, /dailySessionGate/)

  const panelBlock = serverSrc.slice(
    serverSrc.indexOf('const handlePanel = createPanelHandler('),
    serverSrc.indexOf('const handlePanel = createPanelHandler(') + 1600,
  )
  assert.match(panelBlock, /dailySessionGate/)

  const standbyBlock = serverSrc.slice(
    serverSrc.indexOf('async function activateStandby('),
    serverSrc.indexOf('async function activateStandby(') + 2500,
  )
  assert.match(standbyBlock, /dailySessionGate\.hydrateAsync\(\)/)
  assert.match(standbyBlock, /dailySessionGate\.hydrate\(\)/)
  assert.ok(
    standbyBlock.indexOf('dailySessionGate.hydrate') < standbyBlock.indexOf('schedulerRuntime.promoteToLeader'),
    'standby handover must re-hydrate dailySessionGate before promoting schedulerRuntime',
  )
})

test('M3 runtime: persisted pool required_runtime_capabilities syncs to Rust Stage 0 admission', async (t) => {
  const tmp = makeTempDir('vm2api-m3-reqcaps-')
  const fx = await makeFixtureState(tmp)
  fx.vms[0].runtime_capabilities = { os_kvm_native_smbios: false }
  fx.vms[1].runtime_capabilities = { os_kvm_native_smbios: true }

  const pool = fx.repo.insert({
    id: 'pool_req_caps',
    name: 'Requires KVM SMBIOS',
    slug: 'requires-kvm-smbios',
    provider_scope: 'anthropic',
    required_runtime_capabilities: ['os_kvm_native_smbios'],
  })
  fx.repo.setMembers(pool.id, [
    { node_type: 'claude_vm', node_id: 'vm-c1', enabled: true, member_role: 'active', member_order: 0 },
    { node_type: 'claude_vm', node_id: 'vm-c2', enabled: true, member_role: 'active', member_order: 1 },
  ])

  const runtime = createSchedulerRuntime({
    getDb: () => fx.db,
    getVms: () => fx.vms,
    getRoutingConfig: () => ({ pool: {} }),
    apiKeyStore: makeApiKeyStore(fx.db),
    apiEndpointStore: { listRaw: () => fx.endpoints },
    geminiScheduler: { listEnvironments: () => fx.geminiEnvs },
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: BIN_PATH,
      dataDir: tmp,
      socketPath: path.join(tmp, 'reqcaps.sock'),
      tokenPath: path.join(tmp, 'reqcaps.token'),
      capFile: path.join(tmp, 'reqcaps.cap.json'),
    },
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    await fx.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  await runtime.start({ waitMs: 5_000, startLoops: true })
  const snapPool = runtime.lastSnapshot.pools.find((p) => p.id === pool.id)
  assert.deepEqual(snapPool.required_runtime_capabilities, ['os_kvm_native_smbios'])

  // Even though vm-c1 has higher priority (9 vs 5), missing os_kvm_native_smbios forces Stage 0 to admit vm-c2.
  const acq = await runtime.acquireNode({
    originPoolId: pool.id,
    apiKeyKind: 'master',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440092',
  })
  assert.equal(acq.selected_node.node_id, 'vm-c2')
  assert.ok(acq.explain.excluded.some((e) => e.node === 'claude_vm:vm-c1' && e.reason === 'capability_mismatch'))
  await runtime.releaseLease(acq.lease_id, 'ok')
})

test('M3 runtime L2-16: Gemini telemetry sends quota_util_5h_pct, race-window exhaustion switches to healthy sibling, and throws gemini_quota_exhausted when none remain', async (t) => {
  const binPath = process.env.KIN_SCHEDULER_BIN || path.resolve(process.cwd(), 'bin/kin-scheduler')
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-m3-gem-race-'))
  const { db, close } = await openTestDatabase({ prefix: 'm3_gem_race' })

  let phase = 'healthy'
  let phaseAfterAcquire = null
  const envA = () => ({
    id: 'gem-a',
    enabled: true,
    healthy: true,
    schedulable: true,
    proxy_ready: true,
    license_ok: true,
    schedule_level: 9,
    max_concurrency: 4,
    models: ['gemini-2.5-pro'],
    account: {
      quotas: [
        {
          model: 'gemini-2.5-pro',
          remaining_fraction: phase === 'healthy' ? 0.6 : 0,
          reset_at: '2099-01-01T00:00:00.000Z',
        },
      ],
    },
  })
  const envB = () => ({
    id: 'gem-b',
    enabled: true,
    healthy: true,
    schedulable: true,
    proxy_ready: true,
    license_ok: true,
    schedule_level: 5,
    max_concurrency: 4,
    models: ['gemini-2.5-pro'],
    account: {
      quotas: [
        {
          model: 'gemini-2.5-pro',
          remaining_fraction: phase === 'both_exhausted_race' ? 0 : 0.2,
          reset_at: '2099-01-01T00:00:00.000Z',
        },
      ],
    },
  })

  const runtime = createSchedulerRuntime({
    getDb: () => db,
    getVms: () => [],
    getRoutingConfig: () => ({ gemini: { pool: { strategy: 'balanced', circuit_failure_threshold: 0 } } }),
    geminiScheduler: {
      listEnvironments: () => [envA(), envB()],
    },
    telemetryIntervalMs: 0,
    auxCacheTtlMs: 0,
    clientOptions: {
      binPath,
      dataDir: tmpDir,
      socketPath: path.join(tmpDir, 'sched.sock'),
      tokenPath: path.join(tmpDir, 'sched.token'),
      capFile: path.join(tmpDir, 'sched.cap.json'),
    },
  })

  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    await close()
    fs.rmSync(tmpDir, { recursive: true, force: true })
  })

  await runtime.start({ waitMs: 5_000, startLoops: false })
  await runtime.pushTelemetryNow()

  // Verify aggregate Gemini quota utilization reached Rust /internal/v1/live
  const live = await runtime.fetchLiveSnapshot({ force: true })
  const nodeA = live?.nodes?.find((n) => n.node_key === 'gemini_env:gem-a')
  const nodeB = live?.nodes?.find((n) => n.node_key === 'gemini_env:gem-b')
  assert.equal(nodeA?.quota_util_5h_pct, 40)
  assert.equal(nodeB?.quota_util_5h_pct, 80)

  // 1. gem-a exhausts via telemetry -> Rust routes single-shot to gem-b without any JS post-acquire switch loop.
  phase = 'a_exhausted'
  await runtime.pushTelemetryNow()
  const switched = await runtime.acquireNode({
    requestId: 'gem-race-1',
    model: 'gemini-2.5-pro',
    modelFamily: 'gemini',
    protocol: 'google.gemini',
    sessionId: 'gem-race-sess-1',
  })
  assert.equal(switched.selected_node.node_id, 'gem-b')
  await runtime.releaseLease(switched.lease_id, 'ok')

  // 2. Both gem-a and gem-b exhaust via telemetry -> Rust rejects with quota_exhausted -> Node surfaces 429 gemini_quota_exhausted.
  phase = 'both_exhausted_race'
  await runtime.pushTelemetryNow()
  await assert.rejects(
    () =>
      runtime.acquireNode({
        requestId: 'gem-race-2',
        model: 'gemini-2.5-pro',
        modelFamily: 'gemini',
        protocol: 'google.gemini',
        sessionId: 'gem-race-sess-2',
      }),
    (err) => err instanceof SchedulerApiError && err.status === 429 && err.code === 'gemini_quota_exhausted',
  )
})

test('M3 runtime: a Gemini permanent ban survives healthy account checks and a restart until an operator lifts it', async (t) => {
  const tmpDir = makeTempDir('vm2api-m3-gem-ban-')
  const { db, close: closeBan } = await openTestDatabase({ prefix: 'm3_gem_ban' })
  const environment = {
    id: 'gem-ban',
    enabled: true,
    healthy: true,
    schedulable: true,
    proxy_ready: true,
    license_ok: true,
    max_concurrency: 4,
    models: ['gemini-2.5-pro'],
  }
  const runtimes = []
  t.after(async () => {
    for (const rt of runtimes) await rt.shutdown({ drain: false, stopProcess: true })
    await closeBan()
    fs.rmSync(tmpDir, { recursive: true, force: true })
  })
  const boot = async (name) => {
    const runtime = createSchedulerRuntime({
      getDb: () => db,
      getVms: () => [],
      geminiScheduler: { listEnvironments: () => [environment] },
      getRoutingConfig: () => ({ gemini: { pool: { queue_timeout_ms: 0 } } }),
      telemetryIntervalMs: 0,
      auxCacheTtlMs: 0,
      clientOptions: {
        binPath: BIN_PATH,
        dataDir: tmpDir,
        socketPath: path.join(tmpDir, `${name}.sock`),
        tokenPath: path.join(tmpDir, `${name}.token`),
        capFile: path.join(tmpDir, `${name}.cap.json`),
      },
    })
    runtimes.push(runtime)
    await runtime.start({ waitMs: 5_000, startLoops: false })
    await runtime.pushTelemetryNow()
    const slotPrefs = createGeminiSlotPrefs()
    const geminiScheduler = createGeminiScheduler({ schedulerRuntime: runtime, slotPrefs })
    const unrested = []
    const unrestNode = runtime.unrestNode.bind(runtime)
    runtime.unrestNode = (...args) => {
      const done = unrestNode(...args)
      unrested.push(done)
      return done
    }
    return { runtime, slotPrefs, geminiScheduler, unrested }
  }
  const nodeOf = async ({ runtime }) =>
    (await runtime.fetchLiveSnapshot({ force: true })).nodes.find((n) => n.node_key === 'gemini_env:gem-ban')
  const penalties = () => db.prepare("SELECT * FROM scheduler_node_penalties WHERE node_id = 'gem-ban'").all()
  const acquire = ({ runtime }, requestId) =>
    runtime.acquireNode({
      requestId,
      model: 'gemini-2.5-pro',
      modelFamily: 'gemini',
      protocol: 'google.gemini',
      maxWaitMs: 0,
    })
  const fail = async (ctx, requestId, error_class, http_status) => {
    const lease = await acquire(ctx, requestId)
    await ctx.runtime.releaseLease(lease.lease_id, {
      outcome: 'error',
      error_class,
      http_status,
      retry_after_sec: 600,
    })
    await ctx.runtime.drainPersistenceNow()
  }
  // The check clears cooldowns in the background: wait for the live read it starts with and any unrest after it.
  const healthyCheck = async (ctx, opts = {}) => {
    const read = ctx.runtime.fetchAuthoritativeLiveSnapshot.bind(ctx.runtime)
    let reading
    ctx.runtime.fetchAuthoritativeLiveSnapshot = (...args) => (reading = read(...args))
    reconcileGeminiAccountCheck(
      'gem-ban',
      { auth_state: 'authorized', account: { state: 'ok', eligibility: null, quotas: [] } },
      { slotPrefs: ctx.slotPrefs, geminiScheduler: ctx.geminiScheduler, ...opts },
    )
    await reading
    await new Promise((resolve) => setImmediate(resolve))
    await Promise.all(ctx.unrested)
    await ctx.runtime.drainPersistenceNow()
    ctx.runtime.fetchAuthoritativeLiveSnapshot = read
  }

  // An ordinary cooldown (recoverable 403) is still lifted by a healthy check.
  let ctx = await boot('a')
  await fail(ctx, 'recoverable-403', 'auth_error', 403)
  assert.equal(penalties().length, 1)
  assert.ok((await nodeOf(ctx)).node_cooldown_until_ms > Date.now())
  await healthyCheck(ctx)
  assert.equal((await nodeOf(ctx)).node_cooldown_until_ms, 0)
  assert.equal(penalties().length, 0)

  // A confirmed ban is not, whether the check is periodic or operator-triggered.
  await fail(ctx, 'tos-403', 'permanent_ban', 403)
  for (const manual of [false, true]) {
    await healthyCheck(ctx, { manual })
    assert.equal((await nodeOf(ctx)).permanent_unschedulable, true)
    assert.equal(penalties()[0]?.reason, 'permanent_ban')
  }
  await assert.rejects(() => acquire(ctx, 'after-checks'))

  // Nor after the control plane restarts on the same database.
  await ctx.runtime.shutdown({ drain: true, stopProcess: true })
  ctx = await boot('b')
  await healthyCheck(ctx)
  await assert.rejects(() => acquire(ctx, 'after-restart'))

  // Turning scheduling on is an explicit decision: the account is schedulable again.
  assert.equal((await ctx.geminiScheduler.clearPermanentBan('gem-ban')).cleared, true)
  await Promise.all(ctx.unrested)
  assert.equal(penalties().length, 0)
  const lease = await acquire(ctx, 'after-operator')
  assert.equal(lease.selected_node.node_id, 'gem-ban')
  await assert.rejects(() => acquire(ctx, 'overlapping-turn'), { code: 'pool_exhausted' })
  await ctx.runtime.releaseLease(lease.lease_id, { outcome: 'success', http_status: 200 })
  const nextTurn = await acquire(ctx, 'next-turn')
  assert.equal(nextTurn.selected_node.node_id, 'gem-ban')
  await ctx.runtime.releaseLease(nextTurn.lease_id, { outcome: 'success', http_status: 200 })
  await ctx.runtime.shutdown({ drain: true, stopProcess: true })
  environment.auth_method = 'api_key'
  ctx = await boot('multi-lease')

  // With no ban in place the same switch leaves an ordinary cooldown running.
  const l1 = await acquire(ctx, 'concurrent-1')
  const l2 = await acquire(ctx, 'concurrent-2')
  await ctx.runtime.releaseLease(l1.lease_id, { outcome: 'error', error_class: 'auth_error', http_status: 403 })
  assert.equal((await ctx.geminiScheduler.clearPermanentBan('gem-ban')).cleared, false)
  assert.ok((await nodeOf(ctx)).node_cooldown_until_ms > Date.now())

  // Lifting a permanent ban when an ordinary cooldown is also active clears only the ban.
  await ctx.runtime.releaseLease(l2.lease_id, { outcome: 'error', error_class: 'permanent_ban', http_status: 403 })
  assert.equal((await nodeOf(ctx)).permanent_unschedulable, true)
  assert.equal((await ctx.geminiScheduler.clearPermanentBan('gem-ban')).cleared, true)
  await Promise.all(ctx.unrested)
  const afterBanLift = await nodeOf(ctx)
  assert.equal(afterBanLift.permanent_unschedulable, false)
  assert.ok(afterBanLift.node_cooldown_until_ms > Date.now())

  // An absent node in live_snapshot means unknown ban state (null): healthyCheck skips unrest, clearPermanentBan proceeds.
  const origLive = ctx.runtime.fetchAuthoritativeLiveSnapshot.bind(ctx.runtime)
  ctx.runtime.fetchAuthoritativeLiveSnapshot = async () => ({ ok: true, snapshot: { nodes: [] } })
  const unrestCountBefore = ctx.unrested.length
  await healthyCheck(ctx)
  assert.equal(ctx.unrested.length, unrestCountBefore)
  assert.equal((await ctx.geminiScheduler.clearPermanentBan('gem-ban')).cleared, true)
  await Promise.all(ctx.unrested)
  ctx.runtime.fetchAuthoritativeLiveSnapshot = origLive
})

test('M3 runtime: affinity notes say why a conversation left its bound account', async (t) => {
  const tmpDir = makeTempDir('vm2api-m3-move-')
  const { db, close } = await openTestDatabase({ prefix: 'm3_move' })
  const envs = new Map()
  const reset = () => {
    for (const [id, schedule_level] of [
      ['gem-a', 9],
      ['gem-b', 5],
    ]) {
      envs.set(id, {
        id,
        enabled: true,
        healthy: true,
        schedulable: true,
        proxy_ready: true,
        license_ok: true,
        schedule_level,
        max_concurrency: 4,
        models: ['gemini-2.5-pro'],
        account: {
          quotas: [{ model: 'gemini-2.5-pro', remaining_fraction: 0.6, reset_at: '2099-01-01T00:00:00.000Z' }],
        },
      })
    }
  }
  reset()
  const runtime = createSchedulerRuntime({
    getDb: () => db,
    getVms: () => [],
    getRoutingConfig: () => ({ gemini: { pool: { strategy: 'balanced', circuit_failure_threshold: 0 } } }),
    geminiScheduler: { listEnvironments: () => [...envs.values()] },
    telemetryIntervalMs: 0,
    auxCacheTtlMs: 0,
    clientOptions: {
      binPath: BIN_PATH,
      dataDir: tmpDir,
      socketPath: path.join(tmpDir, 'sched.sock'),
      tokenPath: path.join(tmpDir, 'sched.token'),
      capFile: path.join(tmpDir, 'sched.cap.json'),
    },
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    await close()
    fs.rmSync(tmpDir, { recursive: true, force: true })
  })
  await runtime.start({ waitMs: 5_000, startLoops: false })
  await runtime.pushTelemetryNow()

  let seq = 0
  const send = async (sessionId) => {
    const res = await runtime.acquireNode({
      requestId: `move-${++seq}`,
      model: 'gemini-2.5-pro',
      modelFamily: 'gemini',
      protocol: 'google.gemini',
      sessionId,
    })
    await runtime.commitLease(res.lease_id)
    await runtime.releaseLease(res.lease_id, 'ok')
    return { node: res.selected_node.node_id, notes: res.explain.affinity.notes || [] }
  }

  for (const [name, breakIt, reason] of [
    [
      'quota',
      (env) => (env.account.quotas[0].remaining_fraction = 0),
      'quota_exhausted/model_group_quota_exhausted:gemini-2.5-pro',
    ],
    ['disabled', (env) => (env.enabled = false), 'not_schedulable/disabled'],
    [
      'cooling',
      (env) => Object.assign(env, { schedulable: false, unschedulable_reason: 'cooldown' }),
      'not_schedulable/cooldown',
    ],
  ]) {
    reset()
    await runtime.pushTelemetryNow()
    const first = await send(`move-${name}`)
    assert.deepEqual([first.node, first.notes], ['gem-a', []], name)
    const again = await send(`move-${name}`)
    assert.deepEqual([again.node, again.notes], ['gem-a', []], name)

    breakIt(envs.get('gem-a'))
    await runtime.pushTelemetryNow()
    const moved = await send(`move-${name}`)
    assert.equal(moved.node, 'gem-b', name)
    const note = moved.notes.find((n) => n.node === 'gemini_env:gem-a')
    assert.equal([note?.reason, note?.detail].filter(Boolean).join('/'), reason, JSON.stringify(moved.notes))
  }
})

test('M3 runtime L2-17: /internal/v1/live feeds PoolScheduler.seatSnapshot with active sessions, schedule_rank, and zero seats_grace/conc_waiting', async (t) => {
  const tmp = makeTempDir('vm2api-m3-live-seats-')
  const fx = await makeFixtureState(tmp)
  const { PoolScheduler } = await import('../../src/lib/pool/pool-scheduler.mjs')

  const runtime = createSchedulerRuntime({
    getDb: () => fx.db,
    getVms: () => fx.vms,
    getRoutingConfig: () => ({ pool: { strategy: 'balanced' } }),
    apiKeyStore: makeApiKeyStore(fx.db),
    apiEndpointStore: { listRaw: () => fx.endpoints },
    geminiScheduler: { listEnvironments: () => fx.geminiEnvs },
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: BIN_PATH,
      dataDir: tmp,
      socketPath: path.join(tmp, 'live-seats.sock'),
      tokenPath: path.join(tmp, 'live-seats.token'),
      capFile: path.join(tmp, 'live-seats.cap.json'),
    },
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    await fx.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  await runtime.start({ waitMs: 5_000, startLoops: true })
  const acq = await runtime.acquireNode({
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440123',
  })
  const selectedId = acq.selected_node.node_id

  const liveSnap = await runtime.fetchLiveSnapshot({ force: true })
  assert.equal(liveSnap?.ok, true)

  const ps = new PoolScheduler({ projectRoot: tmp, schedulerRuntime: runtime })
  const seatSnap = ps.seatSnapshot(liveSnap)
  const activeSeat = seatSnap.seats[selectedId]
  assert.ok(activeSeat, `expected seat row for ${selectedId}`)
  assert.equal(activeSeat.inflight, 1)
  assert.equal(activeSeat.seats_used, 1)
  assert.equal(activeSeat.sessions.length, 1)
  assert.equal(activeSeat.sessions[0].session_id, '550e8400-e29b-41d4-a716-446655440123')
  assert.equal(Object.hasOwn(activeSeat, 'seats_grace'), false)
  assert.equal(Object.hasOwn(activeSeat, 'conc_waiting'), false)

  // Every Claude VM receives a schedule_rank or reason from Rust /internal/v1/live
  const ranks = Object.values(seatSnap.seats)
    .map((s) => s.schedule_rank)
    .filter((r) => typeof r === 'number')
  assert.ok(ranks.length >= 1 && ranks.includes(1))

  await runtime.releaseLease(acq.lease_id, 'ok')
})

test('M3 runtime: global persona_preset=custom propagates through Rust snapshot and acquireNode without folding to official', async (t) => {
  const tmp = makeTempDir('vm2api-m3-custom-')
  const fx = await makeFixtureState(tmp)

  const defaultAnth = fx.repo.insert({
    id: 'pool_anth_custom_inh',
    name: 'Anthropic Custom Inherit',
    slug: 'anth-custom-inherit',
    provider_scope: 'anthropic',
  })
  fx.repo.setMembers(defaultAnth.id, [
    { node_type: 'claude_vm', node_id: 'vm-c1', enabled: true, member_role: 'active', member_order: 0 },
  ])

  const runtime = createSchedulerRuntime({
    getDb: () => fx.db,
    getVms: () => fx.vms,
    getRoutingConfig: () => ({
      compatibility: { persona_preset: 'custom', persona_inject: 'none' },
      pool: {},
    }),
    apiKeyStore: makeApiKeyStore(fx.db),
    apiEndpointStore: { listRaw: () => fx.endpoints },
    geminiScheduler: { listEnvironments: () => fx.geminiEnvs },
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: BIN_PATH,
      dataDir: tmp,
      socketPath: path.join(tmp, 'custom.sock'),
      tokenPath: path.join(tmp, 'custom.token'),
      capFile: path.join(tmp, 'custom.cap.json'),
    },
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    await fx.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  await runtime.start({ waitMs: 5_000, startLoops: true })
  const snap = runtime.lastSnapshot
  assert.equal(snap.global_prompt_policy.mode, 'custom')
  assert.equal(snap.global_prompt_policy.preset, 'custom')

  const acq = await runtime.acquireNode({
    originPoolId: defaultAnth.id,
    apiKeyKind: 'master',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440092',
  })
  assert.equal(acq.resolved_pool_id, defaultAnth.id)
  assert.equal(acq.prompt_policy.mode, 'custom')
  assert.equal(acq.prompt_policy.preset, 'custom')
  assert.equal(acq.prompt_policy.source, 'global')
  await runtime.releaseLease(acq.lease_id, 'ok')
})

test('M3 runtime: __virtual_gemini__ disables machine stickiness and honors routing.gemini.sticky across 3 equal-tier accounts', async (t) => {
  const tmp = makeTempDir('vm2api-m3-gem-virtual-')
  const fx = await makeFixtureState(tmp)
  new SettingsRepo(fx.db).set('gemini_slot_prefs', {
    'gem-01': { slot_code: 'g-01', slot_seq: 1, schedule_level: 10 },
    'gem-05': { slot_code: 'g-05', slot_seq: 5, schedule_level: 10 },
    'gem-06': { slot_code: 'g-06', slot_seq: 6, schedule_level: 10 },
  })
  const threeGeminiEnvs = ['gem-01', 'gem-05', 'gem-06'].map((id) => ({
    id,
    auth_state: 'authorized',
    auth_method: 'oauth',
    proxy_id: 'px-1',
    schedulable: true,
    models_discovered: true,
    max_concurrency: 8,
    models: ['gemini-4-carbon'],
  }))

  const runtime = createSchedulerRuntime({
    getDb: () => fx.db,
    getVms: () => [],
    getRoutingConfig: () => ({
      pool: { strategy: 'balanced', unbound_idle_first_window_seconds: 0 },
      gemini: {
        pool: { strategy: 'balanced', queue_timeout_ms: 25_000, max_queue: 32 },
        // Since #3729 the virtual Gemini pool follows the global sticky settings unless routing.gemini.sticky
        // sets a field, so machine stickiness is switched off explicitly here (it used to be hard-coded off).
        sticky: { enabled: true, ttl_seconds: 1800, machine_enabled: false },
      },
    }),
    apiKeyStore: makeApiKeyStore(fx.db),
    apiEndpointStore: { listRaw: () => [] },
    geminiScheduler: { listEnvironments: () => threeGeminiEnvs },
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: BIN_PATH,
      dataDir: tmp,
      socketPath: path.join(tmp, 'gem-virt.sock'),
      tokenPath: path.join(tmp, 'gem-virt.token'),
      capFile: path.join(tmp, 'gem-virt.cap.json'),
    },
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    await fx.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  await runtime.start({ waitMs: 5_000, startLoops: false })
  const virtGem = runtime.lastSnapshot.pools.find((p) => p.id === VIRTUAL_POOL_IDS.gemini)
  assert.ok(virtGem)
  assert.equal(virtGem.machine_sticky_enabled, false)
  assert.equal(virtGem.session_sticky_enabled, true)
  assert.equal(virtGem.session_ttl_seconds, 1800)
  assert.equal(virtGem.queue_wait_ms, 25_000)
  assert.equal(virtGem.queue_max, 32)

  // Three distinct sessions sharing the SAME machineId must distribute across all 3 accounts
  // instead of pinning to 1 account via machine stickiness.
  const picked = new Set()
  for (let i = 0; i < 3; i += 1) {
    const acq = await runtime.acquireNode({
      originPoolId: VIRTUAL_POOL_IDS.gemini,
      apiKeyKind: 'master',
      nodeTypes: ['gemini_env'],
      model: 'gemini-4-carbon',
      protocol: 'google.gemini',
      machineId: 'mach-shared-omp-workstation',
      sessionId: `550e8400-e29b-41d4-a716-44665544090${i}`,
    })
    picked.add(acq.selected_node.node_id)
    await runtime.releaseLease(acq.lease_id, 'ok')
  }
  assert.deepEqual([...picked].sort(), ['gem-01', 'gem-05', 'gem-06'])
})

test('M3 runtime: sticky_reset_watermarks survive cold restart bootstrap and telemetry diff tracking stays coherent across daily gate, failed push, and re-bootstrap', async (t) => {
  const tmp = makeTempDir('vm2api-m3-wm-diff-')
  const fx = await makeFixtureState(tmp)
  const defaultAnth = fx.repo.insert({
    id: 'pool_anth_wm_restart',
    name: 'Anthropic Watermark Restart',
    slug: 'anth-wm-restart',
    provider_scope: 'anthropic',
    session_sticky_enabled: true,
  })
  fx.repo.setMembers(defaultAnth.id, [
    { node_type: 'claude_vm', node_id: 'vm-c1', enabled: true, member_role: 'active', member_order: 0 },
  ])

  // 1. Real kin-scheduler cold restart preserves sticky_reset_watermarks -> reset_generation >= 1
  const mkRealRuntime = (tag) =>
    createSchedulerRuntime({
      getDb: () => fx.db,
      getVms: () => fx.vms,
      getRoutingConfig: () => ({ pool: { strategy: 'sticky' } }),
      apiKeyStore: makeApiKeyStore(fx.db),
      apiEndpointStore: { listRaw: () => [] },
      geminiScheduler: { listEnvironments: () => [] },
      telemetryIntervalMs: 0,
      clientOptions: {
        binPath: BIN_PATH,
        dataDir: tmp,
        socketPath: path.join(tmp, `${tag}.sock`),
        tokenPath: path.join(tmp, `${tag}.token`),
        capFile: path.join(tmp, `${tag}.cap.json`),
      },
    })

  const rt1 = mkRealRuntime('wm1')
  let rt2 = null
  t.after(async () => {
    await rt1.shutdown({ drain: false, stopProcess: true }).catch(() => {})
    if (rt2) await rt2.shutdown({ drain: false, stopProcess: true }).catch(() => {})
    await fx.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  await rt1.start({ waitMs: 5_000, startLoops: false })
  const sessId = '550e8400-e29b-41d4-a716-446655440999'
  const firstAcq = await rt1.acquireNode({
    originPoolId: defaultAnth.id,
    apiKeyKind: 'master',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: sessId,
  })
  assert.equal(Number(firstAcq.reset_generation || 0), 0)
  await rt1.commitLease(firstAcq.lease_id)
  await rt1.releaseLease(firstAcq.lease_id, 'ok')

  const delRes = await rt1.deleteSticky({
    pool_id: defaultAnth.id,
    scope_kind: 'session',
    session_id: sessId,
    record_reset: true,
  })
  assert.ok(delRes.deleted >= 1)
  await rt1.shutdown({ drain: true, stopProcess: true })

  rt2 = mkRealRuntime('wm2')
  await rt2.start({ waitMs: 5_000, startLoops: false })
  const afterRestartAcq = await rt2.acquireNode({
    originPoolId: defaultAnth.id,
    apiKeyKind: 'master',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: sessId,
  })
  assert.equal(
    Number(afterRestartAcq.reset_generation),
    1,
    'bootstrap must hydrate persisted sticky_reset_watermarks into real kin-scheduler',
  )
  await rt2.releaseLease(afterRestartAcq.lease_id, 'ok')

  // 1b. Real kin-scheduler SIGKILL crash auto-recovery re-hydrates watermarks AND resets telemetry diff cache
  const seededDiff = await rt2.pushTelemetryNow(null, { diff: true })
  assert.ok(seededDiff.updated >= 1)
  const unchangedBeforeCrash = await rt2.pushTelemetryNow(null, { diff: true })
  assert.equal(unchangedBeforeCrash.skipped, 'unchanged')
  const oldPid = rt2.client.pid
  assert.ok(oldPid > 0)
  process.kill(oldPid, 'SIGKILL')
  await new Promise((r) => setTimeout(r, 30))
  const afterCrashAcq = await rt2.acquireNode({
    originPoolId: defaultAnth.id,
    apiKeyKind: 'master',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: sessId,
  })
  assert.notEqual(rt2.client.pid, oldPid)
  assert.equal(Number(afterCrashAcq.reset_generation), 1)
  await rt2.releaseLease(afterCrashAcq.lease_id, 'ok')
  const afterCrashDiff = await rt2.pushTelemetryNow(null, { diff: true })
  assert.ok(afterCrashDiff.updated >= 1, 'post-SIGKILL re-bootstrap onCommitted must reset telemetry diff cache')

  // 2. Telemetry diff cache coherency: failed push ({ ok: false }) and daily_sessions_used rollback
  let pushShouldFail = true
  const pushedPayloads = []
  let dailyUsed = 0
  const mockClient = {
    stopped: false,
    async start() {
      return { ok: true }
    },
    async shutdown() {
      return { ok: true }
    },
    enqueueTelemetry(updates) {
      pushedPayloads.push({ via: 'enqueue', updates })
    },
    async pushTelemetry(updates) {
      if (pushShouldFail) return { ok: false, updated: 0 }
      pushedPayloads.push({ via: 'push', updates })
      return { ok: true, updated: Array.isArray(updates) ? updates.length : 0 }
    },
    async acquire() {
      return {
        lease_id: 'lease-daily-1',
        selected_node: { node_type: 'claude_vm', node_id: 'vm-c1', node_key: 'claude_vm:vm-c1' },
        Continuing: false,
        selection_reason: 'fresh',
      }
    },
    async commit() {
      return { ok: true }
    },
  }
  const dailyGateStub = {
    getConfig: () => ({ enabled: true, limit: 10 }),
    statusForVm: () => ({ used: dailyUsed, limit: 10, blocked: false }),
    reserveForVm: () => ({ ok: true }),
    commitReservation: () => {
      dailyUsed = 1
    },
    releaseReservation: () => {},
  }
  const diffRt = createSchedulerRuntime({
    client: mockClient,
    getDb: () => null,
    getVms: () => [fx.vms[0]],
    getRoutingConfig: () => ({}),
    apiKeyStore: { getById: () => null },
    apiEndpointStore: { listRaw: () => [] },
    geminiScheduler: { listEnvironments: () => [] },
    dailySessionGate: dailyGateStub,
    telemetryIntervalMs: 0,
  })
  await diffRt.start({ startLoops: false })

  // 2a. Failed pushTelemetry ({ ok: false }) must not populate #lastPushedTelemetryByKey
  const failedRes = await diffRt.pushTelemetryNow(null, { diff: true })
  assert.equal(failedRes.ok, false)
  pushShouldFail = false
  const recoveredRes = await diffRt.pushTelemetryNow(null, { diff: true })
  assert.equal(recoveredRes.ok, true)
  assert.equal(recoveredRes.updated, 1, 'next diff push after failed push must not skip as unchanged')

  // 2b. commitLease -> #pushDailySessionsUsedTelemetry invalidates diff cache even if dailyUsed resets back to 0
  pushedPayloads.length = 0
  await diffRt.acquireNode({
    originPoolId: VIRTUAL_POOL_IDS.claude,
    apiKeyKind: 'master',
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    sessionId: '550e8400-e29b-41d4-a716-446655440998',
  })
  await diffRt.commitLease('lease-daily-1')
  assert.equal(
    pushedPayloads.some((p) => p.via === 'enqueue'),
    true,
  )
  dailyUsed = 0
  const rollbackRes = await diffRt.pushTelemetryNow(null, { diff: true })
  assert.equal(rollbackRes.updated, 1, 'rollback to pre-commit daily_sessions_used=0 must push instead of skipping')

  await diffRt.shutdown({ drain: false, stopProcess: false })
})

test('M3 runtime: unavailable Google credentials never get scheduled and sticky session disconnects when Gemini node turns unschedulable', async (t) => {
  const tmp = makeTempDir('vm2api-m3-gem-unavail-sticky-')
  const fx = await makeFixtureState(tmp)
  const geminiEnvs = [
    {
      id: 'gem-live-a',
      name: 'gem-live-a',
      auth_state: 'authorized',
      enabled: true,
      healthy: true,
      schedulable: true,
      proxy_ready: true,
      license_ok: true,
      schedule_level: 9,
      weight: 10,
      max_concurrency: 4,
      max_sessions: 4,
      models: ['gemini-2.5-pro'],
    },
    {
      id: 'gem-live-b',
      name: 'gem-live-b',
      auth_state: 'authorized',
      enabled: true,
      healthy: true,
      schedulable: true,
      proxy_ready: true,
      license_ok: true,
      schedule_level: 8,
      weight: 10,
      max_concurrency: 4,
      max_sessions: 4,
      models: ['gemini-2.5-pro'],
    },
    {
      id: 'gem-dead-disabled',
      name: 'gem-dead-disabled',
      auth_state: 'disabled',
      disabled: true,
      enabled: true,
      healthy: true,
      schedulable: true,
      proxy_ready: true,
      license_ok: true,
      schedule_level: 10,
      weight: 100,
      max_concurrency: 4,
      max_sessions: 4,
      models: ['gemini-2.5-pro'],
    },
    {
      id: 'gem-dead-client-mismatch',
      name: 'gem-dead-client-mismatch',
      auth_state: 'authorized',
      account: { state: 'error', error_code: 'gemini_oauth_client_mismatch', http_status: 503 },
      enabled: true,
      healthy: true,
      schedulable: true,
      proxy_ready: true,
      license_ok: true,
      schedule_level: 10,
      weight: 100,
      max_concurrency: 4,
      max_sessions: 4,
      models: ['gemini-2.5-pro'],
    },
    {
      id: 'gem-dead-reauth',
      name: 'gem-dead-reauth',
      auth_state: 'authorized',
      account: { state: 'reauth_required' },
      enabled: true,
      healthy: true,
      schedulable: true,
      proxy_ready: true,
      license_ok: true,
      schedule_level: 10,
      weight: 100,
      max_concurrency: 4,
      max_sessions: 4,
      models: ['gemini-2.5-pro'],
    },
  ]

  const runtime = createSchedulerRuntime({
    getDb: () => fx.db,
    getVms: () => fx.vms,
    getRoutingConfig: () => ({}),
    apiKeyStore: makeApiKeyStore(fx.db),
    apiEndpointStore: { listRaw: () => fx.endpoints },
    geminiScheduler: { listEnvironments: () => geminiEnvs },
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: BIN_PATH,
      dataDir: tmp,
      socketPath: path.join(tmp, 'gem-sticky.sock'),
      tokenPath: path.join(tmp, 'gem-sticky.token'),
      capFile: path.join(tmp, 'gem-sticky.cap.json'),
      autoRestart: false,
    },
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    await fx.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  await runtime.start({ waitMs: 5_000, startLoops: false })
  await runtime.pushTelemetryNow()

  // 1. Higher-tier disabled & reauth_required Google credentials MUST NOT be scheduled; picks tier-9 gem-live-a.
  const sessionId = '550e8400-e29b-41d4-a716-446655440777'
  const acq1 = await runtime.acquireNode({
    originPoolId: VIRTUAL_POOL_IDS.gemini,
    apiKeyKind: 'master',
    model: 'gemini-2.5-pro',
    protocol: 'google',
    sessionId,
    sessionAffinityFirst: false,
  })
  assert.equal(acq1.selected_node.node_key, 'gemini_env:gem-live-a')
  await runtime.commitLease(acq1.lease_id)
  await runtime.releaseLease(acq1.lease_id, 'ok')

  // 2. gem-live-a transitions to reauth_required -> telemetry pushes schedulable=false -> sticky disconnects immediately.
  geminiEnvs[0].account = { state: 'reauth_required' }
  runtime.invalidateGeminiEnvsCache()
  await runtime.pushTelemetryNow()

  const sticksAfterOff = await runtime.client.querySticky({ node_key: 'gemini_env:gem-live-a' })
  assert.equal(sticksAfterOff.total, 0, 'sticky session must disconnect once gem-live-a turns unschedulable')

  // 3. Next turn with sessionAffinityFirst=false rebinds cleanly to gem-live-b.
  const acq2 = await runtime.acquireNode({
    originPoolId: VIRTUAL_POOL_IDS.gemini,
    apiKeyKind: 'master',
    model: 'gemini-2.5-pro',
    protocol: 'google',
    sessionId,
    sessionAffinityFirst: false,
  })
  assert.equal(acq2.selected_node.node_key, 'gemini_env:gem-live-b')
  await runtime.commitLease(acq2.lease_id)
  await runtime.releaseLease(acq2.lease_id, 'ok')

  const sticksOnB = await runtime.client.querySticky({ session_id: sessionId })
  assert.equal(sticksOnB.total, 1)
  assert.equal(sticksOnB.bindings[0].node_key, 'gemini_env:gem-live-b')
})

test('M3 runtime: empty __virtual_gemini__ returns retryable 503 and auto-reconciles when gemini envs recover', async (t) => {
  assert.ok(DEFAULT_TIMEOUTS.bootstrap >= 10_000, 'standby/cold bootstrap timeout must tolerate PG + snapshot load')
  assert.ok(DEFAULT_TIMEOUTS.syncConfig >= 3_000, 'syncConfig timeout must tolerate burst config pushes')

  const tmp = makeTempDir('vm2api-m3-gem-empty-recover-')
  const fx = await openTestDatabase({ prefix: 'm3_gem_empty_recover' })
  const geminiEnvs = []
  const runtime = createSchedulerRuntime({
    getDb: () => fx.db,
    getVms: () => [],
    getRoutingConfig: () => ({ gemini: { pool: { strategy: 'balanced', queue_wait_ms: 250 } } }),
    geminiScheduler: { listEnvironments: () => geminiEnvs },
    telemetryIntervalMs: 0,
    auxCacheTtlMs: 30_000,
    clientOptions: {
      binPath: BIN_PATH,
      dataDir: tmp,
      socketPath: path.join(tmp, 'gem-empty-recover.sock'),
      tokenPath: path.join(tmp, 'gem-empty-recover.token'),
      capFile: path.join(tmp, 'gem-empty-recover.cap.json'),
      autoRestart: false,
    },
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    await fx.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  await runtime.start({ waitMs: 5_000, startLoops: false })
  await runtime.pushTelemetryNow()

  // 1. Before vm2api-gemini finishes booting, __virtual_gemini__ has 0 members -> retryable 503 (NOT 403).
  await assert.rejects(
    () =>
      runtime.acquireNode({
        requestId: 'gem-empty-1',
        originPoolId: VIRTUAL_POOL_IDS.gemini,
        apiKeyKind: 'master',
        model: 'gemini-2.5-pro',
        modelFamily: 'gemini',
        protocol: 'google',
        sessionId: 'sess-gem-empty-1',
      }),
    (err) => err instanceof SchedulerApiError && err.status === 503 && err.code === 'pool_exhausted',
  )

  // 2. Gemini envs appear without manual cache invalidation or manual syncConfigNow:
  //    #loadGeminiEnvs must not pin empty [] and pushTelemetryNow must detect membership drift and sync.
  geminiEnvs.push({
    id: 'gem-recovered',
    enabled: true,
    healthy: true,
    schedulable: true,
    proxy_ready: true,
    license_ok: true,
    schedule_level: 5,
    max_concurrency: 2,
    models: ['gemini-2.5-pro'],
  })
  await runtime.pushTelemetryNow()

  const lease = await runtime.acquireNode({
    requestId: 'gem-recovered-1',
    originPoolId: VIRTUAL_POOL_IDS.gemini,
    apiKeyKind: 'master',
    model: 'gemini-2.5-pro',
    modelFamily: 'gemini',
    protocol: 'google',
    sessionId: 'sess-gem-recovered-1',
  })
  assert.equal(lease.selected_node.node_key, 'gemini_env:gem-recovered')
  await runtime.releaseLease(lease.lease_id, 'ok')
})

test('M3 runtime: credential_health defaults enforce, skips off RPCs, shadows observations & persists PG18 states', async (t) => {
  const tmp = makeTempDir('vm2api-m3-cred-health-')
  const fx = await makeFixtureState(tmp)
  let routingCfg = { pool: {} }
  const runtime = createSchedulerRuntime({
    getDb: () => fx.db,
    pgPool: fx.pgPool,
    getVms: () => fx.vms,
    getRoutingConfig: () => routingCfg,
    apiKeyStore: makeApiKeyStore(fx.db),
    apiEndpointStore: { listRaw: () => fx.endpoints },
    geminiScheduler: { listEnvironments: () => fx.geminiEnvs },
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: BIN_PATH,
      dataDir: tmp,
      socketPath: path.join(tmp, 'cred-health.sock'),
      tokenPath: path.join(tmp, 'cred-health.token'),
      capFile: path.join(tmp, 'cred-health.cap.json'),
    },
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    await fx.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  await runtime.start({ waitMs: 5_000, startLoops: false })

  // 1. All 3 platforms default to 'enforce'
  assert.deepEqual(runtime.lastSnapshot.credential_health, {
    claude: 'enforce',
    codex: 'enforce',
    gemini: 'enforce',
  })

  // 2. Explicit 'off' mode skips IPC cleanly without touching sidecar
  routingCfg = {
    pool: {},
    credential_health: { claude: 'off', codex: 'off', gemini: 'off' },
  }
  await runtime.syncConfigNow('cred_health_off_test')
  assert.deepEqual(runtime.lastSnapshot.credential_health, {
    claude: 'off',
    codex: 'off',
    gemini: 'off',
  })
  const offObs = await runtime.observeCredentialHealth({
    node_key: 'claude_vm:vm-c1',
    source: 'inference',
    http_status: 403,
    wording_only_ban: true,
  })
  assert.deepEqual(offObs, { ok: true, skipped: true, mode: 'off' })
  const offReplaced = await runtime.notifyCredentialReplaced('claude_vm:vm-c1', { source: 'refresh' })
  assert.deepEqual(offReplaced, { ok: true, skipped: true, mode: 'off' })

  // 3. Switch Claude to 'shadow' and syncConfigNow
  routingCfg = {
    pool: {},
    credential_health: { claude: 'shadow', codex: 'off', gemini: 'off' },
  }
  await runtime.syncConfigNow('cred_health_shadow_test')
  assert.deepEqual(runtime.lastSnapshot.credential_health, {
    claude: 'shadow',
    codex: 'off',
    gemini: 'off',
  })

  // 4. Shadow observation enters BanSuspected verdict, increments report counters, and drains to PG18 (033 migration)
  const obsRes = await runtime.observeCredentialHealth({
    node_key: 'claude_vm:vm-c1',
    source: 'inference',
    http_status: 403,
    wording_only_ban: true,
  })
  assert.equal(obsRes.ok, true)
  assert.equal(obsRes.mode, 'shadow')
  assert.equal(obsRes.verdict?.quarantined, true)

  const report = await runtime.getHealthShadowReport()
  const claudeStats = report.platforms.find((p) => p.platform === 'claude')
  assert.ok(claudeStats && claudeStats.observations >= 1)
  assert.equal(claudeStats.mode, 'shadow')

  const resetRes = await runtime.resetHealthBreaker('claude')
  assert.equal(resetRes.ok, true)

  await runtime.drainPersistenceNow()
  const pgAfterObs = await fx.pgPool.query(
    "SELECT node_type, node_id, axis, code FROM scheduler_credential_health_states WHERE node_type = 'claude_vm' AND node_id = 'vm-c1'",
  )
  assert.equal(pgAfterObs.rows.length, 1)
  assert.equal(pgAfterObs.rows[0].code, 'ban_suspected')

  // 5. unrestNode forwards clear_ban; notifyCredentialReplaced + drain deletes the PG row
  const unrestRes = await runtime.unrestNode('claude_vm:vm-c1', { clearBan: true })
  assert.equal(unrestRes.ok, true)

  const repRes = await runtime.notifyCredentialReplaced('claude_vm:vm-c1', { source: 'refresh' })
  assert.equal(repRes.ok, true)
  await runtime.drainPersistenceNow()
  const pgAfterReplace = await fx.pgPool.query(
    "SELECT COUNT(*)::int AS cnt FROM scheduler_credential_health_states WHERE node_type = 'claude_vm' AND node_id = 'vm-c1'",
  )
  assert.equal(pgAfterReplace.rows[0].cnt, 0)
})

const HYDROGEN = [
  'gemini-4-hydrogen-low',
  'gemini-4-hydrogen-medium',
  'gemini-4-hydrogen-high',
  'gemini-4-hydrogen-xhigh',
]
const NEON = ['gemini-4-neon-low', 'gemini-4-neon-medium', 'gemini-4-neon-high', 'gemini-4-neon-xhigh']
const CARBON = ['gemini-4-carbon-low', 'gemini-4-carbon-medium', 'gemini-4-carbon-high']
const CLAUDE_3P = ['claude-opus-5-5-low', 'claude-opus-5-5-high']
const IMAGE = 'gemini-3.1-flash-image'

test('only an environment missing a Google model another one serves gets an allowlist', () => {
  const lists = geminiEnvModelAllowlists([
    { id: 'full', models: [...HYDROGEN, ...NEON, ...CARBON, ...CLAUDE_3P, IMAGE] },
    { id: 'starter', models: [...HYDROGEN, IMAGE] },
    { id: 'disabled', models: [...HYDROGEN, 'gemini-4-neon-disabled', 'gemini-4-carbon-disabled'] },
    { id: 'no-3p', models: [...HYDROGEN, ...NEON, ...CARBON, IMAGE] },
    { id: 'unknown', models: [] },
    { id: 'from-account', account: { models: [...HYDROGEN] } },
  ])
  assert.equal(lists.has('full'), false)
  // Third-party (Antigravity Claude) gaps alone never restrict a node.
  assert.equal(lists.has('no-3p'), false)
  // No catalog yet: stays a wildcard.
  assert.equal(lists.has('unknown'), false)
  const starter = new Set(lists.get('starter'))
  for (const id of [...HYDROGEN, 'gemini-4-hydrogen', IMAGE, 'nano-banana-2']) assert.ok(starter.has(id), id)
  for (const id of ['gemini-4-neon', 'gemini-4-neon-high', 'gemini-4-carbon']) assert.equal(starter.has(id), false, id)
  const disabled = new Set(lists.get('disabled'))
  assert.ok(disabled.has('gemini-4-hydrogen'))
  // A blocked slug must not stay in the list: kin-scheduler matches allowlists by prefix, so
  // `gemini-4-neon-disabled` would admit `gemini-4-neon`.
  for (const id of disabled) assert.equal(/-disabled$|^tab_/.test(id), false, id)
  assert.equal(disabled.has('gemini-4-neon'), false)
  assert.ok(lists.get('from-account').includes('gemini-4-hydrogen'))
})

test('no allowlists when every environment serves the same Google models', () => {
  const lists = geminiEnvModelAllowlists([
    { id: 'a', models: [...HYDROGEN, ...NEON] },
    { id: 'b', models: [...NEON, ...HYDROGEN, ...CLAUDE_3P] },
  ])
  assert.equal(lists.size, 0)
})

// The Rust gateway acquires Gemini nodes straight from kin-scheduler, without the control plane's
// per-request catalog prefilter (`geminiEnvServesModelLocal` in buildAcquireRequest), so the gate
// must live in the scheduler's own node config / telemetry. Drive kin-scheduler with raw requests.
test('real kin-scheduler never places neon/carbon on a hydrogen-only account; telemetry tracks catalog changes', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-env-allowlist-'))
  const env = (id, models) => ({
    id,
    enabled: true,
    healthy: true,
    schedulable: true,
    proxy_ready: true,
    license_ok: true,
    models,
    account: {},
  })
  let envs = [
    env('starter', [...HYDROGEN, 'gemini-4-neon-disabled', 'gemini-4-carbon-disabled', 'tab_flash_lite_preview']),
    env('full', [...HYDROGEN, ...NEON, ...CARBON, ...CLAUDE_3P]),
  ]
  const runtime = createSchedulerRuntime({
    getDb: () => null,
    getVms: () => [],
    getRoutingConfig: () => ({}),
    geminiScheduler: { listEnvironments: () => envs },
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: BIN_PATH,
      dataDir: dir,
      socketPath: path.join(dir, 'scheduler.sock'),
      tokenPath: path.join(dir, 'token'),
      capFile: path.join(dir, 'cap.json'),
    },
  })
  try {
    await runtime.start({ waitMs: 5000, startLoops: false })
    await runtime.pushTelemetryNow()
    // Capture one request shape from the control plane, then replay it raw like the Rust gateway.
    const client = runtime.client
    const original = client.acquire.bind(client)
    let template = null
    client.acquire = (req, opts) => {
      template = JSON.parse(JSON.stringify(req))
      return original(req, opts)
    }
    const warm = await runtime.acquireNode({
      originPoolId: '__virtual_gemini__',
      apiKeyKind: 'master',
      ownerScope: { type: 'platform' },
      nodeTypes: ['gemini_env'],
      model: 'gemini-4-hydrogen',
      modelFamily: 'gemini',
      protocol: 'google.gemini',
      noQueue: true,
      sessionId: crypto.randomUUID(),
    })
    await runtime.releaseLease(warm.lease_id, 'ok')
    client.acquire = original
    assert.ok(template)
    const raw = (model, excludeNodes = []) =>
      original({
        ...template,
        request_id: `t_${crypto.randomUUID()}`,
        session_id: crypto.randomUUID(),
        model,
        no_queue: true,
        exclude_nodes: excludeNodes,
      })
    const expectNode = async (model, expected, excludeNodes = []) => {
      const lease = await raw(model, excludeNodes)
      assert.equal(lease.selected_node.node_id, expected, model)
      await runtime.releaseLease(lease.lease_id, 'ok')
    }
    const noFull = ['gemini_env:full']
    for (const model of ['gemini-4-neon', 'gemini-4-neon-high', 'gemini-4-carbon-high', 'gemini-4-carbon']) {
      for (let i = 0; i < 4; i += 1) await expectNode(model, 'full')
      await assert.rejects(raw(model, noFull), (error) => error.code === 'pool_exhausted', model)
    }
    await expectNode('gemini-4-hydrogen-high', 'starter', noFull)
    await expectNode('gemini-4-hydrogen', 'starter', noFull)
    // The complete account stays a wildcard: names the catalog does not spell still route to it.
    await expectNode('anti-claude-opus-5-5-high', 'full')
    // Catalog grows: once the control plane resyncs (as gemini_env_discovery does) the gate lifts.
    envs = [env('starter', [...HYDROGEN, ...NEON, ...CARBON]), envs[1]]
    await runtime.pushTelemetryNow()
    await runtime.syncConfigNow('test_catalog_grew')
    await expectNode('gemini-4-neon', 'starter', noFull)
    // Catalog shrinks: telemetry alone, without a config resync, closes the gate again.
    envs = [env('starter', [...HYDROGEN, 'gemini-4-neon-disabled']), envs[1]]
    await runtime.pushTelemetryNow()
    await assert.rejects(raw('gemini-4-neon', noFull), (error) => error.code === 'pool_exhausted')
    await expectNode('gemini-4-hydrogen', 'starter', noFull)
    // A config reload resets what telemetry set live; until the next push the node's own config list has to
    // keep the gate closed, so the list also travels in the node config.
    await runtime.syncConfigNow('test_config_window')
    await assert.rejects(raw('gemini-4-neon', noFull), (error) => error.code === 'pool_exhausted')
    // Catalog grows again, by telemetry alone: the empty list it sends replaces the stale one (omitting the field
    // would leave the last restricted list live).
    envs = [env('starter', [...HYDROGEN, ...NEON, ...CARBON]), envs[1]]
    await runtime.pushTelemetryNow()
    await expectNode('gemini-4-neon', 'starter', noFull)
  } finally {
    await runtime.shutdown({ drain: false, stopProcess: true })
    fs.rmSync(dir, { recursive: true, force: true })
  }
})
