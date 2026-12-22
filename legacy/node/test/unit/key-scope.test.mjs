import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { ApiKeyStore, maskApiKey, publicKeyView } from '../../src/lib/admin/api-keys.mjs'
import { SchedulerPoolsRepo } from '../../src/lib/db/repos/scheduler-pools-repo.mjs'
import { maybeEncrypt } from '../../src/lib/db/secure.mjs'
import {
  applyVmPool,
  assertVmScope,
  filterModelsForPoolAccess,
  keyAllowsAgentSessions,
  keyAllowsVm,
  keyScopeFromRecord,
  keyScopeFromRequest,
  normalizeKeyScope,
  resolvePoolAccessForKey,
  vmPoolDenial,
} from '../../src/lib/admin/key-scope.mjs'
import { classifyAnthropicModelTier, poolAllowsModel } from '../../src/lib/protocol/pool-model-policy.mjs'
import { modelMatchesAllowlist } from '../../src/lib/pool/slot-model-gate.mjs'
import {
  buildAnthropicParityModelEntry,
  gatewayModelCatalog,
  resolveCatalogModel,
} from '../../src/lib/protocol/models.mjs'
import { normalizePolicy } from '../../src/lib/protocol/model-policy.mjs'
import { modelSupportsFastMode, prepareAnthropicRequest } from '../../src/lib/protocol/anthropic-policy.mjs'
import { minCacheableTokens } from '../../src/lib/protocol/cache-ttl.mjs'

const claude = { id: 'vm-01', platform: 'anthropic' }
const codex = { id: 'vm-02', platform: 'openai', family: 'codex' }

test('all is global and ignores a stored VM list', () => {
  const scope = keyScopeFromRecord({ group_type: 'all', allowed_vms: '["vm-01"]' })
  assert.deepEqual(scope, { group_type: 'all', allowed_vms: [], vm_pool_id: null })
  assert.equal(keyAllowsVm(scope, claude), true)
  assert.equal(keyAllowsVm(scope, codex), true)
  assert.deepEqual(keyScopeFromRequest({ apiKeyKind: 'master', apiKeyRecord: { group_type: 'openai' } }), {
    group_type: 'all',
    allowed_vms: [],
    vm_pool_id: null,
  })
})

test('anthropic and openai only allow checked VMs of that platform', () => {
  const scope = normalizeKeyScope({ group_type: 'anthropic', allowed_vms: ['vm-01', 'vm-01', ''] })
  assert.deepEqual(scope, { group_type: 'anthropic', allowed_vms: ['vm-01'], vm_pool_id: null })
  assert.equal(keyAllowsVm(scope, claude), true)
  assert.equal(keyAllowsVm(scope, codex), false)
  assert.equal(keyAllowsVm({ group_type: 'openai', allowed_vms: ['vm-02'] }, claude), false)
  assert.equal(keyAllowsVm({ group_type: 'openai', allowed_vms: ['vm-02'] }, codex), true)
})

test('a platform group cannot be saved with zero VMs or the wrong platform', () => {
  assert.throws(() => normalizeKeyScope({ group_type: 'openai', allowed_vms: [] }), /至少勾选一台 VM/)
  assert.throws(() => normalizeKeyScope({ group_type: 'nope' }), /group_type/)
  assert.throws(() => assertVmScope([claude], { group_type: 'anthropic', allowed_vms: ['missing'] }), /不存在/)
  assert.throws(() => assertVmScope([codex], { group_type: 'anthropic', allowed_vms: ['vm-02'] }), /不属于该分组/)
  assert.deepEqual(assertVmScope([claude, codex], { group_type: 'openai', allowed_vms: ['vm-02'] }), ['vm-02'])
})

test('a status-only patch does not widen or clear an existing scope', () => {
  const current = { group_type: 'anthropic', allowed_vms: '["vm-01"]' }
  assert.equal(normalizeKeyScope({ status: 'disabled' }, { partial: true, current }), null)
  assert.deepEqual(normalizeKeyScope({ group_type: 'all' }, { partial: true, current }), {
    group_type: 'all',
    allowed_vms: [],
    vm_pool_id: null,
  })
})

