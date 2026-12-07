import test from 'node:test'
import assert from 'node:assert/strict'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { ApiEndpointStore, publicEndpointView } from '../../src/lib/admin/api-endpoints.mjs'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'

async function openStores(t) {
  const testDb = await openTestDatabase({ prefix: 'api_endpoints' })
  t.after(async () => {
    await testDb.close()
  })
  return {
    testDb,
    store: new ApiEndpointStore({ db: testDb.db, pgPool: testDb.pgPool }),
    keys: new ApiKeyStore({ db: testDb.db, pgPool: testDb.pgPool }),
  }
}

test('create endpoint with keys and models, list masks keys', async (t) => {
  const { store } = await openStores(t)
  const rec = store.create({
    name: 'openrouter',
    base_url: 'https://example.com',
    prefix: 'or',
    api_key_entries: [{ api_key: 'sk-or-secret-key-one' }],
    models: [{ name: 'moonshotai/kimi', alias: 'kimi' }],
  })
  assert.equal(rec.base_url, 'https://example.com')
  assert.equal(rec.api_key_entries.length, 1)
  assert.equal(rec.models[0].alias, 'kimi')
  const listed = store.list()
  assert.ok(listed[0].api_key_entries[0].api_key.includes('…'))
  assert.ok(!listed[0].api_key_entries[0].api_key.includes('secret-key'))
})

test('create strips trailing /v1 from base_url', async (t) => {
  const { store } = await openStores(t)
  const rec = store.create({
    name: 'a',
    base_url: 'https://example.com/v1/',
    api_key_entries: [{ api_key: 'sk-or-xxxx' }],
    models: [{ name: 'm', alias: 'm' }],
  })
  assert.equal(rec.base_url, 'https://example.com')
})

test('official kinds lock base_url', async (t) => {
  const { store } = await openStores(t)
  const claude = store.create({ kind: 'claude', api_key_entries: [{ api_key: 'sk-ant-xxxx' }] })
  assert.equal(claude.kind, 'claude')
  assert.equal(claude.base_url, 'https://api.anthropic.com')
  assert.equal(claude.protocol, 'anthropic')
  const openai = store.create({ kind: 'openai', name: 'oai', api_key_entries: [{ api_key: 'sk-oai-xxxx' }] })
  assert.equal(openai.kind, 'openai')
  assert.equal(openai.base_url, 'https://api.openai.com')
  assert.equal(openai.protocol, 'openai')
})

test('endpoint risk review defaults off and preserves explicit toggles across reloads', async (t) => {
  const { testDb } = await openStores(t)
  let store = new ApiEndpointStore({ db: testDb.db, pgPool: testDb.pgPool })
  const rec = store.create({ kind: 'claude' })
  assert.equal(rec.risk_review_enabled, false)
  assert.equal(store.listRaw()[0].risk_review_enabled, false)
  assert.equal(store.update(rec.id, { risk_review_enabled: true }).risk_review_enabled, true)
  store = new ApiEndpointStore({ db: testDb.db, pgPool: testDb.pgPool })
  assert.equal(store.list()[0].risk_review_enabled, true)
  assert.equal(store.update(rec.id, { name: 'renamed' }).risk_review_enabled, true)
  assert.equal(store.update(rec.id, { risk_review_enabled: false }).risk_review_enabled, false)
  const enabled = store.create({ kind: 'claude', risk_review_enabled: true })
  assert.equal(enabled.risk_review_enabled, true)
  store = new ApiEndpointStore({ db: testDb.db, pgPool: testDb.pgPool })
  assert.equal(store.getRaw(rec.id).risk_review_enabled, false)
  assert.equal(store.getRaw(enabled.id).risk_review_enabled, true)
})

test('endpoint body policy defaults to caller and survives reloads (#1321)', async (t) => {
  const { testDb } = await openStores(t)
  let store = new ApiEndpointStore({ db: testDb.db, pgPool: testDb.pgPool })
  const rec = store.create({ kind: 'claude' })
  assert.equal(rec.body_policy, 'caller')
  assert.equal(store.listRaw()[0].body_policy, 'caller')
  assert.equal(store.update(rec.id, { body_policy: 'persona' }).body_policy, 'persona')
  store = new ApiEndpointStore({ db: testDb.db, pgPool: testDb.pgPool })
  assert.equal(store.list()[0].body_policy, 'persona')
  assert.equal(store.update(rec.id, { name: 'renamed' }).body_policy, 'persona')
  assert.equal(store.update(rec.id, { body_policy: 'caller' }).body_policy, 'caller')
  const opted = store.create({ kind: 'claude', body_policy: 'persona' })
  assert.equal(opted.body_policy, 'persona')
  store = new ApiEndpointStore({ db: testDb.db, pgPool: testDb.pgPool })
  assert.equal(store.getRaw(rec.id).body_policy, 'caller')
  assert.equal(store.getRaw(opted.id).body_policy, 'persona')
})

test('endpoint body policy rejects unknown values', async (t) => {
  const { store } = await openStores(t)
  const rec = store.create({ kind: 'claude', body_policy: 'caller' })
  assert.throws(() => store.update(rec.id, { body_policy: 'nope' }), { code: 'invalid_body_policy' })
  assert.throws(() => store.update(rec.id, { body_policy: true }), { code: 'invalid_body_policy' })
  assert.equal(store.getRaw(rec.id).body_policy, 'caller')
  assert.throws(() => store.create({ kind: 'claude', body_policy: 'persona_full' }), {
    code: 'invalid_body_policy',
  })
})

