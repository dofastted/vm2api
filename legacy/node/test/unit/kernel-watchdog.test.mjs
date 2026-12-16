import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { clearStaleRuntimeMaintenanceHold } from '../../src/lib/vm/vm-registry.mjs'
import {
  createKernelWatchdog,
  isKernelWatchdogTarget,
  rustKernelPrincipalDrifted,
} from '../../src/lib/transport/kernel-watchdog.mjs'
import { kernelFaults, rustKernelPaths } from '../../src/lib/transport/rust-kernel-client.mjs'
import { configureSlotCapacity } from '../../src/lib/vm/slot-capacity.mjs'

// These tests cover other behaviour on the legacy fixed 20 native slots;
// plan-based capacity has its own tests (slot-capacity*.test.mjs).
configureSlotCapacity({ enabled: false })

// A stale runtime_start_failed lock with a now-healthy kernel is a leftover
// from a start that timed out on a flaky node link; health proves it wrong.
function staleLockFixture(root, id, lockAgeMs, reason = 'runtime_start_failed') {
  fs.mkdirSync(path.join(root, 'vms', id, 'cli-home'), { recursive: true })
  const at = new Date(Date.now() - lockAgeMs).toISOString()
  const vmFile = path.join(root, 'vms', `${id}.json`)
  fs.writeFileSync(
    vmFile,
    JSON.stringify({ id, status: 'running', schedulable: false, unschedulable: { reason, detail: null, at } }),
  )
  return vmFile
}

test('a healthy kernel lifts a stale runtime_start_failed lock', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-wd-stalelock-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const vmFile = staleLockFixture(root, 'vm-locked', 11 * 60_000)
  const wd = createKernelWatchdog({
    probeVm: (vm) => ({ vmId: vm.id }),
    health: async () => ({ healthy: true, ok: true, ready_slots: 1, closed_slots: 0 }),
    listTargets: () => [
      {
        id: 'vm-locked',
        inference_engine: 'rust',
        status: 'running',
        unschedulable: {
          reason: 'runtime_start_failed',
          detail: null,
          at: new Date(Date.now() - 11 * 60_000).toISOString(),
        },
      },
    ],
    homeDirFor: () => path.join(root, 'vms', 'vm-locked', 'cli-home'),
    config: { restart_backoff_sec: [60], restart_window_sec: 3600 },
  })
  try {
    await wd.tick()
    const after = JSON.parse(fs.readFileSync(vmFile, 'utf8'))
    assert.equal(after.unschedulable, undefined)
    assert.equal(after.schedulable, true)
  } finally {
    wd.stop?.()
  }
})

test('a fresh runtime_start_failed lock is left alone (start may still be in flight)', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-wd-stalelock-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const vmFile = staleLockFixture(root, 'vm-fresh', 2 * 60_000)
  const wd = createKernelWatchdog({
    probeVm: (vm) => ({ vmId: vm.id }),
    health: async () => ({ healthy: true, ok: true, ready_slots: 1, closed_slots: 0 }),
    listTargets: () => [
      {
        id: 'vm-fresh',
        inference_engine: 'rust',
        status: 'running',
        unschedulable: { reason: 'runtime_start_failed', at: new Date(Date.now() - 2 * 60_000).toISOString() },
      },
    ],
    homeDirFor: () => path.join(root, 'vms', 'vm-fresh', 'cli-home'),
    config: { restart_backoff_sec: [60], restart_window_sec: 3600 },
  })
  try {
    await wd.tick()
    assert.equal(JSON.parse(fs.readFileSync(vmFile, 'utf8')).unschedulable?.reason, 'runtime_start_failed')
  } finally {
    wd.stop?.()
  }
})

test('a healthy kernel never lifts locks it does not own (no_credential)', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-wd-stalelock-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const vmFile = staleLockFixture(root, 'vm-ticket', 11 * 60_000, 'no_credential')
  const wd = createKernelWatchdog({
    probeVm: (vm) => ({ vmId: vm.id }),
    health: async () => ({ healthy: true, ok: true, ready_slots: 1, closed_slots: 0 }),
    listTargets: () => [
      {
        id: 'vm-ticket',
        inference_engine: 'rust',
        status: 'running',
        unschedulable: { reason: 'no_credential', at: new Date(Date.now() - 11 * 60_000).toISOString() },
      },
    ],
    homeDirFor: () => path.join(root, 'vms', 'vm-ticket', 'cli-home'),
    config: { restart_backoff_sec: [60], restart_window_sec: 3600 },
  })
  try {
    await wd.tick()
    assert.equal(JSON.parse(fs.readFileSync(vmFile, 'utf8')).unschedulable?.reason, 'no_credential')
  } finally {
    wd.stop?.()
  }
})