test('a named pool is the only schedule set and a dead pool does not widen', () => {
  const bound = normalizeKeyScope({ vm_pool_id: 'pool_abcd1234', group_type: 'all' })
  assert.deepEqual(bound, { group_type: 'all', allowed_vms: [], vm_pool_id: 'pool_abcd1234' })
  const live = applyVmPool(bound, () => ({ id: 'pool_abcd1234', enabled: true, vm_ids: ['vm-02'] }))
  assert.equal(keyAllowsVm(live, codex), true)
  assert.equal(keyAllowsVm(live, claude), false)
  const moved = applyVmPool(bound, () => ({ id: 'pool_abcd1234', enabled: true, vm_ids: ['vm-01'] }))
  assert.equal(keyAllowsVm(moved, codex), false)
  assert.equal(keyAllowsVm(moved, claude), true)
  for (const vm_pool_error of ['missing', 'disabled', 'empty']) {
    const dead = applyVmPool(bound, () =>
      vm_pool_error === 'missing' ? null : { enabled: vm_pool_error !== 'disabled', vm_ids: [] },
    )
    assert.equal(dead.vm_pool_error, vm_pool_error)
    assert.equal(keyAllowsVm(dead, claude), false)
    assert.equal(keyAllowsVm(dead, codex), false)
    assert.equal(vmPoolDenial(dead).code, 'vm_pool_unavailable')
  }
  const replaced = normalizeKeyScope(
    { group_type: 'anthropic', allowed_vms: ['vm-01'] },
    { partial: true, current: { group_type: 'all', vm_pool_id: 'pool_abcd1234' } },
  )
  assert.equal(replaced.vm_pool_id, null)
  assert.deepEqual(replaced.allowed_vms, ['vm-01'])
})

test('api category allows anthropic and openai groups without VMs', () => {
  const anthropic = normalizeKeyScope({ group_type: 'anthropic', allowed_vms: [], category: 'api' })
  assert.deepEqual(anthropic, { group_type: 'anthropic', allowed_vms: [], vm_pool_id: null })

  const openai = normalizeKeyScope({ group_type: 'openai', allowed_vms: [] }, { isApi: true })
  assert.deepEqual(openai, { group_type: 'openai', allowed_vms: [], vm_pool_id: null })

  const current = { group_type: 'all', allowed_vms: '[]', category: 'api' }
  const patched = normalizeKeyScope({ group_type: 'openai' }, { partial: true, current })
  assert.deepEqual(patched, { group_type: 'openai', allowed_vms: [], vm_pool_id: null })
})

test('Gemini is a dedicated OAuth scope and cannot inherit VM or API access', () => {
  const scope = normalizeKeyScope({ group_type: ' Gemini ' })
  assert.deepEqual(scope, { group_type: 'gemini', allowed_vms: [], vm_pool_id: null })
  assert.deepEqual(keyScopeFromRecord({ ...scope, allowed_vms: [codex.id], vm_pool_id: 'pool_abcd1234' }), scope)
  assert.equal(keyAllowsVm({ ...scope, allowed_vms: [codex.id] }, codex), false)
  assert.throws(() => normalizeKeyScope({ group_type: 'gemini', allowed_vms: [codex.id] }), {
    code: 'invalid_gemini_key_scope',
  })
  assert.throws(() => normalizeKeyScope({ group_type: 'gemini', vm_pool_id: 'pool_abcd1234' }), {
    code: 'invalid_gemini_key_scope',
  })
  assert.throws(() => normalizeKeyScope({ category: 'api' }, { partial: true, current: scope }), {
    code: 'invalid_gemini_key_scope',
  })
})

