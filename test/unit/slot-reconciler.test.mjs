import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  CONFIRM_SPAN_MS,
  createSlotReconciler,
  FIX_PER_CLASS_PER_SCAN,
  fixableItem,
  trackSightings,
} from '../../src/lib/vm/slot-reconciler.mjs'
import { createKernelWatchdog } from '../../src/lib/transport/kernel-watchdog.mjs'

const MIN = 60_000

test('an orphan is confirmed only after two scans in a row at least 10 minutes apart', () => {
  const report = () => ({ coverage: { D1: 'ok' }, items: [{ check: 'D1', id: 'cf-gone', table: 'account_runtime' }] })
  let r = report()
  let { state, fresh } = trackSightings(r, {}, 0)
  assert.equal(fresh.length, 1)
  assert.deepEqual([r.items[0].seen_count, r.items[0].confirmed], [1, false])

  r = report()
  ;({ state, fresh } = trackSightings(r, state, 5 * MIN))
  assert.equal(fresh.length, 0, 'already known')
  assert.deepEqual([r.items[0].seen_count, r.items[0].confirmed], [2, false], 'two scans but only 5 minutes')

  r = report()
  ;({ state } = trackSightings(r, state, 11 * MIN))
  assert.deepEqual([r.items[0].seen_count, r.items[0].confirmed], [3, true])

  // Gone for one scan: the count starts again.
  ;({ state } = trackSightings({ coverage: { D1: 'ok' }, items: [] }, state, 16 * MIN))
  r = report()
  ;({ state, fresh } = trackSightings(r, state, 30 * MIN))
  assert.deepEqual([r.items[0].seen_count, r.items[0].confirmed, fresh.length], [1, false, 1])
})

test('a check the scan could not run keeps its entries without counting them', () => {
  const item = { check: 'D1', id: 'cf-gone', table: 'account_runtime' }
  let { state } = trackSightings({ coverage: { D1: 'ok' }, items: [{ ...item }] }, {}, 0)
  ;({ state } = trackSightings({ coverage: { D1: 'skipped: no db' }, items: [] }, state, 6 * MIN))
  const r = { coverage: { D1: 'ok' }, items: [{ ...item }] }
  trackSightings(r, state, 12 * MIN)
  assert.deepEqual([r.items[0].seen_count, r.items[0].confirmed], [2, true])
})

test('fixable: D1 only for the rows removeVmFromDb deletes, slot node types, and no vms row', () => {
  assert.equal(fixableItem({ check: 'D1', id: 'cf-a', table: 'account_runtime' }), true)
  assert.equal(fixableItem({ check: 'D1', id: 'cf-a', table: 'accounts' }), false)
  assert.equal(fixableItem({ check: 'D1', id: 'cf-a', table: 'slot_identities(active)' }), false)
  assert.equal(fixableItem({ check: 'D1', id: 'gemini-x', table: 'scheduler_node_penalties' }), false)
  assert.equal(fixableItem({ check: 'D1', id: 'x', table: 'scheduler_node_penalties', node_type: 'gemini_env' }), false)
  assert.equal(
    fixableItem({ check: 'D1', id: 'cf-a', table: 'account_runtime' }, { dbRowIds: new Set(['cf-a']) }),
    false,
  )
  assert.equal(fixableItem({ check: 'A1', id: 'px-1', missing_vm_ids: ['cf-a'] }), true)
  assert.equal(fixableItem({ check: 'A3', id: 'px-1' }), false)
  assert.equal(fixableItem({ check: 'B1', id: 'cf-a' }), false)
})