test('watchdog targets inherited rust; stored go is rust; skips Codex and stopped', () => {
  const rustRouting = { inference: { engine: 'rust' } }
  assert.equal(isKernelWatchdogTarget({ id: 'vm-01' }, rustRouting), true)
  assert.equal(isKernelWatchdogTarget({ id: 'vm-01' }), true, 'empty routing still defaults to rust')
  assert.equal(isKernelWatchdogTarget({ id: 'vm-01', inference_engine: 'rust' }), true)
  assert.equal(isKernelWatchdogTarget({ id: 'vm-01', runtime: { engine: 'rust' } }), true)
  assert.equal(isKernelWatchdogTarget({ id: 'vm-01', inference_engine: 'go' }), true)
  assert.equal(isKernelWatchdogTarget({ id: 'vm-01', status: 'stopped' }, rustRouting), false)
  assert.equal(isKernelWatchdogTarget({ id: 'vm-01', status: 'dead' }, rustRouting), false)
  assert.equal(isKernelWatchdogTarget({ id: 'vm-kvm', runtime_kind: 'kvm' }, rustRouting), true)
  assert.equal(isKernelWatchdogTarget({ id: 'gpt-01', platform: 'openai' }, rustRouting), false)
  assert.equal(isKernelWatchdogTarget({ id: 'gpt-01', family: 'codex', inference_engine: 'rust' }, rustRouting), false)
})

test('watchdog restarts only a dead kernel or one that gave up on its CLI', async () => {
  const ensured = []
  let now = 0
  const wd = createKernelWatchdog({
    observeRuntime: async () => ({ state: 'running' }),
    now: () => now,
    listTargets: () => [
      { id: 'vm-up', inference_engine: 'rust' },
      { id: 'vm-busy', inference_engine: 'rust' },
      { id: 'vm-recovering', inference_engine: 'rust' },
      { id: 'vm-partial', inference_engine: 'rust' },
      { id: 'vm-gave-up', inference_engine: 'rust' },
      { id: 'vm-down', inference_engine: 'rust' },
    ],
    homeDirFor: (vm) => `/tmp/${vm.id}`,
    health: async (exec) => {
      if (exec.vmId === 'vm-up') return { ok: true, healthy: true, ready_slots: 1, cli_pid: 1 }
      if (exec.vmId === 'vm-busy') return { ok: true, healthy: true, ready_slots: 0, cli_pid: 9 }
      // The kernel is restarting its own CLI: a container restart would cut it off.
      if (exec.vmId === 'vm-recovering')
        return { ok: true, healthy: true, recovering: true, ready_slots: 0, cli_pid: 0 }
      // Closed slots are the kernel's own L1 business.
      if (exec.vmId === 'vm-partial') return { ok: true, healthy: true, ready_slots: 2, closed_slots: 18, cli_pid: 3 }
      if (exec.vmId === 'vm-gave-up') return { ok: true, healthy: false, unhealthy_reason: 'cli restarts spent' }
      return null
    },
    ensure: async (exec) => {
      ensured.push(exec.vmId)
      return { ok: true }
    },
  })
  await wd.tick()
  assert.deepEqual(ensured, [], 'even process failure waits before the first restart')
  now = 60_000
  await wd.tick()
  assert.deepEqual(ensured, ['vm-gave-up', 'vm-down'])
})