test('endpoint risk review rejects nonboolean values without changing the stored setting', async (t) => {
  const { store } = await openStores(t)
  const rec = store.create({ kind: 'claude', risk_review_enabled: true })
  for (const value of ['false', 0, null, {}]) {
    assert.throws(() => store.create({ kind: 'claude', risk_review_enabled: value }), { code: 'invalid_risk_review' })
    assert.throws(() => store.update(rec.id, { risk_review_enabled: value }), { code: 'invalid_risk_review' })
    assert.equal(store.getRaw(rec.id).risk_review_enabled, true)
  }
})

test('sk-kin category defaults oauth and can switch to api', async (t) => {
  const { keys } = await openStores(t)
  const rec = keys.create({ name: 'c' })
  assert.equal(rec.category, 'oauth')
  const updated = keys.update(rec.id, { category: 'api' })
  assert.equal(updated.category, 'api')
  assert.equal(keys.list()[0].category, 'api')
})

test('ApiEndpointsRepo.listHydrated executes constant 3 flat queries instead of 1+2N', async (t) => {
  const { store } = await openStores(t)
  for (let i = 0; i < 4; i += 1) {
    store.create({
      name: `ep-${i}`,
      base_url: `https://api-${i}.example.com`,
      api_key_entries: [{ api_key: `sk-test-endpoint-${i}` }],
      models: [{ name: `m-${i}-a` }, { name: `m-${i}-b` }],
    })
  }
  const repo = store.repo
  let calls = 0
  for (const stmt of [repo._listEp, repo._listAllKeys, repo._listAllModels, repo._listKeys, repo._listModels]) {
    const orig = stmt.all.bind(stmt)
    stmt.all = (...args) => {
      calls += 1
      return orig(...args)
    }
  }
  const items = repo.listHydrated()
  assert.equal(items.length, 4)
  assert.equal(calls, 3, 'listHydrated must run exactly 3 flat queries regardless of endpoint count')
  for (const item of items) {
    assert.equal(item.api_key_entries.length, 1)
    assert.equal(item.models.length, 2)
  }
})

test('updating custom headers preserves stored auth_scheme and rejects array headers across sync and async', async (t) => {
  const { store } = await openStores(t)
  const created = await store.createAsync({
    name: 'anthropic-proxy',
    kind: 'custom',
    protocol: 'anthropic',
    base_url: 'https://proxy.example.com',
    auth_scheme: 'authorization_bearer',
    headers: { 'x-upstream-region': 'eu' },
  })
  assert.equal(publicEndpointView(created).auth_scheme, 'authorization_bearer')
  assert.deepEqual(publicEndpointView(created).headers, { 'x-upstream-region': 'eu' })

  // Editing custom headers without re-sending auth_scheme must NOT silently revert to x-api-key.
  const updatedSync = store.update(created.id, { headers: { 'x-upstream-region': 'us', 'x-trace': '1' } })
  assert.equal(publicEndpointView(updatedSync).auth_scheme, 'authorization_bearer')
  assert.deepEqual(publicEndpointView(updatedSync).headers, { 'x-upstream-region': 'us', 'x-trace': '1' })

  const updatedAsync = await store.updateAsync(created.id, { headers: { 'x-only': 'yes' } })
  assert.equal(publicEndpointView(updatedAsync).auth_scheme, 'authorization_bearer')
  assert.deepEqual(publicEndpointView(updatedAsync).headers, { 'x-only': 'yes' })

  // Explicit auth_scheme reset (`''`) restores protocol default (`x_api_key`).
  const reset = await store.updateAsync(created.id, { auth_scheme: '' })
  assert.equal(publicEndpointView(reset).auth_scheme, 'x_api_key')

  // Non-plain-object headers (arrays) are rejected cleanly.
  assert.throws(() => store.update(created.id, { headers: ['bad'] }), { code: 'invalid_headers' })
  await assert.rejects(() => store.createAsync({ base_url: 'https://a.example.com', headers: [] }), {
    code: 'invalid_headers',
  })
})

test('create and createAsync validate all api_key_entries atomically without leaving partial endpoints', async (t) => {
  const { store } = await openStores(t)
  assert.throws(
    () =>
      store.create({
        name: 'bad-sync',
        base_url: 'https://sync.example.com',
        models: [{ name: 'claude-sonnet-4-6', alias: 'sonnet' }],
        api_key_entries: [{ api_key: 'sk-valid-first' }, { api_key: 'bad' }],
      }),
    { code: 'key_too_short' },
  )
  assert.deepEqual(store.listRaw(), [])

  await assert.rejects(
    () =>
      store.createAsync({
        name: 'bad-async',
        base_url: 'https://async.example.com',
        models: [{ name: 'claude-sonnet-4-6', alias: 'sonnet' }],
        api_key_entries: [{ api_key: 'sk-valid-first' }, { api_key: 'xy' }],
      }),
    { code: 'key_too_short' },
  )
  assert.deepEqual(await store.listRawAsync(), [])
})

test('PgSyncDb multi-statement exec rollback against live PG18 does not pin 25P02 aborted client', async (t) => {
  const { testDb } = await openStores(t)
  assert.throws(() => {
    testDb.db.exec(
      "BEGIN; INSERT INTO settings (key, value) VALUES ('tx_probe', '\"1\"'); SELECT * FROM __missing_rel__; COMMIT;",
    )
  })
  assert.equal(testDb.db.isTransaction, false)
  // Follow-up query must succeed cleanly (no 25P02 aborted tx pinned on worker port) and rolled-back row must be absent.
  const row = testDb.db.prepare("SELECT value FROM settings WHERE key = 'tx_probe'").get()
  assert.equal(row, undefined)
})