test('keyAllowsAgentSessions is default-open for Claude-eligible callers and honors explicit opt-outs and platform/category isolation', () => {
  // Unauthenticated / unrecognized callers stay denied.
  assert.equal(keyAllowsAgentSessions(null).allowed, false)
  assert.equal(keyAllowsAgentSessions({}).allowed, false)
  assert.equal(keyAllowsAgentSessions({ panelRole: 'viewer' }).allowed, false)

  // Default-open for authenticated Claude-eligible managed keys, master, and panel admin.
  assert.deepEqual(
    keyAllowsAgentSessions({ apiKeyKind: 'managed', apiKeyRecord: { id: 'key-1', group_type: 'all' } }),
    { allowed: true, reason: 'default_open' },
  )
  assert.deepEqual(
    keyAllowsAgentSessions({ apiKeyKind: 'managed', apiKeyRecord: { id: 'key-2', group_type: 'anthropic' } }),
    { allowed: true, reason: 'default_open' },
  )
  assert.deepEqual(
    keyAllowsAgentSessions({
      apiKeyKind: 'managed',
      apiKeyRecord: { id: 'key-3', group_type: 'all', category: 'all' },
    }),
    { allowed: true, reason: 'default_open' },
  )
  assert.deepEqual(keyAllowsAgentSessions({ apiKeyKind: 'master' }), { allowed: true, reason: 'master_default' })
  assert.deepEqual(keyAllowsAgentSessions({ panelRole: 'admin' }), { allowed: true, reason: 'panel_admin_default' })

  // Platform/category mismatches stay denied even when flagged or allowlisted.
  for (const [badRec, expectedCode] of [
    [{ id: 'key-gem', group_type: 'gemini', allow_agent_sessions: true }, 'key_group_mismatch'],
    [{ id: 'key-oai', group_type: 'openai', scopes: ['agent:sessions'] }, 'key_group_mismatch'],
    [
      { id: 'key-api', group_type: 'anthropic', category: 'api', allow_agent_sessions: true },
      'agent_sessions_forbidden',
    ],
  ]) {
    const res = keyAllowsAgentSessions(
      { apiKeyKind: 'managed', apiKeyRecord: badRec },
      { routing: { agent_sessions: { allowed_key_ids: [badRec.id] } }, env: {} },
    )
    assert.equal(res.allowed, false)
    assert.equal(res.code, expectedCode)
  }

  // Explicit per-key flag / scope / allowlist reasons remain preserved.
  assert.deepEqual(
    keyAllowsAgentSessions({
      apiKeyKind: 'managed',
      apiKeyRecord: { id: 'key-flag', group_type: 'anthropic', allow_agent_sessions: true },
    }),
    { allowed: true, reason: 'key_flag' },
  )
  assert.deepEqual(
    keyAllowsAgentSessions({
      apiKeyKind: 'managed',
      apiKeyRecord: { id: 'key-scope', group_type: 'all', scopes: '["agent:sessions"]' },
    }),
    { allowed: true, reason: 'key_scope' },
  )
  assert.deepEqual(
    keyAllowsAgentSessions({
      apiKeyKind: 'managed',
      apiKeyRecord: { id: 'key-scope-2', group_type: 'all', allowed_scopes: ['native_multisession'] },
    }),
    { allowed: true, reason: 'key_scope' },
  )
  assert.deepEqual(
    keyAllowsAgentSessions(
      { apiKeyKind: 'managed', apiKeyRecord: { id: 'key-allow', group_type: 'all' } },
      { routing: { agent_sessions: { allowed_key_ids: ['key-allow'] } }, env: {} },
    ),
    { allowed: true, reason: 'key_allowlist' },
  )
  assert.deepEqual(
    keyAllowsAgentSessions(
      { apiKeyKind: 'managed', apiKeyRecord: { id: 'key-env', group_type: 'anthropic' } },
      { routing: {}, env: { KIN_AGENT_SESSIONS_ALLOWLIST_KEYS: 'key-other,key-env' } },
    ),
    { allowed: true, reason: 'key_allowlist' },
  )

  // Explicit per-key opt-out overrides default-open and allowlist.
  for (const optedOut of [
    { id: 'key-denied-1', group_type: 'all', allow_agent_sessions: false },
    { id: 'key-denied-2', group_type: 'anthropic', agent_sessions: false },
  ]) {
    const res = keyAllowsAgentSessions(
      { apiKeyKind: 'managed', apiKeyRecord: optedOut },
      { routing: { agent_sessions: { allowed_key_ids: [optedOut.id] } }, env: {} },
    )
    assert.equal(res.allowed, false)
    assert.equal(res.code, 'agent_sessions_forbidden')
  }

  // Global disable switch via routing or env denies managed, master, and panel admin.
  for (const opts of [
    { routing: { agent_sessions: { enabled: false } }, env: {} },
    { routing: {}, env: { KIN_AGENT_SESSIONS_ENABLED: '0' } },
  ]) {
    assert.equal(
      keyAllowsAgentSessions(
        { apiKeyKind: 'managed', apiKeyRecord: { id: 'key-1', group_type: 'all', allow_agent_sessions: true } },
        opts,
      ).allowed,
      false,
    )
    assert.equal(keyAllowsAgentSessions({ apiKeyKind: 'master' }, opts).allowed, false)
    assert.equal(keyAllowsAgentSessions({ panelRole: 'admin' }, opts).allowed, false)
  }

  // Master & panel admin explicit opt-in / opt-out flags.
  assert.deepEqual(
    keyAllowsAgentSessions({ apiKeyKind: 'master' }, { routing: { agent_sessions: { allow_master: true } }, env: {} }),
    { allowed: true, reason: 'master_allowlisted' },
  )
  assert.deepEqual(
    keyAllowsAgentSessions({ apiKeyKind: 'master' }, { routing: {}, env: { KIN_AGENT_SESSIONS_ALLOW_MASTER: '1' } }),
    { allowed: true, reason: 'master_allowlisted' },
  )
  assert.equal(
    keyAllowsAgentSessions(
      { apiKeyKind: 'master' },
      { routing: { agent_sessions: { allow_master: false } }, env: { KIN_AGENT_SESSIONS_ALLOW_MASTER: '1' } },
    ).allowed,
    false,
  )
  assert.deepEqual(
    keyAllowsAgentSessions(
      { panelRole: 'admin' },
      { routing: { agent_sessions: { allow_panel_admin: true } }, env: {} },
    ),
    { allowed: true, reason: 'panel_admin_allowlisted' },
  )
  assert.equal(
    keyAllowsAgentSessions(
      { panelRole: 'admin' },
      { routing: { agent_sessions: { allow_panel_admin: false } }, env: { KIN_AGENT_SESSIONS_ALLOW_PANEL_ADMIN: '1' } },
    ).allowed,
    false,
  )
})

