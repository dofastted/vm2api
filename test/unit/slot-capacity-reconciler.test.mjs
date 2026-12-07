import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createSlotCapacityReconciler } from '../../src/lib/vm/slot-capacity-reconciler.mjs'
import { validateDockerMemoryRaise } from '../../src/lib/vm/docker-slot-memory.mjs'
import { configureSlotCapacity } from '../../src/lib/vm/slot-capacity.mjs'

const GiB = 1024 ** 3

function fixture({
  vms,
  stats = {},
  hostGiB = 64,
  availableGiB = hostGiB,
  routing = {},
  nodeMemory = null,
  now = Date.now,
  // Run the production pre-connect check that raiseDockerSlotMemory applies before any docker call.
  validateRaise = false,
}) {
  const projectRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-cap-rec-'))
  const records = new Map(vms.map((vm) => [vm.id, structuredClone(vm)]))
  const calls = { memory: [], pids: [] }
  const events = []
  const counters = new Map(Object.entries(stats))
  const reconciler = createSlotCapacityReconciler({
    projectRoot,
    listTargets: () => [...records.values()].map((vm) => structuredClone(vm)),
    getRouting: () => routing,
    readStats: async (vm) => counters.get(vm.id) || { oomKills: 0, pidsMaxHits: 0, pidsLimit: 256 },
    raiseMemory: async (_root, vm, memory, { routing: r } = {}) => {
      if (validateRaise) {
        const checked = validateDockerMemoryRaise(vm, memory, r)
        if (!checked.ok) return checked
      }
      calls.memory.push([vm.id, memory])
      records.get(vm.id).machine = { ...(records.get(vm.id).machine || {}), memory }
      return { ok: true, memory }
    },
    raisePids: async (_root, vm, pids) => {
      calls.pids.push([vm.id, pids])
      records.get(vm.id).machine = { ...(records.get(vm.id).machine || {}), pids_limit: pids }
      return { ok: true, pids_limit: pids }
    },
    // With nodeMemory, nodes go through the reconciler's own default lookup.
    ...(nodeMemory
      ? { nodeMemory }
      : { hostMemory: () => ({ totalBytes: hostGiB * GiB, availableBytes: availableGiB * GiB }) }),
    now,
    onEvent: (e) => events.push(e),
    log: null,
  })
  return { reconciler, records, calls, events, counters, cleanup: () => fs.rmSync(projectRoot, { recursive: true }) }
}

const pro = (id, machine = { memory: '512m' }) => ({
  id,
  status: 'running',
  machine,
  claude: { rate_limit_tier: 'default_claude_ai' },
})
const max5 = (id, machine = { memory: '512m' }) => ({
  id,
  status: 'running',
  machine,
  claude: { rate_limit_tier: 'default_claude_max_5x' },
})

const nativeCrag = (vm) => ({ ...vm, dataplane: 'crag' })
const max20 = (id, machine = { memory: '512m' }) => ({
  id,
  status: 'running',
  machine,
  claude: { rate_limit_tier: 'default_claude_max_20x' },
})

test.beforeEach(() => configureSlotCapacity())

test('a native-multisession Max 20x CRAG slot is raised online to its 3g tier (#2789)', async () => {
  const fx = fixture({ vms: [nativeCrag(max20('cf-m', { memory: '1g' }))], validateRaise: true })
  await fx.reconciler.tick()
  assert.deepEqual(fx.calls.memory, [['cf-m', '3g']])
  assert.deepEqual(
    fx.events.filter((e) => e.kind.startsWith('memory_')).map((e) => [e.kind, e.reason || e.code || null]),
    [['memory_raised', 'plan_target']],
  )
  await fx.reconciler.tick()
  assert.equal(fx.calls.memory.length, 1, 'a 3g record is at target: no further raise')
  fx.cleanup()
})

test('a live 3 GiB container is adopted as 3g, not pulled back to its 1g plan tier (#2789)', async () => {
  const fx = fixture({
    vms: [nativeCrag(pro('cf-p', { memory: '512m' }))],
    stats: { 'cf-p': { oomKills: 0, pidsMaxHits: 0, pidsLimit: 2048, memoryBytes: 3 * GiB } },
    validateRaise: true,
  })
  await fx.reconciler.tick()
  assert.deepEqual(fx.calls.memory, [['cf-p', '3g']])
  assert.deepEqual(
    fx.events.filter((e) => e.kind === 'memory_raised').map((e) => e.reason),
    ['adopt_live'],
  )
  fx.cleanup()
})

