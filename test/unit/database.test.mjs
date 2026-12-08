import { test } from 'node:test'
import assert from 'node:assert/strict'
import crypto from 'node:crypto'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import {
  canonicalSlotId,
  createSlotIdentityRegistry,
  formatSlotCode,
  isLegacyDefaultVmName,
  parseSlotCode,
  parseVmIndex,
  rawIdFromSlotId,
  resolveMigratedVmName,
} from '../../src/lib/vm/slot-code.mjs'
import {
  createCredentialLifecycleTracker,
  deriveCredentialKey,
  formatLifecycleSummary,
} from '../../src/lib/stats/credential-lifecycle-tracker.mjs'
import { SlotIdentitiesRepo, upsertSlotIdentitiesBatchPgAsync } from '../../src/lib/db/repos/slot-identities-repo.mjs'
import {
  CredentialLifecyclesRepo,
  applyCredentialLifecycleDeltasPgAsync,
  insertCredentialLifecycleEventsBatchPgAsync,
  listCredentialLifecyclesPgAsync,
  queryCredentialLifecycleEventsPgAsync,
  sanitizeLifecycleDetail,
  summarizeCredentialLifecyclesPgAsync,
  upsertCredentialLifecyclesBatchPgAsync,
} from '../../src/lib/db/repos/credential-lifecycles-repo.mjs'

test('slot-code helpers format, parse, and canonicalize across anthropic/openai/gemini', () => {
  assert.equal(formatSlotCode('anthropic', 1), 'vm-a-01')
  assert.equal(formatSlotCode('claude', 12), 'vm-a-12')
  assert.equal(formatSlotCode('openai', 3), 'vm-c-03')
  assert.equal(formatSlotCode('codex', 105), 'vm-c-105')
  assert.equal(formatSlotCode('gemini', 1), 'g-01')
  assert.equal(formatSlotCode('gemini', 0), null)
  assert.equal(formatSlotCode('unknown', 1), null)

  assert.deepEqual(parseSlotCode('vm-a-01'), { provider: 'anthropic', seq: 1 })
  assert.deepEqual(parseSlotCode('VM-C-14'), { provider: 'openai', seq: 14 })
  assert.deepEqual(parseSlotCode('g-09'), { provider: 'gemini', seq: 9 })
  assert.equal(parseSlotCode('vm-01'), null)
  assert.equal(parseSlotCode('g-00'), null)

  assert.equal(canonicalSlotId('vm-01', 'anthropic'), 'vm-01')
  assert.equal(canonicalSlotId('gemini-abc123', 'gemini'), 'gemini:gemini-abc123')
  assert.equal(canonicalSlotId('gemini:gemini-abc123', 'gemini'), 'gemini:gemini-abc123')
  assert.equal(rawIdFromSlotId('gemini:gemini-abc123'), 'gemini-abc123')
  assert.equal(parseVmIndex('vm-07'), 7)
  assert.equal(parseVmIndex('vm-a-12'), 12)
  assert.equal(parseVmIndex('custom'), null)

  // Legacy default VM name detection & migration resolution
  for (const legacy of ['', '   ', null, undefined, '01', '31', 'vm-01', 'VM-31']) {
    assert.equal(isLegacyDefaultVmName(legacy, 'vm-01'), true, `expected legacy default: ${String(legacy)}`)
  }
  assert.equal(isLegacyDefaultVmName('vm-codex-01', 'vm-codex-01'), true)
  assert.equal(isLegacyDefaultVmName('gemini-aaaaaaaaaaaaaaaaaaaaaaaa', 'gemini-aaaaaaaaaaaaaaaaaaaaaaaa'), true)
  // #2987: an explicit custom name matching a non-auto slot ID (e.g. `gpt-demo`) is NOT a legacy auto name
  assert.equal(isLegacyDefaultVmName('gpt-demo', 'gpt-demo'), false)
  assert.equal(isLegacyDefaultVmName('MyCustomId', 'mycustomid'), false)
  for (const custom of ['公司主力', '主号-Pro', 'prod-1', 'team-us', 'vm-a-01', 'vm-c-01']) {
    assert.equal(isLegacyDefaultVmName(custom, 'vm-01'), false, `expected custom name preserved: ${custom}`)
  }
  assert.equal(resolveMigratedVmName('', 'vm-01', 'vm-a-01'), 'vm-a-01')
  assert.equal(resolveMigratedVmName('01', 'vm-01', 'vm-a-01'), 'vm-a-01')
  assert.equal(resolveMigratedVmName('31', 'vm-31', 'vm-c-01'), 'vm-c-01')
  assert.equal(resolveMigratedVmName('vm-01', 'vm-01', 'vm-a-01'), 'vm-a-01')
  assert.equal(resolveMigratedVmName('VM-31', 'vm-31', 'vm-c-01'), 'vm-c-01')
  assert.equal(resolveMigratedVmName('gpt-demo', 'gpt-demo', 'vm-c-01'), 'gpt-demo')
  assert.equal(resolveMigratedVmName('gpt-demo-team', 'gpt-demo', 'vm-c-01'), 'gpt-demo-team')
  assert.equal(resolveMigratedVmName('公司主力', 'vm-01', 'vm-a-01'), '公司主力')
  assert.equal(resolveMigratedVmName('prod-1', 'vm-31', 'vm-c-01'), 'prod-1')
  assert.equal(resolveMigratedVmName('01', 'vm-01', null), '01')
})