test('publicKeyView reveal=false skips AES decrypt while preserving masked parity and legacy fallback', () => {
  const prev = process.env.KIN_DB_SECRET
  process.env.KIN_DB_SECRET = 'unit-test-secret-p1-5'
  try {
    const plain = `sk-vm-${'ab'.repeat(32)}`
    const row = {
      id: 'key_enc_1',
      name: 'fast-list',
      key: 'hmac:deadbeef',
      key_hash: 'deadbeef',
      key_prefix: plain.slice(0, 10),
      key_suffix: plain.slice(-4),
      key_secret: maybeEncrypt(plain),
    }

    // Masked view matches maskApiKey(plain) byte-for-byte.
    const maskedView = publicKeyView(row, { reveal: false })
    assert.equal(maskedView.key, maskApiKey(plain))
    assert.equal(maskedView.revealable, true)
    assert.equal(maskedView.key_secret, undefined)

    // Corrupting the ciphertext proves reveal=false never invokes AES-GCM decrypt when prefix/suffix exist.
    const corruptEncRow = { ...row, key_secret: 'enc:v1:AAAA:BBBB:CCCC' }
    const noDecryptView = publicKeyView(corruptEncRow, { reveal: false })
    assert.equal(noDecryptView.key, maskApiKey(plain))
    assert.equal(noDecryptView.revealable, true)

    // reveal=true still decrypts and returns plaintext.
    const revealedView = publicKeyView(row, { reveal: true })
    assert.equal(revealedView.key, plain)
    assert.equal(revealedView.revealable, true)

    // Hash-only row (key_secret=null) preserves full key_prefix…key_suffix fallback & revealable=false.
    const hashOnly = publicKeyView({ ...row, key_secret: null }, { reveal: false })
    assert.equal(hashOnly.key, `${row.key_prefix}…${row.key_suffix}`)
    assert.equal(hashOnly.revealable, false)

    // Legacy row missing key_prefix/key_suffix falls back to decrypting key_secret.
    const legacyNoPrefix = publicKeyView({ ...row, key_prefix: '', key_suffix: '' }, { reveal: false })
    assert.equal(legacyNoPrefix.key, maskApiKey(plain))
    assert.equal(legacyNoPrefix.revealable, true)
  } finally {
    if (prev === undefined) delete process.env.KIN_DB_SECRET
    else process.env.KIN_DB_SECRET = prev
  }
})