function harness({ items, vms = 50, autofix = {}, live = [], leader = true, tracked = [], extra = {} } = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'reconcile-'))
  let clock = 0
  let saved = null
  const calls = { unbind: [], rows: [], forget: [], sync: [], events: [], runs: 0 }
  const liveSet = new Set(live)
  const settings = { reconcile: { autofix } }
  const runner = {
    lastError: null,
    running: false,
    async start() {
      calls.runs++
      saved = {
        totals: { vms: typeof vms === 'function' ? vms() : vms },
        coverage: {},
        items: items().map((i) => ({ ...i })),
      }
    },
    readLast: () => saved,
    save: (r) => {
      saved = r
    },
  }
  const reconciler = createSlotReconciler({
    runner,
    stateFile: path.join(dir, 'state.json'),
    isLeader: () => leader,
    getSettings: () => settings,
    getVm: (id) => (liveSet.has(id) ? { id } : null),
    listVmIds: () => [...liveSet],
    watchdog: { trackedIds: () => tracked, forget: (id) => calls.forget.push(id) },
    unbindProxy: (p, v) => calls.unbind.push([p, v]),
    removeVmRows: async (id) => {
      calls.rows.push(id)
      return { ok: true }
    },
    syncScheduler: async (r) => calls.sync.push(r),
    recordEvent: (ev) => calls.events.push(ev),
    ...extra,
    now: () => clock,
    log: { info() {}, warn() {} },
  })
  return {
    reconciler,
    calls,
    settings,
    liveSet,
    advance: (ms) => (clock += ms),
    last: () => saved,
    cleanup: () => fs.rmSync(dir, { recursive: true, force: true }),
  }
}

test('report only by default: flags, a single event per new orphan, nothing fixed', async (t) => {
  const h = harness({
    items: () => [
      { check: 'D1', id: 'cf-gone', table: 'account_runtime' },
      { check: 'A1', id: 'px-1', missing_vm_ids: ['cf-gone'] },
      { check: 'A3', id: 'px-2' },
    ],
  })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  h.advance(11 * MIN)
  await h.reconciler.runNow()
  const r = h.last()
  assert.deepEqual(
    r.items.map((i) => [i.check, i.seen_count, i.confirmed, i.fixable, i.fixed ?? null]),
    [
      ['D1', 2, true, true, null],
      ['A1', 2, true, true, null],
      ['A3', 2, true, false, null],
    ],
  )
  assert.ok(Object.values(r.reconcile.autofix).every((v) => v === false))
  assert.deepEqual([h.calls.unbind, h.calls.rows, h.calls.forget], [[], [], []])
  // Two events on the first scan (D1 and A1 both point at cf-gone; A3 is a listing), none on the second.
  assert.deepEqual(
    h.calls.events.map((e) => [e.slotId, e.eventType, e.reason]),
    [
      ['cf-gone', 'reconcile_orphan', 'D1'],
      ['cf-gone', 'reconcile_orphan', 'A1'],
    ],
  )
})

test('switched-on classes fix confirmed orphans only, after reading the slot again', async (t) => {
  const h = harness({
    items: () => [
      { check: 'D1', id: 'cf-gone', table: 'account_runtime' },
      { check: 'D1', id: 'cf-gone', table: 'scheduler_node_penalties', node_type: 'claude_vm' },
      { check: 'D1', id: 'cf-back', table: 'account_runtime' },
      { check: 'D1', id: 'cf-e1', table: 'account_runtime' },
      { check: 'E1', id: 'cf-e1', kind: 'db_row_without_file' },
      { check: 'A1', id: 'px-1', missing_vm_ids: ['cf-gone', 'cf-back'] },
      { check: 'C2', id: 'cf-held' },
    ],
    autofix: { A1: true, D1: true, C2: true },
  })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  assert.deepEqual([h.calls.unbind, h.calls.rows], [[], []], 'first scan: not confirmed')
  h.advance(CONFIRM_SPAN_MS)
  h.liveSet.add('cf-back') // the slot was being created: it exists by now
  await h.reconciler.runNow()
  assert.deepEqual(h.calls.rows, ['cf-gone'], 'one delete per slot; cf-back exists; cf-e1 has a vms row (E1)')
  assert.deepEqual(h.calls.unbind, [['px-1', 'cf-gone']])
  assert.deepEqual(h.calls.forget, ['cf-held'])
  assert.deepEqual(h.calls.sync, ['slot_reconcile_d1'])
  const r = h.last()
  assert.deepEqual([r.reconcile.fixed.A1, r.reconcile.fixed.C2, r.reconcile.fixed.D1], [1, 1, 1])
  assert.equal(r.items.find((i) => i.id === 'cf-e1' && i.check === 'D1').fixable, false)
})