test('container restarts are bounded, spaced out, then the VM is faulted until healthy', async () => {
  let now = 0
  let health = { ok: true, healthy: false, unhealthy_reason: 'cli restarts spent' }
  const ensured = []
  const faults = []
  const wd = createKernelWatchdog({
    observeRuntime: async () => ({ state: 'running' }),
    config: { restart_backoff_sec: [60, 300], restart_window_sec: 3600 },
    listTargets: () => [{ id: 'vm-loop', inference_engine: 'rust' }],
    homeDirFor: () => '/tmp/vm-loop',
    health: async () => health,
    ensure: async () => {
      ensured.push(now)
      return { ok: true }
    },
    onFault: (vm, reason) => faults.push([vm.id, reason]),
    now: () => now,
  })
  try {
    await wd.tick()
    now = 30_000
    await wd.tick()
    assert.deepEqual(ensured, [], 'first restart waits out the initial backoff')
    now = 60_000
    await wd.tick()
    assert.deepEqual(ensured, [60_000])
    now = 360_000
    await wd.tick()
    assert.deepEqual(ensured, [60_000, 360_000])
    assert.equal(faults.length, 0, 'last restart gets a health observation before exhaustion')
    now = 380_000
    await wd.tick()
    assert.deepEqual(ensured, [60_000, 360_000], 'budget spent: no third restart')
    assert.equal(faults.length, 1)
    assert.match(faults[0][1], /2 recovery attempts: cli restarts spent/)
    assert.ok(kernelFaults.has('vm-loop'), 'faulted VM is skipped by scheduling')
    now = 1_000_000
    await wd.tick()
    assert.deepEqual(ensured, [60_000, 360_000], 'a faulted VM stays quiet inside the hourly retry cooldown')
    assert.equal(faults.length, 1, 'fault is reported once')
    now = 10_000_000
    await wd.tick()
    assert.deepEqual(ensured, [60_000, 360_000, 10_000_000], 'the hourly retry budget fires after fault_retry_sec')
    assert.equal(faults.length, 1, 'retrying does not re-report the fault')
    now = 10_060_000
    await wd.tick()
    assert.deepEqual(
      ensured,
      [60_000, 360_000, 10_000_000],
      'only one retry per fault_retry_sec window, even mid-window ticks',
    )

    health = { ok: true, healthy: true, ready_slots: 20, cli_pid: 7 }
    await wd.tick()
    assert.equal(kernelFaults.has('vm-loop'), false, 'healthy again clears the fault')
    health = { ok: true, healthy: false, unhealthy_reason: 'again' }
    await wd.tick()
    assert.deepEqual(ensured, [60_000, 360_000, 10_000_000], 'fresh recovery also respects the first backoff')
    now += 60_000
    await wd.tick()
    assert.deepEqual(ensured, [60_000, 360_000, 10_000_000, 10_120_000])
  } finally {
    kernelFaults.delete('vm-loop')
  }
})

test('a faulted VM keeps one hourly revival retry for a down container', async () => {
  let now = 0
  const revived = []
  const faults = []
  const wd = createKernelWatchdog({
    // 探针拿不到 relay → 走 observeRuntime，容器躺平（issue #1018 的形态）。
    probeVm: () => null,
    observeRuntime: async () => ({ state: 'stopped' }),
    config: { restart_backoff_sec: [60, 300], restart_window_sec: 3600, fault_retry_sec: 3600 },
    listTargets: () => [{ id: 'vm-down', inference_engine: 'rust', status: 'running' }],
    homeDirFor: () => '/tmp/vm-down',
    health: async () => null,
    revive: async (vm) => {
      revived.push([vm.id, now])
      return { ok: true }
    },
    onFault: (vm, reason) => faults.push([vm.id, reason]),
    now: () => now,
  })
  try {
    await wd.tick() // 首退避未到
    now = 60_000
    await wd.tick() // revive #1
    now = 360_000
    await wd.tick() // revive #2
    now = 380_000
    await wd.tick() // budget 耗尽 → fault
    assert.equal(revived.length, 2)
    assert.equal(faults.length, 1)
    assert.ok(kernelFaults.has('vm-down'))
    now = 1_000_000
    await wd.tick() // 冷却（380_000 + 3_600_000）未到：不重试
    assert.equal(revived.length, 2, 'inside the cooldown a faulted container stays down')
    now = 4_000_000
    await wd.tick() // 到点：每小时一次的复活重试
    assert.deepEqual(revived[2], ['vm-down', 4_000_000])
    now = 4_100_000
    await wd.tick() // 窗口内：不多试
    assert.equal(revived.length, 3, 'only one revival retry per hour')
  } finally {
    kernelFaults.delete('vm-down')
  }
})