test('raises every running Claude slot to its plan target once', async () => {
  const fx = fixture({ vms: [pro('cf-a'), max5('cf-b')] })
  await fx.reconciler.tick()
  assert.deepEqual(fx.calls.memory, [
    ['cf-a', '2g'],
    ['cf-b', '4g'],
  ])
  assert.deepEqual(fx.calls.pids, [
    ['cf-a', 448],
    ['cf-b', 896],
  ])
  await fx.reconciler.tick()
  assert.equal(fx.calls.memory.length, 2, 'already at target: no further raise')
  assert.equal(fx.calls.pids.length, 2)
  fx.cleanup()
})

test('skips codex, KVM and stopped slots', async () => {
  const fx = fixture({
    vms: [
      { ...pro('cf-codex'), platform: 'openai' },
      { ...pro('cf-kvm'), runtime: { type: 'kvm' } },
      { ...pro('cf-off'), status: 'stopped' },
    ],
  })
  await fx.reconciler.tick()
  assert.deepEqual(fx.calls, { memory: [], pids: [] })
  fx.cleanup()
})

test('a new OOM kill steps memory above the plan target; a pids hit doubles pids', async () => {
  const fx = fixture({
    vms: [pro('cf-a', { memory: '4g', pids_limit: 768 })],
    stats: { 'cf-a': { oomKills: 3, pidsMaxHits: 0, pidsLimit: 768 } },
  })
  await fx.reconciler.tick() // baseline: past kills do not count
  assert.deepEqual(fx.calls, { memory: [], pids: [] })
  fx.counters.set('cf-a', { oomKills: 4, pidsMaxHits: 2, pidsLimit: 768 })
  await fx.reconciler.tick()
  assert.deepEqual(fx.calls.memory, [['cf-a', '8g']])
  assert.deepEqual(fx.calls.pids, [['cf-a', 1536]])
  assert.deepEqual(
    fx.events.filter((e) => e.kind.endsWith('_raised')).map((e) => [e.kind, e.reason]),
    [
      ['memory_raised', 'oom_kill'],
      ['pids_raised', 'pids_limit_hit'],
    ],
  )
  fx.cleanup()
})

test('the host budget leaves room for non-slot memory and asks for another machine', async () => {
  // 10 GiB host, 4 GiB used outside slots: (10 − 4) × 0.9 ≈ 5529 MiB for slot limits.
  // Two 512m slots use 1024 MiB; one raise to 4g fits, the second does not.
  const fx = fixture({ vms: [max5('cf-a'), max5('cf-b')], hostGiB: 10, availableGiB: 6 })
  await fx.reconciler.tick()
  assert.deepEqual(fx.calls.memory, [['cf-a', '4g']], 'second raise would exceed the budget')
  const exhausted = fx.events.filter((e) => e.kind === 'host_memory_exhausted')
  assert.equal(exhausted.length, 1)
  assert.equal(exhausted[0].vm_id, 'cf-b')
  assert.equal(exhausted[0].non_slot_mib, 4096)
  // pids cost no host memory and still converge.
  assert.deepEqual(
    fx.calls.pids.map(([id]) => id),
    ['cf-a', 'cf-b'],
  )
  await fx.reconciler.tick()
  assert.equal(fx.events.filter((e) => e.kind === 'host_memory_exhausted').length, 1, 'repeat event is throttled')
  fx.cleanup()
})

test('a host_memory_ratio above 1 overcommits slot limits past free RAM', async () => {
  // 10 GiB host, 4 GiB outside slots: (10 − 4) × 1.6 ≈ 9830 MiB of limits, more than the 6 GiB left.
  // Three 512m slots use 1536 MiB; two raises to 4g fit (8704 MiB), the third does not.
  const fx = fixture({
    vms: [max5('cf-a'), max5('cf-b'), max5('cf-c')],
    hostGiB: 10,
    availableGiB: 6,
    routing: { slot_capacity: { host_memory_ratio: 1.6 } },
  })
  await fx.reconciler.tick()
  assert.deepEqual(fx.calls.memory, [
    ['cf-a', '4g'],
    ['cf-b', '4g'],
  ])
  assert.deepEqual(
    fx.events.filter((e) => e.kind === 'host_memory_exhausted').map((e) => e.vm_id),
    ['cf-c'],
  )
  fx.cleanup()
})