test('C2: watchdog state of a slot that is gone is found in-process and forgotten when switched on', async (t) => {
  const h = harness({ items: () => [], autofix: { C2: true }, live: ['cf-live'], tracked: ['cf-live', 'cf-held'] })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  const r = h.last()
  assert.deepEqual(
    r.items.map((i) => [i.check, i.id]),
    [['C2', 'cf-held']],
  )
  assert.equal(r.coverage.C2, 'ok')
  h.advance(CONFIRM_SPAN_MS)
  await h.reconciler.runNow()
  assert.deepEqual(h.calls.forget, ['cf-held'])
})

test('a held-back backlog drains at once in more scans; a slot that shows up meanwhile is not confirmed sooner', async (t) => {
  const ids = Array.from({ length: FIX_PER_CLASS_PER_SCAN + 3 }, (_, i) => `cf-${i}`)
  let h = null
  h = harness({
    // Rows a fix removed are gone from the next scan; a new orphan appears once fixing has started.
    items: () =>
      [...ids, ...(h?.calls.rows.length ? ['cf-new'] : [])]
        .filter((id) => !h?.calls.rows.includes(id))
        .map((id) => ({ check: 'D1', id, table: 'account_runtime' })),
    autofix: { D1: true },
  })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  h.advance(CONFIRM_SPAN_MS)
  await h.reconciler.runNow()
  assert.deepEqual(h.calls.rows, ids, 'all 13: 10 in the first round, 3 in the next')
  assert.equal(h.calls.runs, 3, 'one scan to see them, two rounds to fix them')
  const r = h.last()
  assert.equal(r.reconcile.rounds, 2)
  assert.equal(r.reconcile.fixed_total.D1, ids.length)
  const fresh = r.items.find((i) => i.id === 'cf-new')
  assert.equal(fresh.confirmed, false)
  assert.ok(!fresh.fixed)
})

test('low-risk classes fix up to 100 a scan', async (t) => {
  const tracked = Array.from({ length: 130 }, (_, i) => `cf-${i}`)
  const forgotten = []
  const h = harness({
    items: () => [],
    autofix: { C2: true },
    extra: {
      watchdog: {
        trackedIds: () => tracked.filter((id) => !forgotten.includes(id)),
        forget: (id) => forgotten.push(id),
      },
    },
  })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  h.advance(CONFIRM_SPAN_MS)
  await h.reconciler.runNow()
  assert.equal(forgotten.length, 130)
  assert.deepEqual([h.last().reconcile.rounds, h.calls.runs], [2, 3], '100, then 30')
})

test('high-risk classes stop at 60 an hour, then go on after the hour', async (t) => {
  const ids = Array.from({ length: 70 }, (_, i) => `cf-${i}`)
  let h = null
  h = harness({
    items: () =>
      ids.filter((id) => !h?.calls.rows.includes(id)).map((id) => ({ check: 'D1', id, table: 'account_runtime' })),
    autofix: { D1: true },
  })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  h.advance(CONFIRM_SPAN_MS)
  await h.reconciler.runNow()
  assert.equal(h.calls.rows.length, 60)
  assert.equal(h.last().items.filter((i) => i.fix_deferred === 'hourly_limit').length, 10)
  h.advance(30 * MIN)
  await h.reconciler.runNow()
  assert.equal(h.calls.rows.length, 60, 'still within the hour')
  h.advance(31 * MIN)
  await h.reconciler.runNow()
  assert.equal(h.calls.rows.length, 70)
})

