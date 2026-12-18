import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { ApiKeyStore, generateApiKey, maskApiKey, makeApiKeyGateError } from '../../src/lib/admin/api-keys.mjs'
import { ApiKeysRepo } from '../../src/lib/db/repos/api-keys-repo.mjs'
import { SchedulerPoolsRepo } from '../../src/lib/db/repos/scheduler-pools-repo.mjs'
import { getCacheRuntime } from '../../src/lib/cache/index.mjs'
import { resolveEmbeddedControlPlanePolicy } from '../../src/lib/http/graceful-shutdown.mjs'

async function tmpStore(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-keys-'))
  const testDb = await openTestDatabase({ dataDir: dir, prefix: 'api_keys' })
  t.after(async () => {
    await testDb.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  return new ApiKeyStore({ dataDir: dir, db: testDb.db, writeBehindUsage: false })
}

test('generateApiKey uses sk-vm- prefix and is long enough', () => {
  const k = generateApiKey()
  assert.match(k, /^sk-vm-[a-f0-9]{64}$/)
  assert.notEqual(k, generateApiKey())
})

test('maskApiKey hides middle', () => {
  const k = 'sk-vm-' + 'a'.repeat(64)
  const m = maskApiKey(k)
  assert.ok(m.includes('…'))
  assert.ok(!m.includes('a'.repeat(20)))
})

test('create + authenticate + list mask', async (t) => {
  const store = await tmpStore(t)
  const rec = store.create({
    name: 'demo',
    max_concurrency: 3,
    quota_requests: 10,
    rpm: 60,
  })
  assert.equal(rec.name, 'demo')
  assert.equal(rec.max_concurrency, 3)
  assert.equal(rec.quota_requests, 10)
  const auth = store.authenticate(rec.key)
  assert.equal(auth.ok, true)
  assert.equal(auth.record.id, rec.id)
  const stored = store.getById(rec.id)
  assert.notEqual(stored.key, rec.key)
  assert.match(stored.key, /^hmac:/)
  assert.ok(stored.key_hash)
  const listed = store.list()
  assert.equal(listed.length, 1)
  assert.ok(listed[0].key.includes('…'))
  assert.notEqual(listed[0].key, rec.key)
})

test('device_id_trust: defaults to trusted, round-trips untrusted, rejects unknown values', async (t) => {
  const store = await tmpStore(t)
  const plain = store.create({ name: 'direct' })
  assert.equal(store.getById(plain.id).device_id_trust, 'trusted')
  assert.equal(store.list().find((k) => k.id === plain.id).device_id_trust, 'trusted')

  const relay = store.create({ name: 'relay', device_id_trust: 'untrusted' })
  assert.equal(store.getById(relay.id).device_id_trust, 'untrusted')
  assert.equal(store.authenticate(relay.key).record.device_id_trust, 'untrusted')
  assert.equal(store.list().find((k) => k.id === relay.id).device_id_trust, 'untrusted')

  // An unrelated patch keeps the setting; an explicit patch flips it; null resets to the default.
  store.update(relay.id, { name: 'relay-renamed' })
  assert.equal(store.getById(relay.id).device_id_trust, 'untrusted')
  store.update(plain.id, { device_id_trust: 'UNTRUSTED' })
  assert.equal(store.getById(plain.id).device_id_trust, 'untrusted')
  store.update(plain.id, { device_id_trust: null })
  assert.equal(store.getById(plain.id).device_id_trust, 'trusted')

  assert.throws(() => store.update(relay.id, { device_id_trust: 'relay' }), { code: 'invalid_device_id_trust' })
  assert.throws(() => store.create({ name: 'bad', device_id_trust: 'maybe' }), { code: 'invalid_device_id_trust' })
  assert.equal(store.getById(relay.id).device_id_trust, 'untrusted')
})

test('reveal returns the plaintext for copy; rotate swaps it in place', async (t) => {
  const store = await tmpStore(t)
  const rec = store.create({ name: 'copyable', max_concurrency: 4 })
  const listed = store.list()[0]
  assert.equal(listed.revealable, true)
  assert.ok(listed.key.includes('…'), 'list stays masked')

  const shown = store.reveal(rec.id)
  assert.equal(shown.ok, true)
  assert.equal(shown.key, rec.key)

  const rotated = store.rotate(rec.id)
  assert.notEqual(rotated.key, rec.key)
  assert.equal(store.authenticate(rec.key).ok, false, 'old value dies')
  assert.equal(store.authenticate(rotated.key).ok, true)
  assert.equal(store.reveal(rec.id).key, rotated.key)
  const kept = store.getById(rec.id)
  assert.equal(kept.name, 'copyable')
  assert.equal(kept.max_concurrency, 4)
})

test('reveal reports hash-only rows as unrecoverable', async (t) => {
  const store = await tmpStore(t)
  const rec = store.create({ name: 'legacy' })
  const row = store.getById(rec.id)
  row.key_secret = null
  store.repo.update(row)

  const out = store.reveal(rec.id)
  assert.equal(out.ok, false)
  assert.equal(out.code, 'key_not_recoverable')
  assert.equal(store.list()[0].revealable, false)
  assert.equal(store.reveal('key_missing'), null)
  assert.equal(store.authenticate(rec.key).ok, true, 'auth still works off the hash')
})

test('key_secret is encrypted at rest when KIN_DB_SECRET is set', async (t) => {
  const prev = process.env.KIN_DB_SECRET
  process.env.KIN_DB_SECRET = 'unit-test-secret'
  try {
    const store = await tmpStore(t)
    const rec = store.create({ name: 'enc' })
    const row = store.getById(rec.id)
    assert.match(row.key_secret, /^enc:v1:/)
    assert.ok(!row.key_secret.includes(rec.key))
    assert.equal(store.reveal(rec.id).key, rec.key)
  } finally {
    if (prev === undefined) delete process.env.KIN_DB_SECRET
    else process.env.KIN_DB_SECRET = prev
  }
})

test('canAccept rejects disabled / expired / quota / concurrency', async (t) => {
  const store = await tmpStore(t)
  const rec = store.create({
    name: 'lim',
    max_concurrency: 1,
    quota_requests: 2,
    rpm: 0,
  })
  assert.equal(store.canAccept(rec).ok, true)

  store.update(rec.id, { status: 'disabled' })
  assert.equal(store.canAccept(store.getById(rec.id)).code, 'api_key_disabled')
  store.update(rec.id, { status: 'active' })

  store.update(rec.id, {
    expires_at: new Date(Date.now() - 1000).toISOString(),
  })
  assert.equal(store.canAccept(store.getById(rec.id)).code, 'api_key_expired')
  store.update(rec.id, { expires_at: null })

  const a = store.acquire(store.getById(rec.id))
  assert.equal(a.ok, true)
  const blocked = store.canAccept(store.getById(rec.id))
  assert.equal(blocked.code, 'api_key_concurrency_limit')
  store.release(rec.id)

  store.recordUsage(rec.id)
  store.recordUsage(rec.id)
  assert.equal(store.canAccept(store.getById(rec.id)).code, 'api_key_quota_exhausted')
})

test('rpm window blocks then recovers', async (t) => {
  const store = await tmpStore(t)
  const rec = store.create({
    name: 'rpm',
    max_concurrency: 0,
    quota_requests: 0,
    rpm: 2,
  })
  assert.equal(store.acquire(rec).ok, true)
  store.release(rec)
  assert.equal(store.acquire(rec).ok, true)
  store.release(rec)
  const gate = store.canAccept(store.getById(rec.id))
  assert.equal(gate.code, 'api_key_rate_limit')
})

test('user concurrency caps regular users but never the admin operator', async (t) => {
  const store = await tmpStore(t)
  const now = new Date().toISOString()
  for (const [id, role] of [
    ['u-admin', 'admin'],
    ['u-user', 'user'],
  ]) {
    store.users.insert({
      id,
      username: id,
      password_hash: 'x',
      role,
      concurrency: 1,
      created_at: now,
      updated_at: now,
    })
  }
  const admin = store.create({
    name: 'admin-key',
    max_concurrency: 0,
    user_id: 'u-admin',
  })
  const user = store.create({
    name: 'user-key',
    max_concurrency: 0,
    user_id: 'u-user',
  })

  for (let i = 0; i < 3; i++) assert.equal(store.acquire(admin).ok, true)

  assert.equal(store.acquire(user).ok, true)
  const blocked = store.canAccept(user)
  assert.equal(blocked.code, 'user_concurrency_limit')
  assert.equal(blocked.status, 429)
  assert.equal(blocked.limit_type, 'user_concurrency')
  assert.equal(blocked.current, 1)
  assert.equal(blocked.limit, 1)
  assert.equal(blocked.remaining, 0)
  assert.equal(blocked.reset_at, null)
  assert.equal(blocked.retry_after, 1)
  assert.deepEqual(blocked.detail, { inflight: 1, max: 1 })
})

test('update reset_quota and remove', async (t) => {
  const store = await tmpStore(t)
  const rec = store.create({ name: 'x', quota_requests: 5 })
  store.recordUsage(rec.id)
  store.recordUsage(rec.id)
  assert.equal(store.getById(rec.id).quota_requests_used, 2)
  store.update(rec.id, { reset_quota: true })
  assert.equal(store.getById(rec.id).quota_requests_used, 0)
  assert.equal(store.remove(rec.id), true)
  assert.equal(store.getById(rec.id), null)
  assert.equal(store.authenticate(rec.key).ok, false)
})

test('recordUsage accumulates cache token columns', async (t) => {
  const store = await tmpStore(t)
  const rec = store.create({ name: 'cache' })
  store.recordUsage(rec.id, {
    input_tokens: 10,
    output_tokens: 5,
    cache_read_input_tokens: 3,
    cache_creation_input_tokens: 7,
  })
  store.recordUsage(rec.id, {
    input_tokens: 1,
    output_tokens: 1,
    cache_read_tokens: 2,
  })
  const saved = store.getById(rec.id)
  assert.equal(saved.tokens_in, 11)
  assert.equal(saved.tokens_out, 6)
  assert.equal(saved.cache_read_tokens, 5)
  assert.equal(saved.cache_creation_tokens, 7)
})

test('custom key rejected when duplicate', async (t) => {
  const store = await tmpStore(t)
  store.create({ name: 'a', key: 'sk-kin-customkey0001' })
  assert.throws(() => store.create({ name: 'b', key: 'sk-kin-customkey0001' }), /exists/)
})

test('keys persist across store re-open (same database)', async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-keys-'))
  const testDb = await openTestDatabase({ dataDir: dir, prefix: 'api_keys_persist' })
  t.after(async () => {
    await testDb.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  const store = new ApiKeyStore({ dataDir: dir, db: testDb.db, writeBehindUsage: false })
  const rec = store.create({ name: 'persist', quota_requests: 9 })
  store.recordUsage(rec.id, { input_tokens: 11, output_tokens: 22 })

  const store2 = new ApiKeyStore({ dataDir: dir, db: testDb.db, writeBehindUsage: false })
  const again = store2.getById(rec.id)
  assert.ok(again, 'record should survive re-open')
  assert.equal(again.name, 'persist')
  assert.equal(again.quota_requests_used, 1)
  assert.equal(again.tokens_in, 11)
  assert.equal(again.tokens_out, 22)
  assert.equal(store2.authenticate(rec.key).ok, true)
})

test('group_type all is the default and a platform group keeps its VM list', async (t) => {
  const store = await tmpStore(t)
  const open = store.create({ name: 'global' })
  assert.equal(store.list()[0].group_type, 'all')
  assert.deepEqual(store.list()[0].allowed_vms, [])
  const scoped = store.create({
    name: 'claude',
    group_type: 'anthropic',
    allowed_vms: ['vm-01', 'vm-03'],
  })
  assert.equal(store.getById(scoped.id).group_type, 'anthropic')
  assert.equal(
    store
      .list()
      .find((k) => k.id === scoped.id)
      .allowed_vms.join(','),
    'vm-01,vm-03',
  )
  const widened = store.update(scoped.id, { group_type: 'all' })
  assert.equal(widened.group_type, 'all')
  assert.equal(widened.allowed_vms, '[]')
  assert.throws(() => store.create({ name: 'bare', group_type: 'openai' }), /至少勾选一台 VM/)
  store.update(open.id, { status: 'disabled' })
  assert.equal(store.getById(open.id).group_type, 'all')
})

test('over-limit verdicts unify 402 (spend) vs 429 (RPM/concurrency/requests), metadata, Retry-After, and legacy error.type (#911)', async (t) => {
  const store = await tmpStore(t)
  const now = Date.parse('2026-11-24T12:00:00.000Z')

  // 1) Total USD quota -> 402 + quota_error + limit_type='usd_quota', no Retry-After
  const usdKey = store.create({
    name: 'usd',
    quota: 2,
    rpm: 0,
    max_concurrency: 0,
  })
  store.recordUsage(usdKey.id, { total_cost: 2.5 })
  const usdGate = store.canAccept(store.getById(usdKey.id), now)
  assert.equal(usdGate.ok, false)
  assert.equal(usdGate.status, 402)
  assert.equal(usdGate.code, 'api_key_quota_exhausted')
  assert.equal(usdGate.limit_type, 'usd_quota')
  assert.equal(usdGate.current, 2.5)
  assert.equal(usdGate.limit, 2)
  assert.equal(usdGate.remaining, 0)
  assert.equal(usdGate.reset_at, null)
  assert.equal(usdGate.retry_after, null)
  const usdErr = makeApiKeyGateError(usdGate)
  assert.equal(usdErr.status, 402)
  assert.equal(usdErr.body.error.type, 'quota_error')
  assert.equal(usdErr.body.error.code, 'api_key_quota_exhausted')
  assert.equal(usdErr.body.error.details.limit_type, 'usd_quota')
  assert.equal(usdErr.body.error.details.current, 2.5)
  assert.equal(usdErr.body.error.details.limit, 2)
  assert.equal(usdErr.body.error.details.reset_at, null)
  assert.equal(usdErr.headers, undefined)

  // 2) 5h USD spend window -> 402 + rate_limit_error + reset_at + Retry-After
  const winKey = store.create({
    name: 'win5h',
    rate_limit_5h: 1,
    rpm: 0,
    max_concurrency: 0,
  })
  store.recordUsage(winKey.id, { total_cost: 1.2 })
  const freshWin = store.getById(winKey.id)
  const winStart = Date.parse(freshWin.window_5h_start)
  const winNow = winStart + 3600_000
  const winGate = store.canAccept(freshWin, winNow)
  assert.equal(winGate.ok, false)
  assert.equal(winGate.status, 402)
  assert.equal(winGate.code, 'api_key_rate_limit')
  assert.equal(winGate.limit_type, 'spend_5h')
  assert.equal(winGate.current, 1.2)
  assert.equal(winGate.limit, 1)
  assert.equal(winGate.remaining, 0)
  assert.equal(winGate.reset_at, new Date(winStart + 5 * 3600_000).toISOString())
  assert.equal(winGate.retry_after, 4 * 3600)
  const winErr = makeApiKeyGateError(winGate)
  assert.equal(winErr.status, 402)
  assert.equal(winErr.body.error.type, 'rate_limit_error')
  assert.equal(winErr.body.error.details.limit_type, 'spend_5h')
  assert.equal(winErr.headers['Retry-After'], String(4 * 3600))

  // 3) Request-count quota -> 429 + quota_error + limit_type='requests_quota'
  const reqKey = store.create({
    name: 'reqs',
    quota_requests: 1,
    rpm: 0,
    max_concurrency: 0,
  })
  store.recordUsage(reqKey.id, {})
  const reqGate = store.canAccept(store.getById(reqKey.id), now)
  assert.equal(reqGate.status, 429)
  assert.equal(reqGate.code, 'api_key_quota_exhausted')
  assert.equal(reqGate.limit_type, 'requests_quota')
  assert.equal(reqGate.current, 1)
  assert.equal(reqGate.limit, 1)
  assert.equal(reqGate.reset_at, null)
  const reqErr = makeApiKeyGateError(reqGate)
  assert.equal(reqErr.status, 429)
  assert.equal(reqErr.body.error.type, 'quota_error')
  assert.equal(reqErr.headers, undefined)

  // 4) RPM limit -> 429 + rate_limit_error + oldest+60s reset_at + Retry-After
  const rpmKey = store.create({ name: 'rpm-u', rpm: 2, max_concurrency: 0 })
  assert.equal(store.acquire(rpmKey, now - 20_000).ok, true)
  store.release(rpmKey)
  assert.equal(store.acquire(rpmKey, now - 5_000).ok, true)
  store.release(rpmKey)
  const rpmGate = store.canAccept(store.getById(rpmKey.id), now)
  assert.equal(rpmGate.status, 429)
  assert.equal(rpmGate.code, 'api_key_rate_limit')
  assert.equal(rpmGate.limit_type, 'rpm')
  assert.equal(rpmGate.current, 2)
  assert.equal(rpmGate.limit, 2)
  assert.equal(rpmGate.remaining, 0)
  assert.equal(rpmGate.reset_at, new Date(now + 40_000).toISOString())
  assert.equal(rpmGate.retry_after, 40)
  const rpmErr = makeApiKeyGateError(rpmGate)
  assert.equal(rpmErr.status, 429)
  assert.equal(rpmErr.body.error.type, 'rate_limit_error')
  assert.equal(rpmErr.headers['Retry-After'], '40')

  // 5) Key concurrency -> 429 + rate_limit_error + Retry-After: 1
  const concKey = store.create({ name: 'conc', max_concurrency: 1, rpm: 0 })
  assert.equal(store.acquire(concKey, now).ok, true)
  const concGate = store.canAccept(store.getById(concKey.id), now)
  assert.equal(concGate.status, 429)
  assert.equal(concGate.code, 'api_key_concurrency_limit')
  assert.equal(concGate.limit_type, 'key_concurrency')
  assert.equal(concGate.current, 1)
  assert.equal(concGate.limit, 1)
  assert.equal(concGate.reset_at, null)
  assert.equal(concGate.retry_after, 1)
  const concErr = makeApiKeyGateError(concGate)
  assert.equal(concErr.status, 429)
  assert.equal(concErr.body.error.type, 'rate_limit_error')
  assert.equal(concErr.headers['Retry-After'], '1')
  store.release(concKey)
})

test('dual-quota key reports 429 requests_quota when USD cap is raised while requests remain exhausted', async (t) => {
  const store = await tmpStore(t)
  const now = Date.parse('2026-11-24T12:00:00.000Z')
  const rec = store.create({
    name: 'dual',
    quota: 1,
    quota_requests: 2,
    rpm: 0,
    max_concurrency: 0,
  })
  store.recordUsage(rec.id, { total_cost: 0.6 })
  store.recordUsage(rec.id, { total_cost: 0.9 })
  assert.equal(store.getById(rec.id).status, 'quota_exhausted')

  // Raising USD quota alone leaves quota_requests exhausted so status stays quota_exhausted.
  store.update(rec.id, { quota: 10 })
  const updated = store.getById(rec.id)
  assert.equal(updated.status, 'quota_exhausted')

  const gate = store.canAccept(updated, now)
  assert.equal(gate.ok, false)
  assert.equal(gate.status, 429)
  assert.equal(gate.code, 'api_key_quota_exhausted')
  assert.equal(gate.limit_type, 'requests_quota')
  assert.equal(gate.current, 2)
  assert.equal(gate.limit, 2)
  assert.equal(gate.remaining, 0)
  assert.equal(gate.reset_at, null)
  assert.equal(gate.retry_after, null)

  const err = makeApiKeyGateError(gate)
  assert.equal(err.status, 429)
  assert.equal(err.body.error.type, 'quota_error')
  assert.equal(err.body.error.details.limit_type, 'requests_quota')
  assert.equal(err.headers, undefined)
})

test('lowered RPM computes reset_at and retry_after from the timestamp that frees capacity', async (t) => {
  const store = await tmpStore(t)
  const now = Date.parse('2026-11-24T12:00:00.000Z')
  const rec = store.create({ name: 'rpm-lowered', rpm: 4, max_concurrency: 0 })

  // 4 requests in the last 60s at -50s, -40s, -20s, -5s
  for (const offsetMs of [50_000, 40_000, 20_000, 5_000]) {
    assert.equal(store.acquire(rec, now - offsetMs).ok, true)
    store.release(rec)
  }

  // Lower RPM to 2: 3 oldest entries (-50s, -40s, -20s) must expire before count drops below 2.
  store.update(rec.id, { rpm: 2 })
  const lowered = store.getById(rec.id)
  const gate = store.canAccept(lowered, now)
  assert.equal(gate.ok, false)
  assert.equal(gate.status, 429)
  assert.equal(gate.code, 'api_key_rate_limit')
  assert.equal(gate.limit_type, 'rpm')
  assert.equal(gate.current, 4)
  assert.equal(gate.limit, 2)
  assert.equal(gate.remaining, 0)
  const expectedResetMs = now - 20_000 + 60_000
  assert.equal(gate.reset_at, new Date(expectedResetMs).toISOString())
  assert.equal(gate.retry_after, 40)

  // Still blocked 1ms before reset_at, accepted right at reset_at.
  assert.equal(store.canAccept(lowered, expectedResetMs - 1).ok, false)
  assert.equal(store.canAccept(lowered, expectedResetMs).ok, true)
})

test('ApiKeysRepo.recordUsage and recordUsageAsync use single-statement atomic CASE SQL without read-modify-write overwrite', async () => {
  const { DatabaseSync } = await import('node:sqlite')
  const sqlite = new DatabaseSync(':memory:')
  sqlite.exec(`
    CREATE TABLE api_keys (
      id TEXT PRIMARY KEY,
      name TEXT NOT NULL DEFAULT '',
      key TEXT NOT NULL,
      status TEXT NOT NULL DEFAULT 'active',
      max_concurrency INTEGER DEFAULT 5,
      quota_requests INTEGER NOT NULL DEFAULT 0,
      quota_requests_used INTEGER NOT NULL DEFAULT 0,
      rpm INTEGER DEFAULT 60,
      expires_at TEXT,
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL,
      last_used_at TEXT,
      requests INTEGER NOT NULL DEFAULT 0,
      tokens_in INTEGER NOT NULL DEFAULT 0,
      tokens_out INTEGER NOT NULL DEFAULT 0,
      cache_read_tokens INTEGER DEFAULT 0,
      cache_creation_tokens INTEGER DEFAULT 0,
      key_hash TEXT,
      key_prefix TEXT,
      key_suffix TEXT,
      category TEXT NOT NULL DEFAULT 'general',
      api_endpoint_id TEXT,
      note TEXT NOT NULL DEFAULT '',
      key_secret TEXT,
      group_type TEXT NOT NULL DEFAULT 'all',
      allowed_vms TEXT NOT NULL DEFAULT '[]',
      vm_pool_id TEXT,
      allowed_models TEXT NOT NULL DEFAULT '[]',
      permission_tier TEXT,
      owner_id TEXT,
      allowed_endpoints TEXT NOT NULL DEFAULT '[]',
      allowed_gemini_envs TEXT NOT NULL DEFAULT '[]',
      device_id_trust TEXT NOT NULL DEFAULT 'trusted',
      user_id TEXT,
      group_id INTEGER,
      quota REAL NOT NULL DEFAULT 0,
      quota_used REAL NOT NULL DEFAULT 0,
      rate_limit_5h REAL NOT NULL DEFAULT 0,
      usage_5h REAL NOT NULL DEFAULT 0,
      window_5h_start TEXT,
      rate_limit_1d REAL NOT NULL DEFAULT 0,
      usage_1d REAL NOT NULL DEFAULT 0,
      window_1d_start TEXT,
      rate_limit_7d REAL NOT NULL DEFAULT 0,
      usage_7d REAL NOT NULL DEFAULT 0,
      window_7d_start TEXT,
      ip_whitelist TEXT,
      ip_blacklist TEXT,
      deleted_at TEXT
    );
  `)
  const repo = new ApiKeysRepo(sqlite)
  const t0 = Date.parse('2026-12-07T00:00:00.000Z')
  const nowIso = new Date(t0).toISOString()
  const rec = repo.insert({
    id: 'k-atomic-1',
    name: 'atomic-win',
    key: 'hmac:atomic-1',
    status: 'active',
    max_concurrency: 5,
    quota: 100,
    rate_limit_5h: 50,
    rate_limit_1d: 200,
    created_at: nowIso,
    updated_at: nowIso,
  })

  // 1) Initial spend opens 5h/1d/7d windows at t0
  const r1 = repo.recordUsage(rec.id, {
    tokens_in: 100,
    tokens_out: 40,
    cost: 1.25,
    nowMs: t0,
  })
  assert.equal(r1.usage_5h, 1.25)
  assert.equal(r1.window_5h_start, nowIso)

  // Simulate a concurrent Rust data-plane increment landing directly in SQLite before next Node call
  sqlite
    .prepare(
      'UPDATE api_keys SET usage_5h = usage_5h + 3.0, usage_1d = usage_1d + 3.0, quota_used = quota_used + 3.0 WHERE id = ?',
    )
    .run(rec.id)

  // 1ms before 5h boundary -> must ADD onto the concurrent DB value (1.25 + 3.0 + 0.75 = 5.0), never overwrite!
  const r2 = repo.recordUsage(rec.id, {
    cost: 0.75,
    nowMs: t0 + 5 * 3600_000 - 1,
  })
  assert.equal(r2.usage_5h, 5.0)
  assert.equal(r2.window_5h_start, nowIso)

  // Exact 5h boundary (+18_000_000ms) -> 5h window resets to 2.0 while 1d window keeps accumulating (7.0)
  const r3 = repo.recordUsage(rec.id, { cost: 2.0, nowMs: t0 + 5 * 3600_000 })
  assert.equal(r3.usage_5h, 2.0)
  assert.equal(r3.window_5h_start, new Date(t0 + 5 * 3600_000).toISOString())
  assert.equal(r3.usage_1d, 7.0)
  assert.equal(r3.quota_used, 7.0)

  // 2) PgSyncDb (`engine === 'postgres'`) sync path executes PG_RECORD_USAGE_SQL (`$1..$9`, `RETURNING *`) in 1 query
  const syncPgCalls = []
  const mutatedSqls = []
  const fakePgSyncDb = {
    engine: 'postgres',
    _recordMutation(sql) {
      mutatedSqls.push(sql)
    },
    prepare(sql) {
      return {
        get(...params) {
          syncPgCalls.push({ op: 'get', sql, params })
          return { ...r3, id: rec.id, usage_5h: 3.5 }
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
  const pgSyncRepo = new ApiKeysRepo(fakePgSyncDb)
  const pgSyncRes = pgSyncRepo.recordUsage(rec.id, {
    cost: 1.5,
    nowMs: t0 + 5 * 3600_000 + 500,
  })
  assert.equal(syncPgCalls.length, 1, 'PgSyncDb sync recordUsage must execute 1 atomic RETURNING * query')
  assert.ok(!syncPgCalls[0].sql.includes('julianday'), 'PgSyncDb must never emit SQLite julianday()')
  assert.match(syncPgCalls[0].sql, /UPDATE api_keys SET[\s\S]*CASE[\s\S]*\$8::text[\s\S]*RETURNING \*/)
  const { isRoutineApiKeyUsageUpdate } = await import('../../src/lib/db/pg/pg-sync-db.mjs')
  assert.equal(mutatedSqls.length, 1)
  assert.equal(
    isRoutineApiKeyUsageUpdate(mutatedSqls[0]),
    true,
    'PG_RECORD_USAGE_SQL must stay classified as api_keys:usage to avoid L1 eviction storms',
  )
  assert.equal(pgSyncRes.usage_5h, 3.5)

  // 3) PG `recordUsageAsync` issues a single atomic UPDATE ... CASE ... RETURNING * (zero prior SELECT!)
  const pgQueries = []
  const pgRepo = new ApiKeysRepo(sqlite, {
    pgPool: {
      async query(sql, params) {
        pgQueries.push({ sql, params })
        return { rows: [{ ...r3, id: rec.id, usage_5h: 2.5 }] }
      },
    },
  })
  const pgRes = await pgRepo.recordUsageAsync(rec.id, {
    tokens_in: 10,
    tokens_out: 5,
    cost: 0.5,
    nowMs: t0 + 5 * 3600_000 + 1000,
  })
  assert.equal(pgQueries.length, 1, 'must execute single atomic UPDATE without prior SELECT')
  assert.match(pgQueries[0].sql, /UPDATE api_keys SET[\s\S]*CASE[\s\S]*RETURNING \*/)
  assert.equal(pgRes.usage_5h, 2.5)
  sqlite.close()
})

test('cap-hit sync flush uses targeted markQuotaExhausted without clobbering concurrent DB edits', async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-keys-caphit-'))
  const testDb = await openTestDatabase({ dataDir: dir, prefix: 'api_keys_caphit' })
  const store = new ApiKeyStore({ dataDir: dir, db: testDb.db, writeBehindUsage: true })
  t.after(async () => {
    store.stopUsageFlusher()
    await testDb.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })

  const created = store.create({
    name: 'cap-hit-key',
    max_concurrency: 4,
    rpm: 60,
    quota: 10,
  })
  assert.equal(store.authenticate(created.key).ok, true)

  // Simulate a concurrent admin/worker DB update that has not yet refreshed store._keySnapshots
  testDb.db
    .prepare(
      "UPDATE api_keys SET name = 'concurrent-admin-edit', max_concurrency = 9, rpm = 180, quota_used = 3 WHERE id = ?",
    )
    .run(created.id)

  // Hit the $10 USD quota cap in write-behind mode -> triggers _applyDeltaSyncImmediate + markQuotaExhausted
  const afterHit = store.recordUsage(created.id, { input_tokens: 500, output_tokens: 200, cost: 10 })
  assert.equal(afterHit.status, 'quota_exhausted')

  const dbRow = store.repo.getById(created.id)
  assert.equal(dbRow.status, 'quota_exhausted')
  assert.equal(dbRow.name, 'concurrent-admin-edit', 'must not overwrite concurrent name edit via full-row repo.update')
  assert.equal(dbRow.max_concurrency, 9, 'must not overwrite concurrent max_concurrency edit via full-row repo.update')
  assert.equal(dbRow.rpm, 180, 'must not overwrite concurrent rpm edit via full-row repo.update')
  assert.equal(dbRow.quota_used, 13, 'must atomically add $10 onto concurrent $3 DB quota_used')

  // Verify PgSyncDb classifies PG_MARK_QUOTA_EXHAUSTED_SQL as a full api_keys status mutation (not routine usage)
  const mutatedSqls = []
  const fakePgDb = {
    engine: 'postgres',
    _recordMutation(sql) {
      mutatedSqls.push(sql)
    },
    prepare(sql) {
      return {
        get() {
          return { ...dbRow, status: 'quota_exhausted' }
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
  const pgRepo = new ApiKeysRepo(fakePgDb)
  const marked = pgRepo.markQuotaExhausted(created.id, { nowMs: Date.now() })
  assert.equal(marked.status, 'quota_exhausted')
  assert.equal(mutatedSqls.length, 1)
  const { isRoutineApiKeyUsageUpdate } = await import('../../src/lib/db/pg/pg-sync-db.mjs')
  assert.equal(
    isRoutineApiKeyUsageUpdate(mutatedSqls[0]),
    false,
    'markQuotaExhausted changes status and must trigger full api_keys mutation notification',
  )
})

test('write-behind and batch flush evict cache.apiKeys on USD, request-count, and spend-window cap hits', async (t) => {
  const { getCacheRuntime } = await import('../../src/lib/cache/index.mjs')
  const cache = getCacheRuntime()
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-keys-capinv-'))
  const testDb = await openTestDatabase({ dataDir: dir, prefix: 'api_keys_capinv' })
  const store = new ApiKeyStore({ dataDir: dir, db: testDb.db, writeBehindUsage: true })
  t.after(async () => {
    store.stopUsageFlusher()
    await testDb.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })

  const invalidations = []
  const origInvalidateHash = cache.apiKeys.invalidateHash.bind(cache.apiKeys)
  cache.apiKeys.invalidateHash = async (ck, reason) => {
    invalidations.push({ ck, reason })
    return origInvalidateHash(ck, reason)
  }
  t.after(() => {
    cache.apiKeys.invalidateHash = origInvalidateHash
  })

  const siblingStore = new ApiKeyStore({ dataDir: dir, db: testDb.db, writeBehindUsage: false })

  // 0) USD cap hit (`usdHit`) evicts L1 immediately with quota_exhausted (no putSync race) and blocks sibling canAccept()
  const usdKey = store.create({ name: 'usd-cap', quota: 4 })
  const usdRow = store.repo.getById(usdKey.id)
  const usdCk = store._cacheKey(usdRow.key_hash)
  assert.equal(store.authenticate(usdKey.key).ok, true)
  assert.equal(cache.apiKeys.getSync(usdCk).hit, true)

  store.recordUsage(usdKey.id, { cost: 4 })
  await new Promise((r) => setImmediate(r))
  assert.equal(cache.apiKeys.getSync(usdCk).hit, false, 'usdHit must evict L1 without racing synchronous putSync')
  assert.ok(
    invalidations.some((e) => e.ck === usdCk && e.reason === 'quota_exhausted'),
    'usdHit must broadcast quota_exhausted invalidation',
  )
  const usdSiblingAuth = siblingStore.authenticate(usdKey.key)
  assert.equal(usdSiblingAuth.ok, true)
  const usdGate = siblingStore.canAccept(usdSiblingAuth.record)
  assert.equal(usdGate.ok, false)
  assert.equal(usdGate.code, 'api_key_quota_exhausted')
  assert.equal(usdGate.limit_type, 'usd_quota')
  assert.equal(usdGate.status, 402)

  // 1) Request-count cap hit (`reqHit`) evicts L1 immediately without putSync race and blocks sibling canAccept()
  const reqKey = store.create({ name: 'req-cap', quota_requests: 2 })
  const reqRow = store.repo.getById(reqKey.id)
  const reqCk = store._cacheKey(reqRow.key_hash)
  assert.equal(store.authenticate(reqKey.key).ok, true)
  assert.equal(cache.apiKeys.getSync(reqCk).hit, true)

  store.recordUsage(reqKey.id, { cost: 0.01 })
  assert.equal(cache.apiKeys.getSync(reqCk).hit, true, 'below cap stays hot in L1')

  store.recordUsage(reqKey.id, { cost: 0.01 })
  await store.flushPendingUsage()
  await new Promise((r) => setImmediate(r))
  assert.equal(cache.apiKeys.getSync(reqCk).hit, false, 'reqHit must evict L1 instead of leaving putSync entry')
  assert.ok(
    invalidations.some((e) => e.ck === reqCk && e.reason === 'requests_quota_hit'),
    'reqHit must broadcast requests_quota_hit invalidation',
  )
  const reqSiblingAuth = siblingStore.authenticate(reqKey.key)
  assert.equal(reqSiblingAuth.ok, true)
  const reqGate = siblingStore.canAccept(reqSiblingAuth.record)
  assert.equal(reqGate.ok, false)
  assert.equal(reqGate.code, 'api_key_quota_exhausted')
  assert.equal(reqGate.limit_type, 'requests_quota')
  assert.equal(reqGate.status, 429)

  // 2) Spend-window cap hit (`winHit`) evicts L1 immediately with rate_window_hit and blocks sibling canAccept()
  const winKey = store.create({ name: 'win-cap', rate_limit_5h: 5 })
  const winRow = store.repo.getById(winKey.id)
  const winCk = store._cacheKey(winRow.key_hash)
  assert.equal(store.authenticate(winKey.key).ok, true)
  assert.equal(cache.apiKeys.getSync(winCk).hit, true)

  store.recordUsage(winKey.id, { cost: 5 })
  await new Promise((r) => setImmediate(r))
  assert.equal(cache.apiKeys.getSync(winCk).hit, false, 'winHit must evict L1 without putSync race')
  assert.ok(
    invalidations.some((e) => e.ck === winCk && e.reason === 'rate_window_hit'),
    'winHit must broadcast rate_window_hit invalidation',
  )
  const winSiblingAuth = siblingStore.authenticate(winKey.key)
  assert.equal(winSiblingAuth.ok, true)
  const winGate = siblingStore.canAccept(winSiblingAuth.record)
  assert.equal(winGate.ok, false)
  assert.equal(winGate.code, 'api_key_rate_limit')
  assert.equal(winGate.limit_type, 'spend_5h')
  assert.equal(winGate.status, 402)
  // 3) Batch flushPendingUsage reaching cap via concurrent DB spend evicts L1 instead of putSync
  const flushKey = store.create({ name: 'flush-cap', rate_limit_5h: 10 })
  const flushRow = store.repo.getById(flushKey.id)
  const flushCk = store._cacheKey(flushRow.key_hash)
  assert.equal(store.authenticate(flushKey.key).ok, true)
  store.recordUsage(flushKey.id, { cost: 4 })
  assert.equal(cache.apiKeys.getSync(flushCk).hit, true)

  // Another instance recorded $6 in DB; when our $4 dirty delta flushes, merged usage_5h reaches 10 >= 10
  const nowIso = new Date().toISOString()
  testDb.db.prepare('UPDATE api_keys SET usage_5h = 6, window_5h_start = ? WHERE id = ?').run(nowIso, flushKey.id)
  store._pendingUsage.delete(flushKey.id)
  await store.flushPendingUsage()
  assert.equal(cache.apiKeys.getSync(flushCk).hit, false, 'flushPendingUsage at cap must invalidate instead of putSync')
  assert.ok(
    invalidations.some((e) => e.ck === flushCk && e.reason === 'quota_cap_flushed'),
    'flushPendingUsage reaching cap must emit quota_cap_flushed invalidation',
  )
})

test('custom pool binding with group_type=anthropic does not fail VM guard and invalidates poolAccess/hash cache', async (t) => {
  const store = await tmpStore(t)
  const poolsRepo = new SchedulerPoolsRepo(store.db)
  const customPool = poolsRepo.insert({
    id: 'custom_legacy_pool',
    name: 'Custom Legacy Pool',
    provider_scope: 'anthropic',
    system_prompt_mode: 'zero_inject',
    allowed_models: ['@anthropic:legacy'],
  })
  poolsRepo.setMembers(customPool.id, [{ node_type: 'claude_vm', node_id: 'vm-a', enabled: true }])

  const created = store.create({
    name: 'legacy-scope-custom-pool',
    group_type: 'anthropic',
    allowed_vms: [],
    has_pool_binding: true,
  })
  assert.equal(created.group_type, 'anthropic')

  poolsRepo.setKeyBindings(created.id, [customPool.id], {
    defaultPoolId: customPool.id,
    bindingMode: 'legacy_scope',
  })
  store.reload()

  const auth = store.authenticate(created.key)
  assert.equal(auth.ok, true)

  const updated = store.update(created.id, {
    group_type: 'anthropic',
    allowed_vms: [],
    has_pool_binding: true,
  })
  assert.equal(updated.group_type, 'anthropic')
  await getCacheRuntime().entity.invalidatePoolAccess(created.id)
})

test('embedded all: Node does not claim Rust billing deltas, including on shutdown', async (t) => {
  const base = await tmpStore(t)
  const policy = resolveEmbeddedControlPlanePolicy({ KIN_GATEWAY_EMBEDDED: '1', KIN_RUST_DATAPLANE_MODE: 'all' })
  const store = new ApiKeyStore({ db: base.db, rustOwnsUsageQueue: policy.rustOwnsUsageQueue })
  const rec = store.create({ name: 'usage-owner', quota: 3 })
  const billing = getCacheRuntime().billing
  const claim = t.mock.method(billing, 'claimDirtyKeyUsage', async () => ({
    entries: [],
    redisClaims: [],
    localEntries: [],
  }))
  const enqueue = t.mock.method(billing, 'accumulateKeyUsage', async () => true)
  store.startUsageFlusher()
  assert.equal(store._usageTimer, null)
  store.recordUsage(rec, { input_tokens: 31, output_tokens: 7 }, { officialCost: 1.25 })
  await store.flushPendingUsage()
  await store.close()
  assert.equal(claim.mock.callCount(), 0)
  assert.equal(enqueue.mock.callCount(), 0)
  const persisted = base.repo.getById(rec.id)
  assert.equal(persisted.requests, 1)
  assert.equal(persisted.quota_used, 1.25)
})

test('usage queue ownership follows embedded full-platform policy only', () => {
  const env = { KIN_GATEWAY_EMBEDDED: '1', KIN_RUST_DATAPLANE_MODE: 'all' }
  assert.equal(resolveEmbeddedControlPlanePolicy(env).rustOwnsUsageQueue, true)
  for (const override of [
    { KIN_GATEWAY_EMBEDDED: '0' },
    { KIN_RUST_DATAPLANE_MODE: 'shadow' },
    { KIN_RUST_DATAPLANE_PLATFORMS: 'codex,gemini' },
  ]) {
    assert.equal(resolveEmbeddedControlPlanePolicy({ ...env, ...override }).rustOwnsUsageQueue, false)
  }
})

test('PATCH updateAsync and rotateAsync use partial column UPDATEs and never clobber billing columns', async () => {
  const usageCols = [
    'quota_used',
    'requests',
    'quota_requests_used',
    'tokens_in',
    'tokens_out',
    'cache_read_tokens',
    'cache_creation_tokens',
    'usage_5h',
    'usage_1d',
    'usage_7d',
    'window_5h_start',
    'window_1d_start',
    'window_7d_start',
    'last_used_at',
  ]
  const storedRow = {
    id: 'key-partial-1',
    name: 'before',
    key: 'hmac:oldhash',
    key_hash: 'oldhash',
    key_prefix: 'sk-vm-old0',
    key_suffix: 'old1',
    key_secret: 'enc:old',
    status: 'active',
    max_concurrency: 2,
    quota_requests: 100,
    quota_requests_used: 42,
    rpm: 60,
    quota: 50,
    quota_used: 12.34,
    requests: 99,
    tokens_in: 1000,
    tokens_out: 2000,
    cache_read_tokens: 3000,
    cache_creation_tokens: 4000,
    usage_5h: 3.5,
    usage_1d: 7.5,
    usage_7d: 12.34,
    window_5h_start: '2026-12-17T10:00:00.000Z',
    window_1d_start: '2026-12-17T00:00:00.000Z',
    window_7d_start: '2026-12-11T00:00:00.000Z',
    last_used_at: '2026-12-17T14:55:00.000Z',
    category: 'oauth',
    group_type: 'all',
    permission_tier: 'platform',
    device_id_trust: 'trusted',
    allowed_vms: '[]',
    allowed_models: '[]',
    allowed_endpoints: '[]',
    allowed_gemini_envs: '[]',
    created_at: '2026-12-01T00:00:00.000Z',
    updated_at: '2026-12-17T14:55:00.000Z',
  }
  const executed = []
  const mockPool = {
    async query(sql, params = []) {
      const text = String(sql)
      executed.push({ sql: text, params })
      if (/SELECT \* FROM api_keys WHERE id = \$1/i.test(text)) {
        return { rows: [{ ...storedRow }] }
      }
      if (/SELECT \* FROM api_keys WHERE key_hash = \$1/i.test(text)) {
        return { rows: [] }
      }
      if (/^UPDATE api_keys SET /i.test(text.trim())) {
        return { rows: [{ ...storedRow, quota_used: 15.5, requests: 105 }] }
      }
      return { rows: [] }
    },
  }
  const stubDb = {
    engine: 'postgres',
    prepare: () => ({ all: () => [], get: () => null, run: () => ({ changes: 0 }) }),
  }
  const repo = new ApiKeysRepo(stubDb, { pgPool: mockPool })
  const store = Object.create(ApiKeyStore.prototype)
  store.repo = repo
  store._pendingUsage = new Map()
  store._keySnapshots = new Map()
  store._hash = (k) => `hash_${k.slice(-8)}`
  store._invalidateHash = () => {}
  store._overlayDbRecord = (r) => r

  const hasSetCol = (sql, col) => new RegExp(`\\b${col}\\s*=`).test(sql)

  // 1. Metadata PATCH (rename + rpm): must NOT include any of the 14 billing accumulator columns.
  executed.length = 0
  const patched = await store.updateAsync('key-partial-1', { name: 'renamed', rpm: 120 })
  const patchUpdate = executed.find((q) => /^UPDATE api_keys SET /i.test(q.sql.trim()))
  assert.ok(patchUpdate, 'PATCH must issue UPDATE api_keys')
  for (const col of usageCols) {
    assert.ok(!hasSetCol(patchUpdate.sql, col), `PATCH UPDATE must not overwrite ${col}: ${patchUpdate.sql}`)
  }
  assert.equal(patched.quota_used, 15.5, 'RETURNING * preserves concurrent DB usage increments')
  assert.equal(patched.requests, 105)

  // 2. Rotate: must update ONLY the 6 key material columns, zero billing columns.
  executed.length = 0
  const rotated = await store.rotateAsync('key-partial-1')
  const rotUpdate = executed.find((q) => /^UPDATE api_keys SET /i.test(q.sql.trim()))
  assert.ok(rotUpdate, 'rotate must issue UPDATE api_keys')
  for (const col of usageCols) {
    assert.ok(!hasSetCol(rotUpdate.sql, col), `rotate UPDATE must not overwrite ${col}: ${rotUpdate.sql}`)
  }
  assert.match(
    rotUpdate.sql,
    /key = \$1, key_hash = \$2, key_prefix = \$3, key_suffix = \$4, key_secret = \$5, updated_at = \$6/,
  )
  assert.equal(rotated.quota_used, 15.5)

  // 3. Explicit reset_quota: must zero quota_used & quota_requests_used without touching other 12 usage columns.
  executed.length = 0
  await store.updateAsync('key-partial-1', { reset_quota: true })
  const resetUpdate = executed.find((q) => /^UPDATE api_keys SET /i.test(q.sql.trim()))
  assert.ok(resetUpdate, 'reset_quota must issue UPDATE api_keys')
  assert.ok(hasSetCol(resetUpdate.sql, 'quota_used'), 'reset_quota must explicitly update quota_used')
  assert.ok(hasSetCol(resetUpdate.sql, 'quota_requests_used'), 'reset_quota must explicitly update quota_requests_used')
  for (const col of usageCols) {
    if (col === 'quota_used' || col === 'quota_requests_used') continue
    assert.ok(!hasSetCol(resetUpdate.sql, col), `reset_quota must not overwrite ${col}: ${resetUpdate.sql}`)
  }
})