test('createSlotIdentityRegistry allocates monotonic codes, preserves historical codes on inactive/migrate, and backfills deterministically', async (t) => {
  const { db, close } = await openTestDatabase({ prefix: 'db_slot_reg' })
  t.after(async () => await close())
  const reg = createSlotIdentityRegistry({ db })

  // Deterministic backfill across mixed unsorted VMs + Gemini envs
  const res = reg.backfillSlots({
    vms: [
      { id: 'vm-10', platform: 'anthropic', email: 'c2@example.com', created_at: '2026-01-02T00:00:00.000Z' },
      { id: 'vm-02', platform: 'anthropic', email: 'c1@example.com', created_at: '2026-01-01T00:00:00.000Z' },
      {
        id: 'vm-31',
        platform: 'openai',
        codex_kernel: true,
        codex: { email: 'o1@example.com' },
        created_at: '2026-01-01T00:00:00.000Z',
      },
    ],
    geminiEnvs: [
      { id: 'gemini-bbbbbbbbbbbbbbbbbbbbbbbb', slot: 2, name: 'Gem B', account: { principal_email: 'g2@example.com' } },
      { id: 'gemini-aaaaaaaaaaaaaaaaaaaaaaaa', slot: 0, name: 'Gem A', account: { email: 'g1@example.com' } },
    ],
  })
  assert.equal(res.ensured, 5)
  assert.equal(reg.getBySlotId('vm-02')?.slot_code, 'vm-a-01')
  assert.equal(reg.getBySlotId('vm-10')?.slot_code, 'vm-a-02')
  assert.equal(reg.getBySlotId('vm-31')?.slot_code, 'vm-c-01')
  assert.equal(reg.getBySlotId('gemini:gemini-aaaaaaaaaaaaaaaaaaaaaaaa')?.slot_code, 'g-01')
  assert.equal(reg.getByRawId('gemini-bbbbbbbbbbbbbbbbbbbbbbbb')?.slot_code, 'g-02')

  // Repeated backfill is idempotent and never alters existing slot codes
  reg.backfillSlots({
    vms: [
      { id: 'vm-02', platform: 'anthropic', email: 'c1@example.com' },
      { id: 'vm-10', platform: 'anthropic', email: 'c2@example.com' },
    ],
    geminiEnvs: [{ id: 'gemini-aaaaaaaaaaaaaaaaaaaaaaaa', slot: 0 }],
  })
  assert.equal(reg.getBySlotId('vm-02')?.slot_code, 'vm-a-01')
  assert.equal(reg.getBySlotId('vm-10')?.slot_code, 'vm-a-02')

  // Marking inactive keeps old row & code resolvable; new slot allocates monotonic vm-a-03
  assert.equal(reg.markSlotInactive('vm-10'), true)
  const inactiveRow = reg.getBySlotId('vm-10')
  assert.equal(inactiveRow?.active, false)
  assert.equal(inactiveRow?.slot_code, 'vm-a-02')
  const vmNew = reg.ensureSlot({ rawId: 'vm-11', provider: 'anthropic', email: 'c3@example.com' })
  assert.equal(vmNew.slot_code, 'vm-a-03')
  assert.equal(vmNew.slot_seq, 3)

  // Metadata sync updates email without wiping when null unless clearEmail=true
  reg.syncSlotMetadata({ rawId: 'vm-11', provider: 'anthropic', email: null })
  assert.equal(reg.getBySlotId('vm-11')?.email, 'c3@example.com')
  reg.syncSlotMetadata({ rawId: 'vm-11', provider: 'anthropic', email: 'c3-updated@example.com', displayName: '11' })
  assert.equal(reg.getBySlotId('vm-11')?.email, 'c3-updated@example.com')
  assert.equal(reg.getBySlotId('vm-11')?.display_name, '11')
  // clearEmail: true works even when `email` parameter is omitted (D2)
  reg.syncSlotMetadata({ rawId: 'vm-11', provider: 'anthropic', clearEmail: true })
  assert.equal(reg.getBySlotId('vm-11')?.email, null)
  assert.equal(reg.getBySlotId('vm-11')?.display_name, '11')

  // Gemini re-import migration preserves g-01 on BOTH old inactive row (for logs) and new active row!
  const { oldSlot, newSlot } = reg.migrateGeminiSlot({
    oldRawId: 'gemini-aaaaaaaaaaaaaaaaaaaaaaaa',
    newRawId: 'gemini-cccccccccccccccccccccccc',
    email: 'g1-new@example.com',
  })
  assert.equal(oldSlot?.active, false)
  assert.equal(oldSlot?.slot_code, 'g-01')
  assert.equal(newSlot?.active, true)
  assert.equal(newSlot?.slot_code, 'g-01')
  assert.equal(newSlot?.slot_seq, 1)
  assert.equal(newSlot?.email, 'g1-new@example.com')
  assert.equal(reg.listActive('gemini').length, 2)
  assert.equal(reg.getCounters().gemini, 2)
})