test('ApiKeyStore bounds _keySnapshots LRU and deletes empty rpmBuckets after expiry', () => {
  const stubDb = {
    prepare() {
      return {
        get() {
          return null
        },
        all() {
          return []
        },
        run() {
          return { changes: 0 }
        },
      }
    },
  }
  const store = new ApiKeyStore({ db: stubDb, maxKeySnapshots: 3 })

  for (const id of ['k1', 'k2', 'k3', 'k4', 'k5']) {
    store._setKeySnapshot(id, { id, name: id })
  }
  assert.equal(store._keySnapshots.size, 3)
  assert.equal(store._keySnapshots.has('k1'), false, 'oldest snapshot evicted')
  assert.equal(store._keySnapshots.has('k2'), false)
  assert.deepEqual([...store._keySnapshots.keys()], ['k3', 'k4', 'k5'])

  // Touching k3 promotes it to MRU so k4 is evicted next.
  store._setKeySnapshot('k3', { id: 'k3', name: 'k3-hot' })
  store._setKeySnapshot('k6', { id: 'k6', name: 'k6' })
  assert.deepEqual([...store._keySnapshots.keys()], ['k5', 'k3', 'k6'])

  // rpmBuckets deletes empty buckets once timestamps expire instead of retaining empty arrays.
  const t0 = 1_700_000_000_000
  store._recordRpmTimestamp('k3', t0)
  assert.equal(store.rpmBuckets.has('k3'), true)
  const state = store._rpmState('k3', t0 + 61_000)
  assert.equal(state.count, 0)
  assert.equal(store.rpmBuckets.has('k3'), false, 'expired empty RPM bucket deleted from Map')
})

test('keyScopeFromRequest preserves resource and tenant permission_tier without widening unpinned resource keys', () => {
  assert.deepEqual(keyScopeFromRecord({ group_type: 'all', allowed_vms: '["vm-01"]' }), {
    group_type: 'all',
    allowed_vms: [],
    vm_pool_id: null,
  })
  assert.deepEqual(keyScopeFromRequest({ apiKeyKind: 'master', apiKeyRecord: { permission_tier: 'resource' } }), {
    group_type: 'all',
    allowed_vms: [],
    vm_pool_id: null,
  })

  const unpinnedResourceScope = keyScopeFromRequest({
    apiKeyKind: 'managed',
    apiKeyRecord: {
      id: 'key-res-unpinned',
      permission_tier: 'resource',
      owner_id: 'supplier-a',
      group_type: 'all',
      allowed_vms: '[]',
    },
  })
  assert.equal(unpinnedResourceScope.permission_tier, 'resource')
  assert.equal(keyAllowsVm(unpinnedResourceScope, claude), false)
  assert.equal(keyAllowsVm(unpinnedResourceScope, codex), false)

  const pinnedResourceScope = keyScopeFromRequest({
    apiKeyKind: 'managed',
    apiKeyRecord: {
      id: 'key-res-pinned',
      permission_tier: 'resource',
      owner_id: 'supplier-a',
      group_type: 'all',
      allowed_vms: '["vm-01"]',
    },
  })
  assert.equal(keyAllowsVm(pinnedResourceScope, claude), true)
  assert.equal(keyAllowsVm(pinnedResourceScope, codex), false)

  for (const rec of [
    { id: 'key-ten-1', permission_tier: 'tenant', owner_id: 'supplier-a', group_type: 'anthropic', allowed_vms: '[]' },
    {
      id: 'key-ten-legacy',
      permission_tier: 'platform',
      owner_id: 'supplier-a',
      group_type: 'anthropic',
      allowed_vms: '[]',
    },
  ]) {
    const tenantScope = keyScopeFromRequest({ apiKeyKind: 'managed', apiKeyRecord: rec })
    assert.equal(tenantScope.permission_tier, 'tenant')
    assert.equal(keyAllowsVm(tenantScope, claude), true)
    assert.equal(keyAllowsVm(tenantScope, codex), false)
  }
})

