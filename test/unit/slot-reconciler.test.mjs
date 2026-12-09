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

function harness({ items, vms = 50, autofix = {}, live = [], leader = true, tracked = [] } = {}) {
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
  assert.deepEqual(r.reconcile.autofix, { A1: false, C2: false, D1: false })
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
  assert.deepEqual(r.reconcile.fixed, { A1: 1, C2: 1, D1: 1 })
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

test('at most 10 fixes per class per scan; the rest wait for the next scan', async (t) => {
  const ids = Array.from({ length: FIX_PER_CLASS_PER_SCAN + 3 }, (_, i) => `cf-${i}`)
  const h = harness({
    items: () => ids.map((id) => ({ check: 'D1', id, table: 'account_runtime' })),
    autofix: { D1: true },
  })
  t.after(h.cleanup)
  await h.reconciler.runNow()
  h.advance(CONFIRM_SPAN_MS)
  await h.reconciler.runNow()
  assert.equal(h.calls.rows.length, FIX_PER_CLASS_PER_SCAN)
  assert.equal(h.last().items.filter((i) => i.fix_deferred === 'per_scan_limit').length, 3)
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