test('no fixes when the scan read no slots or far fewer than last time', async (t) => {
  let vms = 50
  const h = harness({
    items: () => [{ check: 'D1', id: 'cf-gone', table: 'account_runtime' }],
    autofix: { D1: true },
    vms: () => vms,
  })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  h.advance(CONFIRM_SPAN_MS)
  vms = 30
  await h.reconciler.runNow()
  assert.equal(h.last().reconcile.fixes_skipped, 'slot_count_dropped')
  vms = 0
  h.advance(5 * MIN)
  await h.reconciler.runNow()
  assert.equal(h.last().reconcile.fixes_skipped, 'no_slots_read')
  assert.deepEqual(h.calls.rows, [])
})

test('a process that is not the leader only refreshes the read-only report', async (t) => {
  const h = harness({
    items: () => [{ check: 'D1', id: 'cf-gone', table: 'account_runtime' }],
    autofix: { D1: true },
    leader: false,
  })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  h.advance(CONFIRM_SPAN_MS)
  await h.reconciler.runNow()
  assert.equal(h.calls.runs, 2)
  assert.equal(h.last().reconcile, undefined)
  assert.deepEqual([h.calls.rows, h.calls.events], [[], []])
  h.reconciler.start()
  h.reconciler.tick()
  assert.equal(h.calls.runs, 2, 'the periodic tick does nothing off the leader')
  h.reconciler.stop()
})

test('the periodic tick respects reconcile.enabled=false and stop()', async (t) => {
  const h = harness({ items: () => [] })
  t.after(h.cleanup)
  h.reconciler.tick()
  assert.equal(h.calls.runs, 0, 'not started')
  h.reconciler.start()
  h.settings.reconcile.enabled = false
  h.reconciler.tick()
  assert.equal(h.calls.runs, 0)
  h.settings.reconcile.enabled = true
  h.reconciler.tick()
  await new Promise((r) => setImmediate(r))
  assert.equal(h.calls.runs, 1)
  h.reconciler.stop()
  h.reconciler.tick()
  assert.equal(h.calls.runs, 1)
})

test('watchdog.trackedIds lists every slot it keeps state for; forget clears it', () => {
  const wd = createKernelWatchdog({ listTargets: () => [] })
  wd.hold('cf-a', 'op')
  wd.hold('cf-b')
  assert.deepEqual(wd.trackedIds().sort(), ['cf-a', 'cf-b'])
  wd.forget('cf-a')
  assert.deepEqual(wd.trackedIds(), ['cf-b'])
})

test('second batch: A2 stops an unbound exit on this host only, and not once it is bound again', async (t) => {
  const bound = { 'px-free': [], 'px-rebound': [] }
  const stopped = []
  const h = harness({
    items: () => [
      { check: 'A2', id: 'px-free', host: 'local' },
      { check: 'A2', id: 'px-rebound', host: 'local' },
      { check: 'A2', id: 'px-node', host: 'node-1' },
    ],
    autofix: { A2: true },
    extra: { proxyBoundIds: (id) => bound[id] ?? null, stopEgress: (id) => stopped.push(id) },
  })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  h.advance(CONFIRM_SPAN_MS)
  bound['px-rebound'] = ['cf-new']
  await h.reconciler.runNow()
  assert.deepEqual(stopped, ['px-free'])
  assert.equal(h.last().items.find((i) => i.id === 'px-node').fixable, false)
})

