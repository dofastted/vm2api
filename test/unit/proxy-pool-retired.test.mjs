import test from 'node:test'
import assert from 'node:assert/strict'
import { ProxyPool, proxyRetiredFor } from '../../src/lib/vm/proxy-pool.mjs'
import { getTestPgUrl, openTestDatabase } from '../lib/pg-test-db.mjs'

async function makePool(t) {
  if (!getTestPgUrl()) {
    t.skip('VM2API_TEST_PG_URL not set')
    return null
  }
  const testDb = await openTestDatabase({ prefix: 'proxy_retired', global: true })
  const pool = new ProxyPool({ db: testDb.db, pgPool: testDb.pgPool })
  pool.stopScheduler()
  t.after(async () => {
    pool.stopScheduler()
    await testDb.close()
  })
  return { pool, testDb }
}

test('a retired exit is never auto-allocated, survives reload, and is listed with its account', async (t) => {
  const made = await makePool(t)
  if (!made) return
  const { pool, testDb } = made
  const [a, b] = pool.importLines('10.9.0.1:1080\n10.9.0.2:1080').items.map((p) => p.id)
  const marked = pool.markRetired(a, { provider: 'anthropic', email: 'x@y.z', slot_id: 'cf-old' })
  assert.equal(marked.ok, true)
  assert.equal(marked.proxy.retired_for[0].email, 'x@y.z')
  assert.equal((await pool.flushConfirmed()).ok, true)
  const reloaded = new ProxyPool({ db: testDb.db, pgPool: testDb.pgPool })
  reloaded.stopScheduler()
  await reloaded.loadAsync()
  assert.equal(proxyRetiredFor(reloaded.getById(a))?.[0].slot_id, 'cf-old', 'retired_for persists through PG')
  assert.equal(proxyRetiredFor(reloaded.getById(b)), null)
  const got = pool.allocateForVm('cf-new')
  assert.equal(got?.id, b, 'the only free non-retired exit')
  for (let i = 0; i < 10; i++) assert.notEqual(pool.allocateForVm(`cf-more-${i}`)?.id, a)
  // Explicit binds (a caller choosing the proxy id) are not blocked by the reservation.
  assert.equal(pool.bind(a, 'cf-same-account').ok, true)
})

test('a retired exit that went down is still probed and recovered, so the same account can be bound back', async (t) => {
  const made = await makePool(t)
  if (!made) return
  const { pool } = made
  const [a] = pool.importLines('10.9.0.3:1080').items.map((p) => p.id)
  pool.markRetired(a, { provider: 'anthropic', email: 'x@y.z', slot_id: 'cf-old' })
  const row = pool.state.proxies.find((p) => p.id === a)
  row.enabled = false
  row.status = 'dead'
  row.last_error = 'proxy_probe_failed'
  let probed = 0
  pool.probeOne = async () => {
    probed += 1
    return { ok: true, latency_ms: 5 }
  }
  assert.equal(pool.bind(a, 'cf-back').error, 'proxy_disabled', 'down: the returning account cannot use it yet')
  await pool.probeAll()
  assert.equal(probed, 1)
  assert.equal(pool.state.proxies.find((p) => p.id === a).enabled, true)
  assert.equal(pool.bind(a, 'cf-back').ok, true, 'recovered: the same account is bound back')
  assert.notEqual(pool.allocateForVm('cf-other')?.id, a, 'still never auto-allocated')
})

test('one entry per account; a slot that never logged in reserves nothing', async (t) => {
  const made = await makePool(t)
  if (!made) return
  const { pool } = made
  const [a, b] = pool.importLines('10.9.0.4:1080\n10.9.0.5:1080').items.map((p) => p.id)
  pool.markRetired(a, { provider: 'anthropic', email: 'One@x.z', slot_id: 'cf-1' })
  pool.markRetired(a, { provider: 'anthropic', email: 'two@x.z', slot_id: 'cf-2' })
  pool.markRetired(a, { provider: 'anthropic', email: 'one@x.z', slot_id: 'cf-3' })
  assert.deepEqual(
    proxyRetiredFor(pool.getById(a)).map((e) => e.slot_id),
    ['cf-2', 'cf-3'],
    'the same account is recorded once (latest slot), another account is added',
  )
  // Rolled back before login (no email, no account uuid): the exit stays allocatable.
  assert.equal(
    pool.markRetired(b, { provider: 'anthropic', email: null, slot_id: 'cf-rollback' }).skipped,
    'no_account',
  )
  assert.equal(proxyRetiredFor(pool.getById(b)), null)
  assert.equal(pool.allocateForVm('cf-repush')?.id, b, 'a re-push after rollback gets the same exit back')
})

test('a shared exit still serving other slots recovers normally after one slot retires', async (t) => {
  const made = await makePool(t)
  if (!made) return
  const { pool } = made
  const [a] = pool.importLines('10.9.0.6:1080').items.map((p) => p.id)
  assert.equal(pool.bind(a, 'cf-stays').ok, true)
  assert.equal(pool.bind(a, 'cf-goes').ok, true)
  pool.unbindVm('cf-goes')
  pool.markRetired(a, { provider: 'anthropic', email: 'gone@x.z', slot_id: 'cf-goes' })
  const row = pool.state.proxies.find((p) => p.id === a)
  row.enabled = false
  row.status = 'dead'
  row.last_error = 'proxy_probe_failed'
  pool._applyProbeResultInner(row, { ok: true, latency_ms: 5 }, { cascade: false })
  assert.equal(row.enabled, true, 'cf-stays gets its exit back')
})