test('backfillSlots honors pre-existing persisted slot_code/slot_seq without drift across DB rebuilds', async (t) => {
  const { db, close } = await openTestDatabase({ prefix: 'db_slot_backfill' })
  t.after(async () => await close())
  const reg = createSlotIdentityRegistry({ db })

  const res = reg.backfillSlots({
    vms: [
      { id: 'vm-01', platform: 'anthropic', slot_code: 'vm-a-05', email: 'a5@example.com' },
      { id: 'vm-02', platform: 'anthropic', email: 'a6@example.com' },
      { id: 'vm-10', platform: 'openai', codex_kernel: true, email: 'c2@example.com' },
      { id: 'vm-11', platform: 'openai', codex_kernel: true, slot_seq: 1, email: 'c1@example.com' },
    ],
    geminiEnvs: [
      { id: 'gemini-111111111111111111111111', slot: 0, name: 'G Unnumbered' },
      { id: 'gemini-222222222222222222222222', slot: 1, name: 'G Persisted', slot_code: 'g-04' },
    ],
  })

  assert.equal(res.ensured, 6)
  assert.equal(reg.getBySlotId('vm-01')?.slot_code, 'vm-a-05')
  assert.equal(reg.getBySlotId('vm-01')?.slot_seq, 5)
  assert.equal(reg.getBySlotId('vm-02')?.slot_code, 'vm-a-06')
  assert.equal(reg.getBySlotId('vm-02')?.slot_seq, 6)
  // Persisted seq=1 on vm-11 is reserved in Pass 1 before vm-10 allocates seq=2 in Pass 2
  assert.equal(reg.getBySlotId('vm-11')?.slot_code, 'vm-c-01')
  assert.equal(reg.getBySlotId('vm-10')?.slot_code, 'vm-c-02')
  // Persisted g-04 is reserved before unnumbered env allocates g-05
  assert.equal(reg.getByRawId('gemini-222222222222222222222222')?.slot_code, 'g-04')
  assert.equal(reg.getByRawId('gemini-111111111111111111111111')?.slot_code, 'g-05')
  assert.deepEqual(reg.getCounters(), { anthropic: 6, openai: 2, gemini: 5 })
})

test('deriveCredentialKey produces deterministic secret-free keys across all 3 providers', () => {
  assert.equal(
    deriveCredentialKey({ provider: 'anthropic', accountUuid: 'uuid-a1', email: 'a@test.com' }),
    'claude:uuid-a1',
  )
  const apiKeyKey = deriveCredentialKey({
    provider: 'anthropic',
    authMethod: 'apikey',
    secretMaterial: 'sk-ant-api03-very-secret-value',
  })
  assert.match(apiKeyKey, /^claude:key:[0-9a-f]{16}$/)
  assert.ok(!apiKeyKey.includes('very-secret'))
  assert.equal(
    deriveCredentialKey({ provider: 'openai', chatgptAccountId: 'acct-123', email: 'o@test.com' }),
    'openai:acct-123',
  )
  assert.equal(
    deriveCredentialKey({ provider: 'gemini', googleSub: '108899', email: 'G@Test.com' }),
    'gemini:sub:108899',
  )
  assert.equal(deriveCredentialKey({ provider: 'gemini', email: 'G@Test.com' }), 'gemini:email:g@test.com')
  const gemKey = deriveCredentialKey({ provider: 'gemini', authMethod: 'api_key', secretMaterial: 'AIzaSySecret123' })
  assert.match(gemKey, /^gemini:key:[0-9a-f]{16}$/)
  assert.ok(!gemKey.includes('AIzaSy'))
})