test('second batch: A2_full residue is cleared in one pass against a fresh scan', async (t) => {
  const asked = []
  const h = harness({
    items: () => [
      { check: 'A2_full', id: 'kin-egress-px-old', kind: 'network' },
      { check: 'A2_full', id: 'px-old', kind: 'rundir' },
      { check: 'A2_full', id: 'kin-egress-px-back', kind: 'network' },
    ],
    autofix: { A2_full: true },
    extra: {
      cleanEgressResidue: async (items) => {
        asked.push(...items)
        return {
          done: [{ kind: 'network', name: 'kin-egress-px-old' }],
          failed: [{ kind: 'rundir', name: 'px-old', errors: ['EBUSY'] }],
        }
      },
    },
  })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  h.advance(CONFIRM_SPAN_MS)
  await h.reconciler.runNow()
  assert.equal(asked.length, 3)
  const by = Object.fromEntries(h.last().items.map((i) => [i.id, i]))
  assert.equal(by['kin-egress-px-old'].fixed, true)
  assert.equal(by['px-old'].fix_error, 'EBUSY')
  assert.equal(by['kin-egress-px-back'].fixed, false, 'not residue in the fresh scan')
  assert.equal(h.last().reconcile.fixed.A2_full, 1)
})

test('second batch: B4 destroys a force-retired slot once its node answers again', async (t) => {
  let reachable = false
  const destroyed = []
  const h = harness({
    items: () => [],
    autofix: { B4: true },
    extra: {
      listDeferredRemote: () =>
        destroyed.length ? [] : [{ id: 'cf-far', dir: '/a/cf-far-1', node_id: 'node-1', at: 'x' }],
      destroyDeferredRemote: async (it) => {
        if (!reachable) return { ok: false, code: 'node_unreachable' }
        destroyed.push(it.id)
        return { ok: true }
      },
    },
  })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  assert.deepEqual(
    h.last().items.map((i) => [i.check, i.id, i.node_id]),
    [['B4', 'cf-far', 'node-1']],
  )
  h.advance(CONFIRM_SPAN_MS)
  await h.reconciler.runNow()
  assert.equal(h.last().items[0].fixed, false, 'node still down: nothing done, no error')
  reachable = true
  h.advance(5 * MIN)
  await h.reconciler.runNow()
  assert.deepEqual(destroyed, ['cf-far'])
})

test('second batch: D3 clears test schedules and the active pointer of missing slots, never supplier tags', async (t) => {
  const cleared = []
  const h = harness({
    items: () => [
      { check: 'D3', id: 'cf-gone', kind: 'test_schedule' },
      { check: 'D3', id: 'cf-gone2', kind: 'active_vm:file' },
      { check: 'D3', id: 'cf-gone3', kind: 'supplier_tag:vm', supplier_owned: true },
      { check: 'D3', id: 'gemini-x', kind: 'gemini_slot_prefs' },
    ],
    autofix: { D3: true },
    extra: {
      clearTestSchedule: (id) => cleared.push(['test', id]),
      clearActiveVm: (where, id) => cleared.push(['active', where, id]),
    },
  })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  h.advance(CONFIRM_SPAN_MS)
  await h.reconciler.runNow()
  assert.deepEqual(cleared, [
    ['test', 'cf-gone'],
    ['active', 'file', 'cf-gone2'],
  ])
  assert.deepEqual(
    h.last().items.map((i) => i.fixable),
    [true, true, false, false],
  )
})

test('second batch: H1 reports an archive over its cap and prunes it when switched on', async (t) => {
  let usage = { archives: 3, bytes: 3, max_bytes: 2, expired: 0, oldest: 'x' }
  let pruned = 0
  const h = harness({
    items: () => [],
    autofix: { H1: true },
    extra: {
      archiveUsage: () => usage,
      pruneArchives: () => {
        pruned++
        usage = { ...usage, bytes: 1 }
        return { removed: 1 }
      },
    },
  })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  assert.deepEqual(
    h.last().items.map((i) => [i.check, i.bytes]),
    [['H1', 3]],
  )
  h.advance(CONFIRM_SPAN_MS)
  await h.reconciler.runNow()
  assert.equal(pruned, 1)
  h.advance(5 * MIN)
  await h.reconciler.runNow()
  assert.deepEqual(h.last().items, [])
  assert.equal(h.last().coverage.H1, 'ok')
})

