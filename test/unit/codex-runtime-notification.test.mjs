import test from 'node:test'
import assert from 'node:assert/strict'
import { setImmediate as nextTurn } from 'node:timers/promises'
import { CodexRuntimeStore } from '../../src/lib/pool/codex-runtime-store.mjs'

for (const critical of [false, true]) {
  test(`Codex runtime retries failed PG writes without new updates (critical=${critical})`, async (t) => {
    t.mock.timers.enable({ apis: ['setTimeout'] })
    let calls = 0
    let saved = null
    const broadcasts = []
    const store = new CodexRuntimeStore({
      pgPool: {
        async query(_sql, params) {
          calls++
          if (calls <= 2) throw new Error('temporary PG outage')
          saved = params
          return { rows: [] }
        },
      },
      cacheRuntime: { scheduler: { bumpRevision: (event) => broadcasts.push(event) } },
      flushIntervalMs: 50,
    })
    t.after(() => store.stop())
    store.put('retry-vm', { used_5h_pct: 95 }, { critical })
    if (!critical) t.mock.timers.tick(50)
    await nextTurn()
    assert.equal(calls, 1)
    assert.equal(store.stats().dirty_count, 1)
    t.mock.timers.tick(49)
    await nextTurn()
    assert.equal(calls, 1, 'failed writes must not spin in a tight retry loop')
    t.mock.timers.tick(1)
    await nextTurn()
    assert.equal(calls, 2, 'retry must run without a new put()')
    assert.equal(broadcasts.length, 0, 'failed writes must not broadcast unreadable state')
    assert.equal(store.stats().dirty_count, 1)
    t.mock.timers.tick(50)
    await nextTurn()
    assert.equal(calls, 3)
    assert.deepEqual(saved[0], ['retry-vm'])
    assert.deepEqual(saved[10], [95])
    assert.equal(broadcasts.length, critical ? 1 : 0, 'successful retries preserve critical notifications')
    assert.equal(store.stats().dirty_count, 0)
    t.mock.timers.tick(500)
    await nextTurn()
    assert.equal(calls, 3, 'successful retry must leave no recurring writes')
  })
}

test('Codex runtime broadcasts critical updates only after their PG batch commits', async (t) => {
  const writes = []
  const broadcasts = []
  const store = new CodexRuntimeStore({
    pgPool: {
      query(_sql, params) {
        return new Promise((resolve) => writes.push({ params, resolve }))
      },
    },
    cacheRuntime: { scheduler: { bumpRevision: (event) => broadcasts.push(event) } },
  })
  t.after(() => store.stop())
  store.put('park-vm', { used_5h_pct: 98 }, { critical: true })
  const flushing = store.flush()
  assert.equal(writes.length, 1)
  assert.equal(broadcasts.length, 0, 'a peer must not be notified before the row is readable')
  store.put('park-vm', { used_5h_pct: 99 }, { critical: true })
  writes[0].resolve({ rows: [] })
  await nextTurn()
  assert.equal(broadcasts.length, 1)
  assert.equal(writes.length, 2)
  assert.deepEqual(writes[1].params[10], [99])
  writes[1].resolve({ rows: [] })
  await flushing
  assert.equal(broadcasts.length, 2, 'a critical update during a write needs its own post-commit notification')
  assert.ok(broadcasts.every((event) => event.payload.vm_id === 'park-vm'))
})
