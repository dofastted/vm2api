import test from 'node:test'
import assert from 'node:assert/strict'
import { ANTHROPIC_AUTO_MAX_AGE_MS, ProxyPool } from '../../src/lib/vm/proxy-pool.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'

// The proxy page's Anthropic column showed "—" on every row after a restart because
// answers live in memory only and were refreshed by hand. The scheduler now re-checks
// rows whose answer is missing or stale, one at a time.

async function makePool(t) {
  const testDb = await openTestDatabase({ prefix: 'proxy_anth', global: true })
  const pool = new ProxyPool({ db: testDb.db })
  pool.updateConfig({ enabled: false })
  t.after(async () => {
    pool.stopScheduler()
    await testDb.close()
  })
  return pool
}

function stubProbe(pool, calls, at) {
  pool._probeAnthropicOnce = async (p) => {
    calls.push(p.id)
    const answer = { ok: true, latency_ms: 420, mode: 'proxy', checked_at: new Date(at()).toISOString() }
    pool._anthropicResults.set(p.id, { ...answer, endpoint: pool._anthropicEndpointKey(p) })
    return answer
  }
}

test('stale sweep checks enabled rows without a fresh answer, once, and skips disabled rows', async (t) => {
  const pool = await makePool(t)
  const {
    items: [a, b, off],
  } = pool.importLines(
    ['socks5h://127.0.0.1:10901', 'socks5h://127.0.0.1:10902', 'socks5h://127.0.0.1:10903'].join('\n'),
  )
  pool.state.proxies.find((p) => p.id === off.id).enabled = false
  let clock = Date.parse('2026-12-09T13:00:00Z')
  const calls = []
  stubProbe(pool, calls, () => clock)

  const first = await pool.probeAnthropicStale({ now: () => clock })
  assert.deepEqual(first, { ok: true, probed: 2 })
  assert.deepEqual(calls.sort(), [a.id, b.id].sort())
  assert.equal(pool.publicProxy(pool.state.proxies.find((p) => p.id === a.id)).anthropic.latency_ms, 420)

  calls.length = 0
  clock += ANTHROPIC_AUTO_MAX_AGE_MS - 1
  assert.deepEqual(await pool.probeAnthropicStale({ now: () => clock }), { ok: true, probed: 0 })
  assert.deepEqual(calls, [])

  clock += 2
  assert.deepEqual(await pool.probeAnthropicStale({ now: () => clock }), { ok: true, probed: 2 })
})

test('stale sweep does not overlap itself', async (t) => {
  const pool = await makePool(t)
  pool.importLines('socks5h://127.0.0.1:10911')
  let release
  pool._probeAnthropicOnce = () => new Promise((resolve) => (release = resolve))
  const running = pool.probeAnthropicStale()
  assert.deepEqual(await pool.probeAnthropicStale(), { ok: false, error: 'probe_in_progress' })
  await new Promise((resolve) => setImmediate(resolve))
  release(null)
  assert.deepEqual(await running, { ok: true, probed: 1 })
})