test('a class whose fixer is not wired in is reported as not fixable', async (t) => {
  const h = harness({ items: () => [{ check: 'A2', id: 'px-free', host: 'local' }], autofix: { A2: true } })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  assert.equal(h.last().items[0].fixable, false)
})

test('getVm must take the slot id only: a (projectRoot, id) registry function is refused', () => {
  assert.throws(
    () => createSlotReconciler({ runner: {}, stateFile: '/dev/null', getVm: (root, id) => ({ root, id }) }),
    /getVm must be/,
  )
})

test('A1 with the real registry: an old orphan binding is fixed, a slot being created on the same proxy is not', async (t) => {
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'reconcile-a1-'))
  fs.mkdirSync(path.join(project, 'vms'))
  t.after(() => fs.rmSync(project, { recursive: true, force: true }))
  const { getVm } = await import('../../src/lib/vm/vm-registry.mjs')
  const writeVm = (id) => fs.writeFileSync(path.join(project, 'vms', `${id}.json`), JSON.stringify({ id }))
  writeVm('cf-live')
  let missing = ['cf-old', 'cf-live'] // cf-live: a stale listing, its file is there
  const h = harness({
    items: () => [{ check: 'A1', id: 'px-1', missing_vm_ids: [...missing] }],
    autofix: { A1: true },
    extra: { getVm: (id) => getVm(project, id), listVmIds: () => [] },
  })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  h.advance(CONFIRM_SPAN_MS)
  // A provisioning integration binds px-1 to cf-new before it writes the slot file.
  missing = ['cf-old', 'cf-live', 'cf-new']
  await h.reconciler.runNow()
  assert.deepEqual(h.calls.unbind, [['px-1', 'cf-old']], 'only the confirmed, really missing binding')
  const items = h.last().items.filter((i) => i.check === 'A1')
  assert.deepEqual(
    items.map((i) => [i.vm_id, i.confirmed]),
    [
      ['cf-old', true],
      ['cf-live', true],
      ['cf-new', false],
    ],
  )
  writeVm('cf-new')
  missing = ['cf-live', 'cf-new'] // cf-old is unbound now
  h.advance(CONFIRM_SPAN_MS)
  await h.reconciler.runNow()
  assert.deepEqual(h.calls.unbind, [['px-1', 'cf-old']], 'cf-new has its file by the time it is confirmed')
})

test('A1 reserves the exit for the account of the missing slot before unbinding it', async (t) => {
  const order = []
  const h = harness({
    items: () => [{ check: 'A1', id: 'px-1', missing_vm_ids: ['cf-old', 'cf-never'] }],
    autofix: { A1: true },
    extra: {
      accountOfSlot: async (id) => (id === 'cf-old' ? { provider: 'anthropic', email: 'Old@X.io' } : null),
      markRetired: (p, e) => {
        order.push(['retired', p, e.slot_id, e.email])
        return { ok: true }
      },
      unbindProxy: (p, v) => order.push(['unbind', p, v]),
      flushProxies: async () => {
        order.push(['flush'])
        return { ok: true }
      },
    },
  })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  h.advance(CONFIRM_SPAN_MS)
  await h.reconciler.runNow()
  assert.deepEqual(order, [
    ['retired', 'px-1', 'cf-old', 'old@x.io'],
    ['unbind', 'px-1', 'cf-old'],
    ['flush'],
    ['unbind', 'px-1', 'cf-never'], // never logged in: nothing to reserve
    ['flush'],
  ])
  assert.deepEqual(
    h.last().items.map((i) => i.fixed),
    [
      { unbound_vm_id: 'cf-old', reserved: true },
      { unbound_vm_id: 'cf-never', reserved: false },
    ],
  )
})