test('Claude 5.6 defaults preserve manual policy and pinned family aliases', () => {
  const { data } = gatewayModelCatalog({ groupType: 'anthropic' })
  assert.equal(resolveCatalogModel('opus').model, 'claude-opus-5')
  assert.equal(resolveCatalogModel('sonnet').model, 'claude-sonnet-5-5')
  for (const family of ['opus', 'sonnet']) {
    const id = `claude-${family}-5-6`
    const dotted = `claude-${family}-5.6`
    const rows = data.filter((row) => row.id === id)
    assert.equal(rows.length, 1)
    assert.equal(rows[0].max_tokens, 128000)
    assert.equal(rows[0].max_input_tokens, 1000000)
    assert.equal(rows[0].capabilities?.image_input?.supported, true)
    assert.equal(rows[0].capabilities?.pdf_input?.supported, true)
    assert.equal(rows[0].capabilities?.structured_outputs?.supported, true)
    assert.equal(rows[0].capabilities?.context_management?.supported, true)
    assert.equal(resolveCatalogModel(dotted).model, id)
    assert.equal(minCacheableTokens(dotted), 512)
    assert.equal(modelSupportsFastMode(id), false)
    const saved = normalizePolicy({
      models: {
        [dotted]: { aliases: ['private'], params: { default_effort: 'low' } },
        [id]: { enabled: false, display_name: 'Custom' },
      },
    })
    assert.equal(saved.models[dotted], undefined)
    assert.equal(saved.models[id].enabled, false)
    assert.equal(saved.models[id].display_name, 'Custom')
    assert.equal(saved.models[id].params.default_effort, 'low')
    assert.deepEqual(saved.models[id].aliases, [dotted, 'private'])
    assert.deepEqual(normalizePolicy(saved), saved)
    assert.throws(() => prepareAnthropicRequest({ model: dotted, thinking: { type: 'between_tools' } }), {
      status: 400,
      message: /between_tools/,
    })
  }
  const opus55 = data.find((row) => row.id === 'claude-opus-5-5')
  assert.equal(opus55?.capabilities?.image_input?.supported, true)
  const haiku45 = data.find((row) => row.id === 'claude-haiku-4-5-20251001')
  assert.equal(haiku45?.capabilities?.image_input?.supported, true)
  assert.equal(haiku45?.capabilities?.context_management?.supported, false)
  const overridden = buildAnthropicParityModelEntry({
    id: 'claude-opus-5-6',
    owned_by: 'anthropic',
    capabilities: { supports_image: false },
  })
  assert.equal(overridden.capabilities?.image_input?.supported, false)
  const geminiEntry = buildAnthropicParityModelEntry({
    id: 'gemini-4-neon',
    owned_by: 'google',
    family: 'gemini',
  })
  assert.equal(geminiEntry.capabilities?.image_input, undefined)
})