test('createCredentialLifecycleTracker tracks load, active_ms, requests, attempt errors, swaps, Gemini migrations, backfill, and DB persistence', async (t) => {
  const { db, close } = await openTestDatabase({ prefix: 'db_lc_tracker' })
  t.after(async () => await close())
  const slotRegistry = createSlotIdentityRegistry({ db })
  slotRegistry.ensureSlot({ rawId: 'vm-01', provider: 'anthropic', email: 'u1@example.com' })
  slotRegistry.ensureSlot({ rawId: 'gemini-old111111111111111111111', provider: 'gemini', email: 'g1@example.com' })

  const tracker = createCredentialLifecycleTracker({ db, slotRegistry, flushIntervalMs: 0 })
  try {
    const t0 = '2026-12-01T00:00:00.000Z'
    const t1 = '2026-12-01T00:01:00.000Z' // +60s
    const t2 = '2026-12-01T00:03:00.000Z' // +180s
    const t3 = '2026-12-01T00:04:00.000Z' // +240s
    const t4 = '2026-12-01T00:05:00.000Z' // +300s

    // 1. Normal load
    const lc1 = tracker.onCredentialLoaded({
      slotId: 'vm-01',
      provider: 'anthropic',
      credentialKey: 'claude:uuid-1',
      authMethod: 'oauth',
      externalAccountId: 'uuid-1',
      email: 'u1@example.com',
      loadedAt: t0,
      state: 'ok',
    })
    assert.equal(lc1.slot_code, 'vm-a-01')
    assert.equal(lc1.status, 'active')
    assert.equal(lc1.loaded_at, t0)

    // Same credential reload updates metadata without splitting lifecycle
    const lc1Same = tracker.onCredentialLoaded({
      slotId: 'vm-01',
      provider: 'anthropic',
      credentialKey: 'claude:uuid-1',
      email: 'u1-renamed@example.com',
      loadedAt: t1,
    })
    assert.equal(lc1Same.lifecycle_id, lc1.lifecycle_id)
    assert.equal(lc1Same.email, 'u1-renamed@example.com')

    // 2. State transitions accumulate active_ms accurately (60s healthy -> 120s unhealthy -> 60s healthy = 120s active)
    tracker.onCredentialStateChange({ slotId: 'vm-01', isHealthy: false, state: 'cooldown', at: t1 })
    tracker.onCredentialStateChange({ slotId: 'vm-01', isHealthy: true, state: 'ok', at: t2 })
    tracker.onCredentialRefresh({ slotId: 'vm-01', ok: true, at: t2 })
    tracker.onCredentialRefresh({ slotId: 'vm-01', ok: false, at: t2 })

    // 3. Requests & attempt errors
    tracker.recordRequest({
      vm_id: 'vm-01',
      status: 200,
      upstream_status: 200,
      input_tokens: 1000,
      output_tokens: 250,
      cache_read_tokens: 500,
      cache_creation_tokens: 100,
      total_cost: 0.12,
      actual_cost: 0.15,
      duration_ms: 800,
      first_token_ms: 200,
      created_at: t2,
    })
    tracker.recordRequest({
      vm_id: 'vm-01',
      status: 529,
      upstream_status: 529,
      error_code: 'overloaded',
      duration_ms: 400,
      created_at: t3,
    })
    tracker.recordAttemptError({ slotId: 'vm-01', statusCode: 429, at: t3 })

    // Verify live summary before flush
    const liveBeforeFlush = tracker.getSlotLifecycleSummary('vm-01', Date.parse(t3))
    assert.equal(liveBeforeFlush.requests, 2)
    assert.equal(liveBeforeFlush.success_requests, 1)
    assert.equal(liveBeforeFlush.error_requests, 1)
    assert.equal(liveBeforeFlush.attempt_errors, 1)
    assert.equal(liveBeforeFlush.status_429_count, 1)
    assert.equal(liveBeforeFlush.status_529_count, 1)
    assert.equal(liveBeforeFlush.status_5xx_count, 1)
    assert.equal(liveBeforeFlush.total_tokens, 1850)
    assert.equal(liveBeforeFlush.avg_duration_ms, 600)
    assert.equal(liveBeforeFlush.avg_ttft_ms, 200)
    assert.equal(liveBeforeFlush.active_ms, 120_000)
    assert.equal(liveBeforeFlush.total_ms, 240_000)
    assert.equal(liveBeforeFlush.refresh_count, 1)
    assert.equal(liveBeforeFlush.refresh_fail_count, 1)

    // 4. Flush to SQLite and verify zero double-counting
    await tracker.flush()
    const repo = new CredentialLifecyclesRepo(db)
    const persisted = repo.get(lc1.lifecycle_id)
    assert.equal(persisted.requests, 2)
    assert.equal(persisted.active_ms, 60_000) // 60s settled on cooldown; second healthy window still open in active_since
    assert.equal(persisted.status_429_count, 1)
    assert.equal(persisted.total_cost, 0.12)

    // 5. Credential swap on same slot closes old lifecycle and opens new one
    const lc2 = tracker.onCredentialLoaded({
      slotId: 'vm-01',
      provider: 'anthropic',
      credentialKey: 'claude:uuid-2',
      email: 'u2@example.com',
      loadedAt: t3,
    })
    assert.notEqual(lc2.lifecycle_id, lc1.lifecycle_id)
    tracker.recordRequest({
      vm_id: 'vm-01',
      status: 200,
      input_tokens: 500,
      output_tokens: 100,
      total_cost: 0.05,
      actual_cost: 0.05,
      duration_ms: 300,
      first_token_ms: 100,
      created_at: t4,
    })
    await tracker.flush()

    const detail = tracker.getSlotLifecycleDetail('vm-01', { nowMs: Date.parse(t4) })
    assert.equal(detail.credential_lifecycle?.lifecycle_id, lc2.lifecycle_id)
    assert.equal(detail.credential_lifecycle?.requests, 1)
    assert.equal(detail.credential_aggregate?.lifecycles_count, 1)
    assert.equal(detail.credential_aggregate?.requests, 1)
    assert.equal(detail.credential_history.length, 1)
    assert.equal(detail.credential_history[0].lifecycle_id, lc1.lifecycle_id)
    assert.equal(detail.credential_history[0].status, 'swapped')
    assert.equal(detail.credential_history[0].active_ms, 120_000)
    assert.equal(detail.credential_history[0].requests, 2)

    // 6. Gemini migration: same credential moves seamlessly; different credential closes old & opens new
    const gem1 = tracker.onCredentialLoaded({
      slotId: 'gemini:gemini-old111111111111111111111',
      provider: 'gemini',
      credentialKey: 'gemini:email:g1@example.com',
      email: 'g1@example.com',
      loadedAt: t0,
    })
    tracker.recordRequest({
      vm_id: 'gemini:gemini-old111111111111111111111',
      status: 200,
      input_tokens: 300,
      output_tokens: 100,
      total_cost: 0.01,
      duration_ms: 200,
      created_at: t1,
    })
    slotRegistry.migrateGeminiSlot({
      oldRawId: 'gemini-old111111111111111111111',
      newRawId: 'gemini-new222222222222222222222',
      email: 'g1@example.com',
    })
    const gemMoved = tracker.onGeminiMigrated({
      oldRawId: 'gemini-old111111111111111111111',
      newRawId: 'gemini-new222222222222222222222',
      email: 'g1@example.com',
      at: t2,
    })
    assert.equal(gemMoved.lifecycle_id, gem1.lifecycle_id)
    assert.equal(gemMoved.slot_id, 'gemini:gemini-new222222222222222222222')
    assert.equal(gemMoved.requests, 1)
    await tracker.flush()

    // Restart hydration preserves active lifecycles without duplicating on backfill
    const tracker2 = createCredentialLifecycleTracker({ db, slotRegistry, flushIntervalMs: 0 })
    assert.equal(tracker2.getSlotLifecycleSummary('vm-01')?.lifecycle_id, lc2.lifecycle_id)
    assert.equal(
      tracker2.getSlotLifecycleSummary('gemini:gemini-new222222222222222222222')?.lifecycle_id,
      gem1.lifecycle_id,
    )
    const bf1 = tracker2.backfillExistingSlots({
      vms: [
        { id: 'vm-01', has_token: true, account_uuid: 'uuid-2', email: 'u2@example.com' },
        {
          id: 'vm-03',
          has_token: true,
          platform: 'openai',
          codex_kernel: true,
          org_uuid: 'cgpt-3',
          email: 'o3@example.com',
        },
        { id: 'vm-04', has_token: true, refresh_error: 'oauth_revoked' },
      ],
      geminiEnvs: [
        {
          id: 'gemini-new222222222222222222222',
          auth_state: 'authorized',
          account: { state: 'ok', email: 'g1@example.com' },
        },
      ],
    })
    assert.equal(bf1.seeded, 1) // only vm-03; vm-01 & gemini already active, vm-04 revoked
    const bf2 = tracker2.backfillExistingSlots({
      vms: [{ id: 'vm-03', has_token: true, platform: 'openai', codex_kernel: true, org_uuid: 'cgpt-3' }],
    })
    assert.equal(bf2.seeded, 0)

    // D1: list() accepts both camelCase (slotId/credentialKey) and snake_case (slot_id/credential_key)
    const filteredSnake = tracker2.listLifecycles({ slot_id: 'vm-01', credential_key: 'claude:uuid-2' })
    assert.equal(filteredSnake.total, 1)
    assert.equal(filteredSnake.items[0]?.lifecycle_id, lc2.lifecycle_id)

    // D3: recordRequest auto-open infers Codex/OpenAI provider from slotRegistry, usage_account_id prefix, or via
    slotRegistry.ensureSlot({ rawId: 'vm-31', provider: 'openai', email: 'codex31@example.com' })
    tracker2.recordRequest({
      vm_id: 'vm-31',
      status: 200,
      input_tokens: 100,
      output_tokens: 50,
      created_at: t4,
    })
    assert.equal(tracker2.getSlotLifecycleSummary('vm-31')?.provider, 'openai')
    tracker2.recordRequest({
      vm_id: 'vm-32',
      usage_account_id: 'openai:acct-32',
      status: 200,
      input_tokens: 80,
      output_tokens: 20,
      created_at: t4,
    })
    assert.equal(tracker2.getSlotLifecycleSummary('vm-32')?.provider, 'openai')
    assert.equal(tracker2.getSlotLifecycleSummary('vm-32')?.credential_key, 'openai:acct-32')
    tracker2.recordRequest({
      vm_id: 'vm-33',
      via: 'codex-search',
      account_id: 'acct-33',
      status: 200,
      created_at: t4,
    })
    assert.equal(tracker2.getSlotLifecycleSummary('vm-33')?.provider, 'openai')
    assert.equal(tracker2.getSlotLifecycleSummary('vm-33')?.credential_key, 'openai:acct-33')

    await tracker2.stop()
  } finally {
    await tracker.stop()
  }
})