const onNode = (vm, nodeId = 'node-a') => ({ ...vm, node_id: nodeId })

test('cluster node slots get their own host budget from the node health probe', async () => {
  // node-a: 10 GiB, 4 GiB outside slots → (10 − 4) × 0.9 ≈ 5529 MiB; one raise to 4g fits.
  const at = Date.now()
  const fx = fixture({
    vms: [onNode(max5('cf-a')), onNode(max5('cf-b'))],
    nodeMemory: (id) => (id === 'node-a' ? { totalBytes: 10 * GiB, availableBytes: 6 * GiB, at } : null),
  })
  await fx.reconciler.tick()
  assert.deepEqual(fx.calls.memory, [['cf-a', '4g']])
  const exhausted = fx.events.filter((e) => e.kind === 'host_memory_exhausted')
  assert.deepEqual(
    exhausted.map((e) => [e.vm_id, e.host, e.non_slot_mib]),
    [['cf-b', 'node-a', 4096]],
  )
  fx.cleanup()
})

test('a node with missing or stale memory figures raises no memory until they return', async () => {
  let clock = 1_000_000
  let figures = null
  const fx = fixture({
    vms: [onNode(max5('cf-a'))],
    nodeMemory: () => figures,
    now: () => clock,
  })
  const first = await fx.reconciler.tick()
  assert.equal(first.results[0].memory, 'host_memory_unknown')
  figures = { totalBytes: 64 * GiB, availableBytes: 60 * GiB, at: clock - 5 * 60_000 }
  const stale = await fx.reconciler.tick()
  assert.equal(stale.results[0].memory, 'host_memory_unknown')
  assert.deepEqual(fx.calls.memory, [])
  assert.equal(fx.events.filter((e) => e.kind === 'host_memory_exhausted').length, 0, 'unknown is not exhausted')
  assert.deepEqual(
    fx.calls.pids.map(([id]) => id),
    ['cf-a'],
    'pids cost no host memory and still converge',
  )
  clock += 1000
  figures = { totalBytes: 64 * GiB, availableBytes: 60 * GiB, at: clock }
  await fx.reconciler.tick()
  assert.deepEqual(fx.calls.memory, [['cf-a', '4g']])
  fx.cleanup()
})

test('memory the slots themselves use is not counted as non-slot memory', async () => {
  // Same 4 GiB in use, but it is the slots' own: nothing is set aside, both raises fit.
  const busy = { oomKills: 0, pidsMaxHits: 0, pidsLimit: 256, memoryCurrentBytes: 2 * GiB }
  const fx = fixture({
    vms: [max5('cf-a'), max5('cf-b')],
    hostGiB: 10,
    availableGiB: 6,
    stats: { 'cf-a': busy, 'cf-b': busy },
  })
  await fx.reconciler.tick()
  assert.deepEqual(fx.calls.memory, [
    ['cf-a', '4g'],
    ['cf-b', '4g'],
  ])
  assert.equal(fx.events.filter((e) => e.kind === 'host_memory_exhausted').length, 0)
  fx.cleanup()
})

test('disabled capacity does nothing', async () => {
  const fx = fixture({ vms: [pro('cf-a')], routing: { slot_capacity: { enabled: false } } })
  const out = await fx.reconciler.tick()
  assert.equal(out.skipped, 'disabled')
  assert.deepEqual(fx.calls, { memory: [], pids: [] })
  fx.cleanup()
})

test('a container already above its record is adopted, never lowered', async () => {
  const fx = fixture({
    vms: [pro('cf-a', { memory: '512m' })],
    stats: { 'cf-a': { oomKills: 0, pidsMaxHits: 0, pidsLimit: 2048, memoryBytes: 8 * GiB } },
  })
  await fx.reconciler.tick()
  assert.deepEqual(fx.calls.memory, [['cf-a', '8g']], 'records the live 8g instead of asking for 2g')
  assert.deepEqual(fx.calls.pids, [['cf-a', 2048]])
  assert.deepEqual(
    fx.events.filter((e) => e.kind.endsWith('_raised')).map((e) => e.reason),
    ['adopt_live', 'adopt_live'],
  )
  fx.cleanup()
})