test('fault_retry_sec=0 keeps the old behavior: a faulted VM never restarts again', async () => {
  let now = 0
  let health = { ok: true, healthy: false, unhealthy_reason: 'cli restarts spent' }
  const ensured = []
  const wd = createKernelWatchdog({
    observeRuntime: async () => ({ state: 'running' }),
    config: { restart_backoff_sec: [60, 300], restart_window_sec: 3600, fault_retry_sec: 0 },
    listTargets: () => [{ id: 'vm-legacy', inference_engine: 'rust' }],
    homeDirFor: () => '/tmp/vm-legacy',
    health: async () => health,
    ensure: async () => {
      ensured.push(now)
      return { ok: true }
    },
    now: () => now,
  })
  try {
    await wd.tick()
    now = 60_000
    await wd.tick()
    now = 360_000
    await wd.tick()
    now = 380_000
    await wd.tick()
    assert.deepEqual(ensured, [60_000, 360_000])
    assert.ok(kernelFaults.has('vm-legacy'))
    now = 100_000_000
    await wd.tick()
    assert.deepEqual(ensured, [60_000, 360_000], 'fault_retry_sec=0 disables the low-frequency retry')
    health = { ok: true, healthy: true, ready_slots: 1, cli_pid: 1 }
    await wd.tick()
    assert.equal(kernelFaults.has('vm-legacy'), false, 'operator/health recovery still clears the fault')
  } finally {
    kernelFaults.delete('vm-legacy')
  }
})

test('watchdog does not restart a live crag slot', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-wd-crag-'))
  const home = path.join(root, 'vms', 'vm-crag', 'cli-home')
  const run = path.join(root, 'vms', 'vm-crag', 'run')
  fs.mkdirSync(home, { recursive: true })
  fs.mkdirSync(run, { recursive: true })
  fs.writeFileSync(path.join(run, 'kernel.json'), JSON.stringify({ dataplane: 'crag' }))
  const ensured = []
  const wd = createKernelWatchdog({
    observeRuntime: async () => ({ state: 'running' }),
    listTargets: () => [{ id: 'vm-crag', inference_engine: 'rust' }],
    homeDirFor: () => home,
    health: async () => ({ ok: true, engine: 'rust', ready_slots: 0, cli_pid: 0 }),
    ensure: async (exec) => {
      ensured.push(exec.vmId)
      return { ok: true }
    },
  })
  await wd.tick()
  assert.deepEqual(ensured, [])
  fs.rmSync(root, { recursive: true, force: true })
})

test('inherited rust slot reaches the restart ladder after CLI budget is spent', async () => {
  const ensured = []
  const faults = []
  let now = 0
  const wd = createKernelWatchdog({
    observeRuntime: async () => ({ state: 'running' }),
    now: () => now,
    getRouting: () => ({ inference: { engine: 'rust' } }),
    listTargets: () => [{ id: 'vm-inherit' }],
    homeDirFor: () => '/tmp/vm-inherit',
    health: async () => ({
      ok: true,
      healthy: false,
      unhealthy_reason: 'native cli stdout closed',
    }),
    ensure: async (exec) => {
      ensured.push(exec.vmId)
      return { ok: true }
    },
    onFault: (vm, reason) => faults.push([vm.id, reason]),
  })
  try {
    await wd.tick()
    assert.deepEqual(ensured, [], 'first restart waits out the initial backoff')
    now = 60_000
    await wd.tick()
    assert.deepEqual(ensured, ['vm-inherit'])
    now = 360_000
    await wd.tick()
    assert.deepEqual(ensured, ['vm-inherit', 'vm-inherit'])
    now = 1_260_000
    await wd.tick()
    assert.deepEqual(ensured, ['vm-inherit', 'vm-inherit', 'vm-inherit'])
    now = 1_280_000
    await wd.tick()
    assert.deepEqual(ensured, ['vm-inherit', 'vm-inherit', 'vm-inherit'], 'budget spent: no fourth restart')
    assert.equal(faults.length, 1)
    assert.match(faults[0][1], /3 recovery attempts: native cli stdout closed/)
    assert.ok(kernelFaults.has('vm-inherit'))
  } finally {
    kernelFaults.delete('vm-inherit')
  }
})