test('PostgreSQL UNNEST batch helpers and tracker PG async flush + error recovery work with 0 Atomics.wait', async () => {
  const queries = []
  let failNext = false
  const mockPgPool = {
    async query(sql, params) {
      if (failNext) {
        failNext = false
        throw new Error('simulated pg transient error')
      }
      queries.push({ sql, params })
      return { rows: [], rowCount: 1 }
    },
  }

  // Slot identities UNNEST (10 array columns)
  const slotCount = await upsertSlotIdentitiesBatchPgAsync(mockPgPool, [
    { slot_id: 'vm-01', raw_id: 'vm-01', provider: 'anthropic', slot_seq: 1, slot_code: 'vm-a-01', email: 'a@b.com' },
  ])
  assert.equal(slotCount, 1)
  assert.equal(queries.at(-1).params.length, 10)
  assert.match(queries.at(-1).sql, /INSERT INTO slot_identities[\s\S]*UNNEST/i)

  // Credential lifecycles UNNEST structural (44 cols) & deltas (26 cols)
  const structCount = await upsertCredentialLifecyclesBatchPgAsync(mockPgPool, [
    { lifecycle_id: 'lc-pg-1', credential_key: 'openai:acc-1', provider: 'openai', slot_id: 'vm-31' },
  ])
  assert.equal(structCount, 1)
  assert.equal(queries.at(-1).params.length, 44)
  assert.match(queries.at(-1).sql, /INSERT INTO credential_lifecycles[\s\S]*UNNEST/i)

  // Credential lifecycle events UNNEST batch insert (15 cols, ON CONFLICT DO NOTHING)
  const evCount = await insertCredentialLifecycleEventsBatchPgAsync(mockPgPool, [
    {
      event_id: 'ev-1',
      idempotency_key: 'idem-1',
      lifecycle_id: 'lc-pg-1',
      provider: 'openai',
      slot_id: 'vm-31',
      event_type: 'auto_close_scheduled',
      reason: 'oauth_revoked',
      detail: 'Bearer sk-ant-secret1234567890 failed',
    },
    {
      event_id: 'ev-2',
      idempotency_key: 'idem-1',
      lifecycle_id: 'lc-pg-1',
      provider: 'openai',
      slot_id: 'vm-31',
      event_type: 'auto_close_scheduled',
    },
  ])
  assert.equal(evCount, 1)
  assert.equal(queries.at(-1).params.length, 15)
  assert.match(queries.at(-1).sql, /INSERT INTO credential_lifecycle_events[\s\S]*UNNEST[\s\S]*ON CONFLICT DO NOTHING/i)
  assert.equal(queries.at(-1).params[0].length, 1) // deduped by idempotency_key before UNNEST
  assert.doesNotMatch(String(queries.at(-1).params[11][0]), /sk-ant-secret/)

  const deltaCount = await applyCredentialLifecycleDeltasPgAsync(mockPgPool, [
    { lifecycle_id: 'lc-pg-1', requests: 2, input_tokens: 100, total_cost: 0.02 },
    { lifecycle_id: 'lc-pg-1', requests: 3, input_tokens: 50, total_cost: 0.03 },
  ])
  assert.equal(deltaCount, 1) // merged by lifecycle_id!
  assert.equal(queries.at(-1).params.length, 26)
  assert.deepEqual(queries.at(-1).params[7], [5]) // requests = 2 + 3
  assert.deepEqual(queries.at(-1).params[16], [150]) // input_tokens = 100 + 50

  // D1: listCredentialLifecyclesPgAsync honors both snake_case and camelCase filter keys + dead/ILIKE/owner/sort
  await listCredentialLifecyclesPgAsync(mockPgPool, {
    slot_id: 'vm-31',
    credential_key: 'openai:acc-1',
    provider: 'openai',
    status: 'active',
  })
  const pgListQuery = queries.at(-1)
  assert.match(pgListQuery.sql, /slot_id = \$2/)
  assert.match(pgListQuery.sql, /credential_key = \$3/)
  assert.deepEqual(pgListQuery.params.slice(0, 4), ['openai', 'vm-31', 'openai:acc-1', 'active'])

  await listCredentialLifecyclesPgAsync(mockPgPool, {
    status: 'dead',
    ownerUserId: 'tenant-1',
    q: 'alice',
    sort: 'ended_at_desc',
  })
  const pgDeadQuery = queries.at(-1)
  assert.match(pgDeadQuery.sql, /status = ANY\(\$1::text\[\]\)/)
  assert.match(pgDeadQuery.sql, /owner_user_id = \$2/)
  assert.match(pgDeadQuery.sql, /ILIKE \$3/)
  assert.match(pgDeadQuery.sql, /ORDER BY CASE WHEN ended_at IS NULL/)
  assert.deepEqual(pgDeadQuery.params.slice(0, 3), [['revoked', 'banned'], 'tenant-1', '%alice%'])

  await summarizeCredentialLifecyclesPgAsync(mockPgPool, { ownerUserId: 'tenant-1', status: 'revoked' })
  const pgSummarySql = queries
    .slice(-2)
    .map((q) => q.sql)
    .join('\n')
  assert.match(pgSummarySql, /GROUP BY provider, status/)
  assert.doesNotMatch(pgSummarySql, /status =/)

  await queryCredentialLifecycleEventsPgAsync(mockPgPool, {
    ownerUserId: 'tenant-1',
    eventType: 'revoked,banned',
    q: 'org',
  })
  const pgEventListSql = queries
    .slice(-3)
    .map((q) => q.sql)
    .join('\n')
  assert.match(pgEventListSql, /credential_lifecycle_events/)
  assert.match(pgEventListSql, /event_type = ANY/)
  assert.match(pgEventListSql, /ILIKE/)

  // Tracker with mock PG pool: recovers cleanly from transient flush error without losing live stats
  const { db, close } = await openTestDatabase({ prefix: 'db_lc_pg' })
  try {
    const pgTracker = createCredentialLifecycleTracker({ db, pgPool: mockPgPool, flushIntervalMs: 0 })
    pgTracker.onCredentialLoaded({
      slotId: 'vm-31',
      provider: 'openai',
      credentialKey: 'openai:acc-pg',
      email: 'pg@example.com',
    })
    pgTracker.recordRequest({ vm_id: 'vm-31', status: 200, input_tokens: 400, output_tokens: 100, total_cost: 0.04 })

    failNext = true
    await assert.rejects(() => pgTracker.flush(), /simulated pg transient error/)
    assert.equal(pgTracker.getSlotLifecycleSummary('vm-31')?.requests, 1)
    assert.equal(pgTracker.pendingCounts().pendingStructural, 1)
    assert.equal(pgTracker.pendingCounts().pendingDeltas, 1)

    const flushed = await pgTracker.flush()
    assert.deepEqual(flushed, { structural: 1, deltas: 1, events: 1 })
    assert.equal(pgTracker.pendingCounts().pendingStructural, 0)
    assert.equal(pgTracker.pendingCounts().pendingDeltas, 0)
    assert.equal(pgTracker.pendingCounts().pendingEvents, 0)
    await pgTracker.stop()
  } finally {
    await close()
  }
})

