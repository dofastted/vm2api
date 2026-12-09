import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { PoolScheduler } from '../../src/lib/pool/pool-scheduler.mjs'

const HEALTHY = { ok: true, status: 200, healthy: true, ready: true }
const NO_ANSWER = { ok: false, status: 0, error: 'timeout', code: 'ETIMEDOUT' }

function fixture(t, { ttl = 5000 } = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'health-grace-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const telemetry = []
  const answers = []
  const pool = new PoolScheduler({
    projectRoot: root,
    config: { worker_health_ttl_ms: ttl },
    schedulerRuntime: { enqueueTelemetry: (items) => telemetry.push(...items) },
    workerHealth: async () => {
      const next = answers.shift()
      return typeof next === 'function' ? next() : next
    },
  })
  const exec = { vmId: 'vm-01', accountId: 'acct-01', vm: { id: 'vm-01' } }
  const probe = async (answer) => {
    answers.push(answer)
    pool.healthCache.get(exec.vmId) && (pool.healthCache.get(exec.vmId).at -= ttl) // force a fresh probe
    return pool.getWorkerHealth(exec)
  }
  const lastReason = () => telemetry.at(-1)?.unschedulable_reason ?? null
  return { pool, exec, telemetry, probe, lastReason }
}

test('one no-answer probe after a healthy reading keeps the slot schedulable', async (t) => {
  const { pool, exec, telemetry, probe, lastReason } = fixture(t)
  assert.equal((await probe(HEALTHY)).ok, true)
  const before = telemetry.length
  assert.equal((await probe(NO_ANSWER)).ok, true)
  assert.equal(telemetry.length, before, 'a held miss pushes no telemetry')
  assert.equal(pool.healthCache.get(exec.vmId).value.ok, true)
  assert.equal(pool.workerUnreachable.has(exec.vmId), false)
  assert.equal(lastReason(), null)
})

test('two consecutive no-answer probes mark the slot worker_unhealthy', async (t) => {
  const { pool, exec, probe, lastReason } = fixture(t)
  await probe(HEALTHY)
  await probe(NO_ANSWER)
  assert.equal((await probe(NO_ANSWER)).ok, false)
  assert.equal(lastReason(), 'worker_unhealthy')
  assert.equal(pool.healthCache.get(exec.vmId).value.ok, false)
})

test('an answer in between resets the miss count', async (t) => {
  const { probe, lastReason } = fixture(t)
  await probe(HEALTHY)
  await probe(NO_ANSWER)
  await probe(HEALTHY)
  assert.equal((await probe(NO_ANSWER)).ok, true)
  assert.equal(lastReason(), null)
})

test('a worker that answers unhealthy is marked at once', async (t) => {
  const { probe, lastReason } = fixture(t)
  await probe(HEALTHY)
  const res = await probe({ ok: false, status: 503, healthy: false, license_valid: false })
  assert.equal(res.ok, false)
  assert.equal(lastReason(), 'worker_unhealthy')
})

test('a slot never seen healthy is marked on its first no-answer probe', async (t) => {
  const { probe, lastReason } = fixture(t)
  assert.equal((await probe(NO_ANSWER)).ok, false)
  assert.equal(lastReason(), 'worker_unhealthy')
})

test('a timeout that fired late (event loop stall) does not count as a miss', async (t) => {
  const { probe, lastReason } = fixture(t)
  await probe(HEALTHY)
  const realNow = Date.now
  t.after(() => {
    Date.now = realNow
  })
  // Each stalled probe "returns" 4.5s after it started: the 3s timeout could not fire on time.
  const stalled = () => {
    const start = realNow()
    Date.now = () => start + 4500
    return { ...NO_ANSWER }
  }
  for (let i = 0; i < 3; i++) {
    Date.now = realNow
    assert.equal((await probe(stalled)).ok, true, `stalled probe ${i + 1} is held`)
  }
  Date.now = realNow
  assert.equal(lastReason(), null)
})

test('nothing is held once the last healthy reading is older than the gate window', async (t) => {
  const { pool, exec, probe, lastReason } = fixture(t, { ttl: 5000 })
  await probe(HEALTHY)
  pool.healthCache.get(exec.vmId).at -= 6 * 5000
  assert.equal((await probe(NO_ANSWER)).ok, false)
  assert.equal(lastReason(), 'worker_unhealthy')
})