test('pool-model-policy and slot-model-gate satisfy shared golden fixture and anti-prefix checks', () => {
  const fixturePath = path.resolve(
    path.dirname(fileURLToPath(import.meta.url)),
    '../../../../test/fixtures/pool-model-allowlist-golden.json',
  )
  const golden = JSON.parse(fs.readFileSync(fixturePath, 'utf8'))

  for (const tc of golden.tier_cases) {
    assert.equal(classifyAnthropicModelTier(tc.model), tc.tier, `tier_case failed for ${tc.model}`)
  }
  for (const mc of golden.match_cases) {
    assert.equal(
      poolAllowsModel(mc.allowlist, mc.model),
      mc.allowed,
      `match_case failed for allowlist=${JSON.stringify(mc.allowlist)} model=${mc.model}`,
    )
  }

  assert.equal(modelMatchesAllowlist('claude-sonnet-5', ['claude-sonnet-5']), true)
  assert.equal(modelMatchesAllowlist('claude-sonnet-5-5', ['claude-sonnet-5']), false)
  assert.equal(modelMatchesAllowlist('claude-opus-5-5', ['claude-opus-5']), false)
  assert.equal(modelMatchesAllowlist('claude-fable-5-1', ['claude-fable-5']), false)
  assert.equal(modelMatchesAllowlist('claude-fable-5-2', ['claude-fable-5']), false)
  assert.equal(modelMatchesAllowlist('claude-opus-5.5', ['claude-opus-5-5']), true)
})

test('normalizeKeyScope permits hasPoolBinding without manual VMs, and resolvePoolAccessForKey + filterModelsForPoolAccess enforce pool allowed_models', async (t) => {
  const customScope = normalizeKeyScope(
    { group_type: 'anthropic', allowed_vms: [] },
    { isApi: false, hasPoolBinding: true },
  )
  assert.deepEqual(customScope, { group_type: 'anthropic', allowed_vms: [], vm_pool_id: null })

  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-pool-model-gate-'))
  const testDb = await openTestDatabase({ dataDir: dir, prefix: 'key_scope_pool_models' })
  t.after(async () => {
    await testDb.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })

  const repo = new SchedulerPoolsRepo(testDb.db)
  const pool = repo.insert({
    name: 'Legacy Zero Pool',
    provider_scope: 'anthropic',
    system_prompt_mode: 'zero_inject',
    allowed_models: ['@anthropic:legacy'],
  })
  repo.setMembers(pool.id, [{ node_type: 'claude_vm', node_id: 'vm-01', enabled: true }])

  const vms = [{ id: 'vm-01', platform: 'anthropic' }]
  const key = {
    id: 'key-pool-1',
    pool_binding_mode: 'strict_pool',
    default_pool_id: pool.id,
    allowed_pool_ids: [pool.id],
    allowed_models: '[]',
  }

  const blocked = resolvePoolAccessForKey({
    key,
    poolsRepo: repo,
    vms,
    model: 'claude-opus-5-5',
  })
  assert.equal(blocked.ok, false)
  assert.equal(blocked.status, 403)
  assert.equal(blocked.reason, 'pool_model_not_allowed')

  const allowed = resolvePoolAccessForKey({
    key,
    poolsRepo: repo,
    vms,
    model: 'claude-haiku-4-5-20251001',
  })
  assert.equal(allowed.ok, true)
  assert.deepEqual(allowed.poolAllowedModels, ['@anthropic:legacy'])

  const filtered = filterModelsForPoolAccess(
    {
      data: [
        { id: 'claude-opus-5-5' },
        { id: 'claude-sonnet-5-5' },
        { id: 'claude-haiku-4-5-20251001' },
        { id: 'claude-sonnet-4-6' },
        { id: 'claude-opus-5' },
      ],
    },
    allowed,
    { vms },
  )
  assert.deepEqual(
    filtered.data.map((m) => m.id),
    ['claude-haiku-4-5-20251001', 'claude-sonnet-4-6', 'claude-opus-5'],
  )
})