test('credential lifecycles 084 metadata, owner_user_id tenant isolation & backfill, summary overlay, events dedup, banned status, and multicast ended listeners', async (t) => {
  const { db, close } = await openTestDatabase({ prefix: 'db_lc_084' })
  t.after(async () => await close())
  const slotRegistry = createSlotIdentityRegistry({ db })
  slotRegistry.ensureSlot({ rawId: 'vm-11', provider: 'anthropic', email: 'alice@tenant-a.test' })
  slotRegistry.ensureSlot({ rawId: 'vm-21', provider: 'openai', email: 'bob@tenant-b.test' })
  slotRegistry.ensureSlot({ rawId: 'gemini-aaa111111111111111111111', provider: 'gemini', email: 'gem@tenant-a.test' })

  // Seed historical rows without owner_user_id + live vms/gemini_environment_owners to verify idempotent backfill
  const nowIso = '2026-12-01T00:00:00.000Z'
  db.prepare(
    `INSERT INTO vms (id, name, status, vm_json, owner_user_id, created_at, updated_at)
     VALUES (?, ?, ?, ?, ?, ?, ?)`,
  ).run('vm-legacy', 'vm-a-99', 'running', '{}', 'tenant-a', nowIso, nowIso)
  db.prepare(
    `INSERT INTO gemini_environment_owners (env_id, owner_user_id, created_at)
     VALUES (?, ?, ?)`,
  ).run('gemini-legacy11111111111111111', 'tenant-b', nowIso)

  const repo = new CredentialLifecyclesRepo(db)
  repo.upsertStructural({
    lifecycle_id: 'lc-legacy-vm',
    credential_key: 'claude:legacy-1',
    provider: 'anthropic',
    slot_id: 'vm-legacy',
    email: 'legacy@tenant-a.test',
    status: 'deleted',
    loaded_at: '2026-11-30T00:00:00.000Z',
    ended_at: '2026-11-30T06:00:00.000Z',
    end_reason: 'vm_deleted',
  })
  repo.upsertStructural({
    lifecycle_id: 'lc-legacy-gem',
    credential_key: 'gemini:email:legacy@tenant-b.test',
    provider: 'gemini',
    slot_id: 'gemini:gemini-legacy11111111111111111',
    email: 'legacy@tenant-b.test',
    status: 'revoked',
    loaded_at: '2026-11-30T01:00:00.000Z',
    ended_at: '2026-11-30T05:00:00.000Z',
    end_reason: 'reauth_required',
  })

  // Creating tracker runs best-effort backfillMissingOwnerUserIds automatically
  const tracker = createCredentialLifecycleTracker({ db, slotRegistry, flushIntervalMs: 0 })
  try {
    assert.equal(repo.get('lc-legacy-vm')?.owner_user_id, 'tenant-a')
    assert.equal(repo.get('lc-legacy-gem')?.owner_user_id, 'tenant-b')

    // Multicast addEndedListener + coexistence with setEndedListener
    const legacyHits = []
    const multiHitsA = []
    const multiHitsB = []
    tracker.setEndedListener((ev) => legacyHits.push(ev))
    const unsubA = tracker.addEndedListener((ev) => multiHitsA.push(ev))
    tracker.addEndedListener((ev) => {
      multiHitsB.push(ev)
      throw new Error('listener error must not break others')
    })

    // Load credentials with metadata & owner_user_id
    const lcA = tracker.onCredentialLoaded({
      slotId: 'vm-11',
      provider: 'anthropic',
      credentialKey: 'claude:acc-a1',
      email: 'alice@tenant-a.test',
      ownerUserId: 'tenant-a',
      loadSource: 'cookie',
      actor: 'user:tenant-a',
      loadedAt: '2026-12-02T00:00:00.000Z',
    })
    assert.equal(lcA.owner_user_id, 'tenant-a')
    assert.equal(lcA.load_source, 'cookie')
    assert.equal(lcA.actor, 'user:tenant-a')

    // Explicit reimport of same credential emits 'reimported'
    tracker.onCredentialLoaded({
      slotId: 'vm-11',
      provider: 'anthropic',
      credentialKey: 'claude:acc-a1',
      email: 'alice@tenant-a.test',
      ownerUserId: 'tenant-a',
      loadSource: 'oauth',
      actor: 'user:tenant-a',
      loadedAt: '2026-12-02T00:05:00.000Z',
    })

    // OpenAI slot owned by tenant-b
    tracker.onCredentialLoaded({
      slotId: 'vm-21',
      provider: 'openai',
      credentialKey: 'openai:acc-b1',
      email: 'bob@tenant-b.test',
      ownerUserId: 'tenant-b',
      loadSource: 'codex_import',
      actor: 'admin:root',
      loadedAt: '2026-12-02T01:00:00.000Z',
    })

    // End vm-11 as banned with sensitive token in detail -> redacted & clamped <= 300 chars
    const longDirtyDetail = `Organization disabled with sk-ant-api03-SECRETTOKEN123456 and Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.sig ${'x'.repeat(350)}`
    const endedA = tracker.onCredentialEnded({
      slotId: 'vm-11',
      provider: 'anthropic',
      status: 'banned',
      reason: 'organization_disabled',
      endDetail: longDirtyDetail,
      actor: 'system',
      at: '2026-12-02T02:00:00.000Z',
    })
    assert.equal(endedA.status, 'banned')
    assert.equal(endedA.end_reason, 'organization_disabled')
    assert.ok(endedA.end_detail.length <= 300)
    assert.doesNotMatch(endedA.end_detail, /sk-ant-api03-SECRETTOKEN/)
    assert.doesNotMatch(endedA.end_detail, /eyJhbGci/)
    assert.equal(sanitizeLifecycleDetail('access_token=abc123456789'), 'access_token=[redacted]')

    assert.equal(legacyHits.length, 1)
    assert.equal(multiHitsA.length, 1)
    assert.equal(multiHitsB.length, 1)
    assert.equal(multiHitsA[0].status, 'banned')
    assert.equal(multiHitsA[0].ownerUserId, 'tenant-a')

    // Unsubscribe A, verify B still receives next ended event
    unsubA()

    // Explicit dead-slot-reaper events + idempotency_key dedup BEFORE flush
    const ev1 = tracker.recordEvent({
      slotId: 'vm-11',
      provider: 'anthropic',
      lifecycleId: lcA.lifecycle_id,
      credentialKey: 'claude:acc-a1',
      ownerUserId: 'tenant-a',
      eventType: 'auto_close_scheduled',
      reason: 'organization_disabled',
      detail: 'scheduled auto close in 3600s',
      actor: 'system',
      meta: { scheduled_close_at: '2026-12-02T03:00:00.000Z' },
      idempotencyKey: `${lcA.lifecycle_id}:auto_close_scheduled`,
      createdAt: '2026-12-02T02:00:01.000Z',
    })
    assert.ok(ev1)
    const ev1Dup = tracker.recordEvent({
      slotId: 'vm-11',
      provider: 'anthropic',
      lifecycleId: lcA.lifecycle_id,
      eventType: 'auto_close_scheduled',
      idempotencyKey: `${lcA.lifecycle_id}:auto_close_scheduled`,
      createdAt: '2026-12-02T02:00:02.000Z',
    })
    assert.equal(ev1Dup, null)

    // Pre-flush zero-latency overlay: queryLifecyclesWithSummary & queryEvents see unflushed rows immediately
    const preFlushTenantA = tracker.queryLifecyclesWithSummary({ ownerUserId: 'tenant-a', status: 'dead' })
    assert.equal(preFlushTenantA.total, 1)
    assert.equal(preFlushTenantA.items[0].lifecycle_id, lcA.lifecycle_id)
    assert.equal(preFlushTenantA.summary.total_imported, 2) // lc-legacy-vm (deleted) + lcA (banned)
    assert.equal(preFlushTenantA.summary.by_status.banned, 1)
    assert.equal(preFlushTenantA.summary.by_status.deleted, 1)
    assert.equal(preFlushTenantA.summary.dead_total, 1)
    assert.equal(preFlushTenantA.summary.by_provider.anthropic.dead, 1)

    const preFlushEventsA = tracker.queryEvents({ ownerUserId: 'tenant-a' })
    assert.equal(preFlushEventsA.total, 4) // imported, reimported, banned, auto_close_scheduled
    assert.equal(preFlushEventsA.by_event_type.auto_close_scheduled, 1)
    assert.equal(preFlushEventsA.by_event_type.banned, 1)

    // Flush to SQLite and verify persisted queries, fuzzy search, dead alias, timeField, sort, and post-flush dedup
    await tracker.flush()

    // Duplicate idempotency_key AFTER flush is silently ignored by DB UNIQUE constraint
    const ev1PostFlushDup = repo.insertEvent({
      idempotency_key: `${lcA.lifecycle_id}:auto_close_scheduled`,
      lifecycle_id: lcA.lifecycle_id,
      provider: 'anthropic',
      slot_id: 'vm-11',
      owner_user_id: 'tenant-a',
      event_type: 'auto_close_scheduled',
      created_at: '2026-12-02T02:00:05.000Z',
    })
    assert.equal(ev1PostFlushDup, false)

    // Verify all-tenant global summary + dead alias + q search + timeField=ended_at
    const allDead = tracker.queryLifecyclesWithSummary({
      status: 'dead',
      timeField: 'ended_at',
      since: '2026-11-30T00:00:00.000Z',
      sort: 'ended_at_desc',
    })
    assert.equal(allDead.total, 2) // lcA (banned 12-02) + lc-legacy-gem (revoked 11-30)
    assert.equal(allDead.items[0].lifecycle_id, lcA.lifecycle_id)
    assert.equal(allDead.items[1].lifecycle_id, 'lc-legacy-gem')
    assert.equal(allDead.summary.by_status.banned, 1)
    assert.equal(allDead.summary.by_status.revoked, 1)
    assert.equal(allDead.summary.dead_total, 2)

    const fuzzy = tracker.queryLifecyclesWithSummary({ q: 'organization_disabled' })
    assert.equal(fuzzy.total, 1)
    assert.equal(fuzzy.items[0].email, 'alice@tenant-a.test')

    // Tenant B only sees tenant-b rows (never tenant-a's)
    const tenantB = tracker.queryLifecyclesWithSummary({ ownerUserId: 'tenant-b' })
    assert.equal(tenantB.total, 2) // lc-legacy-gem + vm-21
    assert.ok(tenantB.items.every((r) => r.owner_user_id === 'tenant-b'))
    assert.equal(tenantB.summary.by_status.active, 1)
    assert.equal(tenantB.summary.by_status.revoked, 1)
    assert.equal(tenantB.summary.dead_total, 1)

    // Post-flush status transition on persisted row (vm-21 active -> revoked) is reflected in summary overlay BEFORE flush
    tracker.onCredentialEnded({
      slotId: 'vm-21',
      provider: 'openai',
      status: 'revoked',
      reason: 'oauth_revoked',
      at: '2026-12-02T03:00:00.000Z',
    })
    assert.equal(multiHitsA.length, 1) // unsubscribed
    assert.equal(multiHitsB.length, 2)
    const tenantBAfterEnd = tracker.queryLifecyclesWithSummary({ ownerUserId: 'tenant-b', status: 'active' })
    assert.equal(tenantBAfterEnd.total, 0)
    assert.equal(tenantBAfterEnd.summary.by_status.active, 0)
    assert.equal(tenantBAfterEnd.summary.by_status.revoked, 2)
    assert.equal(tenantBAfterEnd.summary.dead_total, 2)

    await tracker.flush()
    const postEventsA = tracker.queryEvents({ ownerUserId: 'tenant-a', eventType: 'banned,auto_close_scheduled' })
    assert.equal(postEventsA.total, 2)
    assert.equal(postEventsA.by_event_type.imported, 1)
    assert.equal(postEventsA.by_event_type.reimported, 1)
    assert.equal(postEventsA.by_event_type.banned, 1)
    assert.equal(postEventsA.by_event_type.auto_close_scheduled, 1)
    assert.deepEqual(postEventsA.items[0].meta, { scheduled_close_at: '2026-12-02T03:00:00.000Z' })
  } finally {
    await tracker.stop()
  }
})