test('watchdog rereads routing each tick; Codex stays out of the restart path', async () => {
  const probed = []
  let routingCalls = 0
  let routing = { inference: { engine: 'rust' } }
  const wd = createKernelWatchdog({
    observeRuntime: async () => ({ state: 'running' }),
    getRouting: () => {
      routingCalls += 1
      return routing
    },
    listTargets: () => [{ id: 'vm-inherit' }, { id: 'gpt-01', platform: 'openai' }],
    health: async (exec) => {
      probed.push(exec.vmId)
      return { ok: true, healthy: true, ready_slots: 1, cli_pid: 1 }
    },
    ensure: async () => ({ ok: true }),
  })
  await wd.tick()
  assert.deepEqual(probed, ['vm-inherit'])
  assert.equal(routingCalls, 1)
  probed.length = 0
  // Historical go aliases to rust; inherited Claude slots stay kernel-watchdog targets.
  routing = { inference: { engine: 'go' } }
  await wd.tick()
  assert.deepEqual(probed, ['vm-inherit'])
  assert.equal(routingCalls, 2)
})

test('a missing container is booted, not just kernel-restarted, inside the same budget', async () => {
  let now = 0
  const revived = []
  const wd = createKernelWatchdog({
    observeRuntime: async () => ({ state: 'missing' }),
    listTargets: () => [
      { id: 'vm-gone', status: 'running', inference_engine: 'rust' },
      { id: 'vm-planned', status: 'planned', inference_engine: 'rust' },
    ],
    health: async () => null,
    ensure: async () => ({ ok: false, reason: 'container_unavailable', error: 'No such container' }),
    revive: async (vm) => {
      revived.push(vm.id)
      return { ok: true }
    },
    now: () => now,
  })
  await wd.tick()
  assert.deepEqual(revived, [], 'the first boot waits for the first backoff like any restart')
  now = 60_000
  await wd.tick()
  assert.deepEqual(revived, ['vm-gone'], 'only a running-intent slot is booted')
  assert.equal(wd.restartsInWindow('vm-gone'), 1)
})

test('a held slot is left alone; reset gives a faulted slot a fresh budget', async () => {
  let now = 0
  const probed = []
  const bridged = []
  const wd = createKernelWatchdog({
    observeRuntime: async () => ({ state: 'running' }),
    config: { restart_backoff_sec: [60] },
    listTargets: () => [
      { id: 'vm-held', inference_engine: 'rust' },
      { id: 'vm-loop', inference_engine: 'rust' },
    ],
    health: async (exec) => {
      probed.push(exec.vmId)
      return null
    },
    ensure: async () => ({ ok: true }),
    healBridges: async (vms) => bridged.push(vms.map((vm) => vm.id)),
    now: () => now,
  })
  try {
    wd.hold('vm-held')
    for (const at of [0, 60_000, 120_000]) {
      now = at
      await wd.tick()
      await new Promise((resolve) => setImmediate(resolve))
    }
    assert.equal(probed.includes('vm-held'), false)
    assert.deepEqual(bridged[0], ['vm-loop'], 'bridge heal skips a held slot too')
    assert.ok(kernelFaults.has('vm-loop'), 'one restart spent: faulted')
    assert.deepEqual(wd.reset('vm-loop'), { faulted: true })
    assert.equal(kernelFaults.has('vm-loop'), false)
    assert.equal(wd.restartsInWindow('vm-loop'), 0)
    wd.release('vm-held')
    probed.length = 0
    await wd.tick()
    assert.deepEqual(probed, ['vm-held', 'vm-loop'])
  } finally {
    kernelFaults.delete('vm-loop')
  }
})

function deferred() {
  let resolve
  const promise = new Promise((r) => {
    resolve = r
  })
  return { promise, resolve }
}

test('a hold taken while the health probe is pending stops the restart and the boot', async () => {
  const probe = deferred()
  const actions = []
  const wd = createKernelWatchdog({
    observeRuntime: async () => ({ state: 'running' }),
    config: { restart_backoff_sec: [10] },
    listTargets: () => [{ id: 'vm-race', status: 'running', inference_engine: 'rust' }],
    health: () => probe.promise,
    ensure: async () => {
      actions.push('ensure')
      return { ok: false, reason: 'container_unavailable' }
    },
    revive: async () => {
      actions.push('revive')
      return { ok: true }
    },
    now: () => 60_000,
  })
  const ticking = wd.tick()
  await new Promise((resolve) => setImmediate(resolve))
  const drained = wd.hold('vm-race')
  probe.resolve(null)
  await ticking
  await drained
  assert.deepEqual(actions, [], 'the operator cycle owns the slot once held')
})