test('live limits above the record count in the host budget, whatever the slot order', async () => {
  // 10 GiB host, nothing outside slots: 10240 × 0.9 = 9216 MiB of limits.
  // cf-new already runs at 8g (started at its plan target) but is recorded as 512m;
  // cf-old (512m, Max 5x) asks for 4g. Counted at 8g + 512m = 8704 MiB, that raise
  // does not fit, and adopting the live 8g allocates nothing.
  const fresh = { oomKills: 0, pidsMaxHits: 0, pidsLimit: 1408, memoryBytes: 8 * GiB }
  for (const order of [
    ['cf-old', 'cf-new'],
    ['cf-new', 'cf-old'],
  ]) {
    const vms = { 'cf-old': max5('cf-old'), 'cf-new': max5('cf-new') }
    const fx = fixture({
      vms: order.map((id) => vms[id]),
      hostGiB: 10,
      availableGiB: 10,
      stats: { 'cf-new': fresh },
    })
    await fx.reconciler.tick()
    assert.deepEqual(fx.calls.memory, [['cf-new', '8g']], order.join(' then '))
    assert.deepEqual(
      fx.events.filter((e) => e.kind === 'host_memory_exhausted').map((e) => [e.vm_id, e.used_mib]),
      [['cf-old', 8704]],
      order.join(' then '),
    )
    fx.cleanup()
  }
})

test('adopting a live limit is not refused on a host already over budget', async () => {
  // 8 GiB host: 8192 × 0.9 = 7372 MiB, less than the 8g the container already holds.
  const fx = fixture({
    vms: [pro('cf-a')],
    hostGiB: 8,
    availableGiB: 8,
    stats: { 'cf-a': { oomKills: 0, pidsMaxHits: 0, pidsLimit: 448, memoryBytes: 8 * GiB } },
  })
  const out = await fx.reconciler.tick()
  assert.equal(out.results[0].memory, '8g')
  assert.deepEqual(fx.calls.memory, [['cf-a', '8g']])
  assert.equal(fx.events.filter((e) => e.kind === 'host_memory_exhausted').length, 0)
  fx.cleanup()
})

test('tick bounds readStats concurrency with a fixed worker pool and isolates per-slot errors', async (t) => {
  const projectRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-cap-pool-'))
  t.after(() => fs.rmSync(projectRoot, { recursive: true, force: true }))
  const vms = Array.from({ length: 12 }, (_, i) => pro(`cf-${String(i).padStart(2, '0')}`))
  let inFlight = 0
  let peakInFlight = 0
  const seen = []
  const raised = []

  const reconciler = createSlotCapacityReconciler({
    projectRoot,
    listTargets: () => vms.map((vm) => structuredClone(vm)),
    getRouting: () => ({}),
    concurrency: 4,
    readStats: async (vm) => {
      inFlight += 1
      peakInFlight = Math.max(peakInFlight, inFlight)
      seen.push(vm.id)
      try {
        await new Promise((r) => setTimeout(r, 15))
        if (vm.id === 'cf-03') throw new Error('boom-async')
        if (vm.id === 'cf-07') return Promise.reject(new Error('boom-reject'))
        return { oomKills: 0, pidsMaxHits: 0, pidsLimit: 256, memoryCurrentBytes: 64 * 1024 ** 2 }
      } finally {
        inFlight -= 1
      }
    },
    raiseMemory: async (_root, vm, memory) => {
      raised.push([vm.id, memory])
      return { ok: true, memory }
    },
    raisePids: async (_root, _vm, pids) => ({ ok: true, pids_limit: pids }),
    hostMemory: () => ({ totalBytes: 64 * GiB, availableBytes: 64 * GiB }),
    log: null,
  })

  const out = await reconciler.tick()
  assert.equal(out.ok, true)
  assert.equal(seen.length, 12, 'every running slot must be probed')
  assert.ok(peakInFlight > 1, `expected parallel readStats fan-out, got peak=${peakInFlight}`)
  assert.ok(peakInFlight <= 4, `expected peak concurrency <= 4, got ${peakInFlight}`)
  assert.equal(inFlight, 0)
  // cf-03 and cf-07 failed stats read (skipped cleanly), the remaining 10 still reconciled.
  assert.equal(raised.length, 10)
  assert.equal(out.results.find((r) => r.vm_id === 'cf-03')?.skipped, 'stats_unreadable')
  assert.equal(out.results.find((r) => r.vm_id === 'cf-07')?.skipped, 'stats_unreadable')
})