test('A1 fixed against the real proxy pool: the exit is never allocated again', async (t) => {
  const { getTestPgUrl, openTestDatabase } = await import('../lib/pg-test-db.mjs')
  if (!getTestPgUrl()) return t.skip('VM2API_TEST_PG_URL not set')
  const { ProxyPool } = await import('../../src/lib/vm/proxy-pool.mjs')
  const testDb = await openTestDatabase({ prefix: 'reconcile_a1', global: true })
  const pool = new ProxyPool({ db: testDb.db, pgPool: testDb.pgPool })
  pool.stopScheduler()
  t.after(async () => {
    pool.stopScheduler()
    await testDb.close()
  })
  const [a, b] = pool.importLines('10.9.1.1:1080\n10.9.1.2:1080').items.map((p) => p.id)
  assert.equal(pool.bind(a, 'cf-old').ok, true)
  const h = harness({
    items: () => [{ check: 'A1', id: a, missing_vm_ids: ['cf-old'] }],
    autofix: { A1: true },
    extra: {
      accountOfSlot: async () => ({ provider: 'anthropic', email: 'old@x.io' }),
      markRetired: (p, e) => pool.markRetired(p, e),
      unbindProxy: (p, v) => pool.unbind(p, v),
      flushProxies: () => pool.flushConfirmed(),
    },
  })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  h.advance(CONFIRM_SPAN_MS)
  await h.reconciler.runNow()
  assert.deepEqual(pool.getById(a).bound_vm_ids || [], [])
  assert.equal(pool.getById(a).retired_for?.[0]?.email, 'old@x.io')
  assert.equal(pool.allocateForVm('cf-new')?.id, b)
  for (let i = 0; i < 10; i++) assert.notEqual(pool.allocateForVm(`cf-more-${i}`)?.id, a)
})

test('D3 leaves the active pointer alone once it names another slot', async (t) => {
  let active = 'cf-gone'
  const cleared = []
  const h = harness({
    items: () => [{ check: 'D3', id: 'cf-gone', kind: 'active_vm:file' }],
    autofix: { D3: true },
    extra: {
      clearTestSchedule: () => {},
      clearActiveVm: (where, id) => {
        if (active !== id) return false
        cleared.push(id)
        active = null
        return true
      },
    },
  })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  h.advance(CONFIRM_SPAN_MS)
  active = 'cf-other' // switched between the scan and the fix
  await h.reconciler.runNow()
  assert.deepEqual(cleared, [])
  assert.equal(h.last().items[0].fixed, false)
})

test('a scan that loses leadership midway fixes nothing more and leaves the counts to the new leader', async (t) => {
  let leader = true
  let clock = 0
  const h = harness({
    items: () => [
      { check: 'C2', id: 'cf-a' },
      { check: 'C2', id: 'cf-b' },
    ],
    autofix: { C2: true },
  })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  h.advance(CONFIRM_SPAN_MS)
  const reconciler = createSlotReconciler({
    ...{
      runner: h.reconciler.runner,
      stateFile: path.join(os.tmpdir(), `reconcile-handover-${process.pid}.json`),
    },
    isLeader: () => leader,
    getVm: () => null,
    listVmIds: () => [],
    watchdog: {
      trackedIds: () => [],
      forget: (id) => {
        h.calls.forget.push(id)
        leader = false // handover right after the first fix
      },
    },
    getSettings: () => ({ reconcile: { autofix: { C2: true } } }),
    now: () => clock,
    log: { info() {}, warn() {} },
  })
  t.after(() => fs.rmSync(path.join(os.tmpdir(), `reconcile-handover-${process.pid}.json`), { force: true }))
  const stateFile = path.join(os.tmpdir(), `reconcile-handover-${process.pid}.json`)
  await reconciler.runNow()
  assert.equal(JSON.parse(fs.readFileSync(stateFile, 'utf8')).scan, 1)
  clock += CONFIRM_SPAN_MS
  await reconciler.runNow()
  assert.deepEqual(h.calls.forget, ['cf-a'], 'no fix after leadership went')
  assert.equal(JSON.parse(fs.readFileSync(stateFile, 'utf8')).scan, 1, 'the scan that lost leadership wrote nothing')
})