test('hold waits for a restart already in flight, and the boot after it is skipped', async () => {
  const restart = deferred()
  const actions = []
  let at = 0
  const wd = createKernelWatchdog({
    observeRuntime: async () => ({ state: 'running' }),
    config: { restart_backoff_sec: [10] },
    listTargets: () => [{ id: 'vm-busy', status: 'running', inference_engine: 'rust' }],
    health: async () => null,
    ensure: async () => {
      actions.push('ensure:start')
      await restart.promise
      actions.push('ensure:end')
      return { ok: false, reason: 'container_unavailable' }
    },
    revive: async () => {
      actions.push('revive')
      return { ok: true }
    },
    now: () => at,
  })
  await wd.tick()
  at = 10_000
  const ticking = wd.tick()
  await new Promise((resolve) => setImmediate(resolve))
  assert.deepEqual(actions, ['ensure:start'])
  let settled = false
  const drained = wd.hold('vm-busy').then(() => {
    settled = true
  })
  await new Promise((resolve) => setImmediate(resolve))
  assert.equal(settled, false, 'hold does not return while a restart is still running')
  restart.resolve()
  await drained
  await ticking
  assert.deepEqual(actions, ['ensure:start', 'ensure:end'], 'no boot once the slot is held')
})

test('watchdog reloads a kernel only when its live slot count is off; a stale file is just rewritten', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-wd-slots-'))
  const homeDirFor = (vm) => path.join(root, 'vms', vm.id, 'cli-home')
  const configOf = (id) => rustKernelPaths({ vmId: id, homeDir: homeDirFor({ id }), vm: { id } }).configPath
  const capacity = { 'vm-file': 20, 'vm-live': 10 }
  const files = { 'vm-file': 10, 'vm-live': 20 }
  for (const [id, n] of Object.entries(files)) {
    fs.mkdirSync(path.dirname(configOf(id)), { recursive: true })
    fs.writeFileSync(configOf(id), JSON.stringify({ slots_per_worker: n }))
  }
  const ensured = []
  const wd = createKernelWatchdog({
    observeRuntime: async () => ({ state: 'running' }),
    listTargets: () => [
      { id: 'vm-file', inference_engine: 'rust' },
      { id: 'vm-live', inference_engine: 'rust' },
    ],
    homeDirFor,
    health: async (exec) => ({ ok: true, healthy: true, ready_slots: 1, cli_pid: 1, capacity: capacity[exec.vmId] }),
    ensure: async (exec) => {
      ensured.push(exec.vmId)
      return { ok: true }
    },
  })
  try {
    await wd.tick()
    assert.deepEqual(ensured, ['vm-live'], 'only the kernel running another count is reloaded')
    assert.equal(JSON.parse(fs.readFileSync(configOf('vm-file'), 'utf8')).slots_per_worker, 20)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

// A control-plane restart can kill a withSlotMaintenance cutover mid-flight and
// leak its slot-runtime: hold; a healthy kernel plus a stale hold means the
// operation is gone and the slot must return to scheduling on its own.
function staleHoldFixture(root, id, holdAgeMs, tag) {
  fs.mkdirSync(path.join(root, 'vms', id, 'cli-home'), { recursive: true })
  const vmFile = path.join(root, 'vms', `${id}.json`)
  fs.writeFileSync(
    vmFile,
    JSON.stringify({
      id,
      status: 'running',
      schedulable: false,
      schedule_hold: { reason: 'maintenance', detail: { tag }, at: new Date(Date.now() - holdAgeMs).toISOString() },
    }),
  )
  return vmFile
}

function holdWatchdog(root, id, vmFile, { hold }) {
  return createKernelWatchdog({
    probeVm: (vm) => ({ vmId: vm.id }),
    health: async () => ({ healthy: true, ok: true, ready_slots: 1, closed_slots: 0 }),
    listTargets: () => [
      {
        id,
        inference_engine: 'rust',
        status: 'running',
        schedule_hold: hold
          ? {
              reason: 'maintenance',
              detail: { tag: hold.tag },
              at: new Date(Date.now() - hold.ageMs).toISOString(),
            }
          : undefined,
      },
    ],
    homeDirFor: () => path.join(root, 'vms', id, 'cli-home'),
    config: { restart_backoff_sec: [60], restart_window_sec: 3600 },
  })
}

test('a healthy kernel lifts a stale slot-runtime maintenance hold', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-wd-stalehold-'))
  try {
    const vmFile = staleHoldFixture(root, 'vm-held', 11 * 60_000, 'slot-runtime:abc')
    const wd = holdWatchdog(root, 'vm-held', vmFile, {
      hold: { tag: 'slot-runtime:abc', ageMs: 11 * 60_000 },
    })
    await wd.tick()
    const after = JSON.parse(fs.readFileSync(vmFile, 'utf8'))
    assert.equal(after.schedule_hold, undefined)
    assert.equal(after.schedulable, true)
    wd.stop?.()
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('a fresh slot-runtime maintenance hold is left alone (cutover may still be running)', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-wd-freshhold-'))
  try {
    const vmFile = staleHoldFixture(root, 'vm-fresh', 30_000, 'slot-runtime:abc')
    const wd = holdWatchdog(root, 'vm-fresh', vmFile, {
      hold: { tag: 'slot-runtime:abc', ageMs: 30_000 },
    })
    await wd.tick()
    const after = JSON.parse(fs.readFileSync(vmFile, 'utf8'))
    assert.equal(after.schedule_hold?.reason, 'maintenance')
    assert.equal(after.schedulable, false)
    wd.stop?.()
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('stale holds from other owners (migration, kernel install) are never lifted', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-wd-otherhold-'))
  try {
    const vmFile = staleHoldFixture(root, 'vm-mig', 11 * 60_000, 'migration:job-1')
    const wd = holdWatchdog(root, 'vm-mig', vmFile, {
      hold: { tag: 'migration:job-1', ageMs: 11 * 60_000 },
    })
    await wd.tick()
    const after = JSON.parse(fs.readFileSync(vmFile, 'utf8'))
    assert.equal(after.schedule_hold?.detail?.tag, 'migration:job-1')
    assert.equal(after.schedulable, false)
    wd.stop?.()
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('stale-hold lift is pinned to the observed tag: a newer cutover keeps its hold', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-wd-newtag-'))
  try {
    const vmFile = staleHoldFixture(root, 'vm-race', 11 * 60_000, 'slot-runtime:new')
    const lifted = clearStaleRuntimeMaintenanceHold(root, 'vm-race', {
      tag: 'slot-runtime:old',
      minAgeMs: 10 * 60_000,
    })
    assert.equal(lifted, false)
    assert.equal(JSON.parse(fs.readFileSync(vmFile, 'utf8')).schedule_hold?.detail?.tag, 'slot-runtime:new')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('a repeat silent-timeout trip stays faulted on a healthy kernel until its hold runs out', async () => {
  const { vmTimeoutTracker, TIMEOUT_FAULT_PREFIX } = await import('../../src/lib/pool/failover-runner.mjs')
  vmTimeoutTracker.reset()
  let now = 1_000_000
  const wd = createKernelWatchdog({
    observeRuntime: async () => ({ state: 'running' }),
    listTargets: () => [{ id: 'vm-hang', inference_engine: 'rust' }],
    homeDirFor: () => '/tmp/vm-hang',
    health: async () => ({ ok: true, healthy: true, ready_slots: 2, cli_pid: 7 }),
    ensure: async () => ({ ok: true }),
    now: () => now,
  })
  const trip = () => {
    vmTimeoutTracker.recordTrip('vm-hang', now)
    kernelFaults.set('vm-hang', `${TIMEOUT_FAULT_PREFIX} VM vm-hang had 3 consecutive silent inference timeouts`)
  }
  try {
    trip()
    await wd.tick()
    assert.equal(kernelFaults.has('vm-hang'), false, 'a first trip clears on the next healthy tick')
    now += 20 * 60_000
    trip()
    await wd.tick()
    assert.ok(kernelFaults.has('vm-hang'), 'a repeat trip within 2h is held')
    now += 14 * 60_000
    await wd.tick()
    assert.ok(kernelFaults.has('vm-hang'), 'still held inside 15 minutes')
    now += 2 * 60_000
    await wd.tick()
    assert.equal(kernelFaults.has('vm-hang'), false, 'the hold runs out and health clears it')
    trip()
    assert.equal(vmTimeoutTracker.faultHoldUntil('vm-hang', now), now + 30 * 60_000, 'third trip doubles the hold')
    kernelFaults.set('vm-hang', 'kernel unhealthy after 2 recovery attempts: x')
    await wd.tick()
    assert.equal(kernelFaults.has('vm-hang'), false, 'other faults still clear on health')
  } finally {
    kernelFaults.delete('vm-hang')
    vmTimeoutTracker.reset()
  }
})

test('watchdog detects principal_identity_drift on a live idle kernel and force-restarts it', async () => {
  const lockedUuid = '8be755aa-455e-494a-95fc-5e61c5c2c7d9'
  const expectedUuid = '0838af1d-a390-4ac7-87df-f3b91e67bbf5'
  assert.equal(
    rustKernelPrincipalDrifted(
      { claude: { account_uuid: expectedUuid } },
      { ok: true, healthy: true, ready_slots: 2, principal_account_uuid: lockedUuid },
    ),
    true,
  )
  assert.equal(
    rustKernelPrincipalDrifted(
      { claude: { account_uuid: expectedUuid } },
      { ok: true, healthy: true, ready_slots: 2, principal_account_uuid: expectedUuid.toUpperCase() },
    ),
    false,
  )

  let now = 1_000_000
  let active = 1
  const ensured = []
  const wd = createKernelWatchdog({
    config: { restart_backoff_sec: [60, 300], restart_window_sec: 3600 },
    observeRuntime: async () => ({ state: 'running' }),
    listTargets: () => [
      {
        id: 'vm-drift',
        status: 'running',
        inference_engine: 'rust',
        claude: { account_uuid: expectedUuid },
      },
    ],
    homeDirFor: () => '/tmp/vm-drift',
    health: async () => ({
      ok: true,
      healthy: true,
      ready_slots: 2,
      cli_pid: 594,
      active,
      principal_account_uuid: lockedUuid,
    }),
    ensure: async (exec, opts) => {
      ensured.push({ vmId: exec.vmId, force: opts?.force === true })
      return { ok: true }
    },
    now: () => now,
  })
  try {
    // Busy kernel: do not interrupt in-flight inference.
    await wd.tick()
    assert.equal(ensured.length, 0)

    // Idle kernel: first tick arms backoff, after backoff expires it force-restarts.
    active = 0
    await wd.tick()
    assert.equal(ensured.length, 0)
    now += 61_000
    await wd.tick()
    assert.deepEqual(ensured, [{ vmId: 'vm-drift', force: true }])
  } finally {
    kernelFaults.delete('vm-drift')
  }
})

test('owner-keyed watchdog holds stay active until every concurrent owner releases', async () => {
  let now = 1_000_000
  const probed = []
  const ensured = []
  const wd = createKernelWatchdog({
    config: { restart_backoff_sec: [60, 300], restart_window_sec: 3600 },
    observeRuntime: async () => ({ state: 'running' }),
    listTargets: () => [{ id: 'vm-shared-hold', status: 'running', inference_engine: 'rust' }],
    homeDirFor: () => '/tmp/vm-shared-hold',
    health: async (exec) => {
      probed.push(exec.vmId)
      return { ok: false, healthy: false, error: 'down' }
    },
    ensure: async (exec) => {
      ensured.push(exec.vmId)
      return { ok: true }
    },
    now: () => now,
  })
  try {
    await wd.hold('vm-shared-hold', 'op-safety')
    await wd.hold('vm-shared-hold', 'op-maintenance')
    assert.equal(wd.isHeld('vm-shared-hold'), true)

    wd.release('vm-shared-hold', 'op-maintenance')
    assert.equal(wd.isHeld('vm-shared-hold'), true)
    await wd.tick()
    now += 61_000
    await wd.tick()
    assert.deepEqual(probed, [])
    assert.deepEqual(ensured, [])

    wd.release('vm-shared-hold', 'op-safety')
    assert.equal(wd.isHeld('vm-shared-hold'), false)
    await wd.tick()
    assert.deepEqual(probed, ['vm-shared-hold'])
    now += 61_000
    await wd.tick()
    assert.deepEqual(ensured, ['vm-shared-hold'])
  } finally {
    kernelFaults.delete('vm-shared-hold')
  }
})
