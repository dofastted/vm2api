import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  configureSlotCapacity,
  effectiveSlotCount,
  NATIVE_MULTISESSION_TIER_SPECS,
  nextMemoryOption,
  normalizeSlotCapacityConfig,
  planSlots,
  resolveNativeMultisessionCapacity,
  resourcesForSlots,
  slotCapacityTarget,
  slotCreationLimits,
  slotPlanOf,
  slotsForLimits,
} from '../../src/lib/vm/slot-capacity.mjs'
import { expectedKernelSlots, wrapSlotCount } from '../../src/lib/transport/rust-kernel-supervisor.mjs'
import { cragSlotProfileEnvArgs, dockerSlotResourceArgs } from '../../src/lib/vm/vm-runtime.mjs'
import { isNativeMultisessionSlot, resolveSlotShmProfile } from '../../src/lib/vm/slot-engine.mjs'

const pro = (machine = {}) => ({ id: 'cf-pro', machine, claude: { rate_limit_tier: 'default_claude_ai' } })
const max5 = (machine = {}) => ({ id: 'cf-max5', machine, claude: { rate_limit_tier: 'default_claude_max_5x' } })
const max20 = (machine = {}) => ({ id: 'cf-max20', machine, claude: { rate_limit_tier: 'default_claude_max_20x' } })

test.beforeEach(() => configureSlotCapacity())

test('plan comes from the OAuth rate-limit tier, then the scheduling tier', () => {
  assert.equal(slotPlanOf(pro()), 'pro')
  assert.equal(slotPlanOf(max5()), 'max_5x')
  assert.equal(slotPlanOf(max20()), 'max_20x')
  assert.equal(slotPlanOf({ claude: { account_tier: 'max' } }), 'max_5x')
  assert.equal(slotPlanOf({ account_tier: 'pro' }), 'pro')
  assert.equal(slotPlanOf({}), 'default')
})

test('default plans fill their memory step: Pro 5 in 2g, Max 5x 12 in 4g, Max 20x 20 in 8g', () => {
  assert.equal(planSlots(pro()), 5)
  assert.equal(planSlots(max5()), 12)
  assert.equal(planSlots(max20()), 20)
  assert.equal(planSlots({}), 5)
  assert.deepEqual(resourcesForSlots(5), { slots: 5, memory: '2g', memoryMiB: 2048, pids: 448 })
  assert.deepEqual(resourcesForSlots(12), { slots: 12, memory: '4g', memoryMiB: 4096, pids: 896 })
  assert.deepEqual(resourcesForSlots(20), { slots: 20, memory: '8g', memoryMiB: 8192, pids: 1408 })
  // One more session would need the next step.
  assert.equal(resourcesForSlots(6).memory, '4g')
  assert.equal(resourcesForSlots(13).memory, '8g')
})

test('effective slots are the plan target clamped to what the recorded limits hold', () => {
  // The pre-capacity default: 512m and 256 pids hold no full session, so one slot.
  assert.equal(effectiveSlotCount(pro({ memory: '512m' })), 1)
  assert.equal(effectiveSlotCount(pro({ memory: '1g', pids_limit: 448 })), 2)
  assert.equal(effectiveSlotCount(pro({ memory: '2g', pids_limit: 448 })), 5)
  // More room than the plan needs does not raise the slot count above the plan.
  assert.equal(effectiveSlotCount(pro({ memory: '16g', pids_limit: 4096 })), 5)
  // pids bind as well as memory.
  assert.equal(effectiveSlotCount(max5({ memory: '8g', pids_limit: 256 })), 2)
  assert.equal(effectiveSlotCount(max5({ memory: '4g', pids_limit: 896 })), 12)
  assert.equal(wrapSlotCount(max5({ memory: '4g', pids_limit: 896 })), 12)
  assert.equal(wrapSlotCount(max20({ memory: '8g', pids_limit: 1408 })), 20)
  assert.equal(slotsForLimits({ memoryMiB: 256, pids: 128 }), 0)
})

test('KVM slots are not clamped by the Docker pids limit, only by guest memory', () => {
  const kvm = (vm) => ({ ...vm, runtime: { type: 'kvm' } })
  const routing = { inference: { session_slots: 5 } }
  // No machine.pids_limit is ever recorded for KVM: the 256 fallback must not cap the guest at 2.
  assert.equal(effectiveSlotCount(kvm(max5({ memory: '4g' })), routing), 5)
  assert.equal(wrapSlotCount(kvm(max5({ memory: '4g' })), routing), 5)
  assert.equal(effectiveSlotCount(kvm(max5({ memory: '4g' }))), 12)
  // Guest memory still bounds it: (2048 − 256) / 320 → 5.
  assert.equal(effectiveSlotCount(kvm(max20({ memory: '2g' }))), 5)
  // Docker slots keep the pids clamp until the reconciler records a raise.
  assert.equal(effectiveSlotCount(max5({ memory: '4g' }), routing), 2)
  assert.equal(effectiveSlotCount(max5({ memory: '4g', pids_limit: 896 }), routing), 5)
})

test('disabled capacity keeps the legacy fixed 20 slots and recorded limits', () => {
  configureSlotCapacity({ enabled: false })
  assert.equal(effectiveSlotCount(pro({ memory: '512m' })), 20)
  assert.deepEqual(slotCreationLimits(pro({ memory: '512m' })), { memory: '512m', pids: 256 })
})

test('routing.slot_capacity overrides plans and per-session costs', () => {
  const routing = { slot_capacity: { plans: { pro: 4 }, per_session_mib: 512, base_mib: 512 } }
  assert.equal(planSlots(pro(), routing), 4)
  // 512 + 4×512 = 2560 MiB → 4g option.
  assert.equal(resourcesForSlots(4, routing).memory, '4g')
  const cfg = normalizeSlotCapacityConfig({ plans: { pro: 99, max_5x: 0 }, host_memory_ratio: 5 })
  assert.equal(cfg.plans.pro, 20)
  assert.equal(cfg.plans.max_5x, 1)
  assert.equal(cfg.host_memory_ratio, 3)
  assert.equal(normalizeSlotCapacityConfig({ host_memory_ratio: 1.6 }).host_memory_ratio, 1.6)
  assert.equal(normalizeSlotCapacityConfig({ host_memory_ratio: 0.1 }).host_memory_ratio, 0.3)
})

test('new containers start at least at the plan target; codex slots keep their spec', () => {
  assert.deepEqual(slotCreationLimits(pro({ memory: '512m' })), { memory: '2g', pids: 448 })
  assert.deepEqual(slotCreationLimits(pro({ memory: '16g', pids_limit: 2048 })), { memory: '16g', pids: 2048 })
  assert.deepEqual(slotCreationLimits({ ...pro({ memory: '1g' }), platform: 'openai' }), { memory: '1g', pids: 256 })
})

test('nextMemoryOption steps through the standard options', () => {
  assert.equal(nextMemoryOption('4g'), '8g')
  assert.equal(nextMemoryOption('512m'), '1g')
  assert.equal(nextMemoryOption('16g'), null)
})

test('a kernel start sizes from the current record, not the exec snapshot', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-cap-root-'))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  const record = max5({ memory: '4g', pids_limit: 896 })
  fs.writeFileSync(path.join(root, 'vms', `${record.id}.json`), JSON.stringify(record))
  // The snapshot predates the raise: 512m would size the kernel to 1 slot.
  const exec = { vmId: record.id, vm: max5({ memory: '512m' }), homeDir: path.join(root, 'vms', record.id, 'cli-home') }
  assert.equal(expectedKernelSlots(exec), 12)
  // No record on disk: fall back to the snapshot.
  assert.equal(expectedKernelSlots({ vm: max5({ memory: '512m' }) }), 1)
  fs.rmSync(root, { recursive: true, force: true })
})

test('a seat count set on the VM sizes the container, not the plan table', () => {
  const seats = (n, machine = {}) => ({ ...pro(machine), policy: { sessionSlots: n, sessionSlotsOverride: true } })
  // Pro plan would ask for 5 seats (2g); the operator set 2 / 1 → 1g fits.
  assert.equal(planSlots(seats(2)), 2)
  assert.equal(planSlots(seats(1)), 1)
  assert.deepEqual(slotCreationLimits(seats(2, { memory: '1g' })), { memory: '1g', pids: 256 })
  assert.equal(slotCreationLimits(seats(1, { memory: '512m' })).memory, '1g')
  // An explicit override may also ask for more than the plan.
  const max = { ...max5(), policy: { sessionSlots: 5, sessionSlotsOverride: true } }
  assert.equal(planSlots(max), 5)
})

test('without a VM override the global seat setting caps the plan target', () => {
  const routing = { inference: { session_slots: 3 } }
  assert.equal(planSlots(max5(), routing), 3)
  assert.equal(planSlots(pro(), { inference: { session_slots: 8 } }), 5)
  // A VM that follows the global value is not treated as an override.
  const following = { ...pro(), policy: { sessionSlots: 2, sessionSlotsOverride: false } }
  assert.equal(planSlots(following, routing), 3)
})

test('CRAG v2 defaults to native_multisession 1g/2g/3g tiers with soft memory.high while explicit co_located_256m opts back into 256m', () => {
  // Default CRAG v2 slots start in native_multisession with plan-tiered 1g/2g/3g ceilings.
  const msPro = {
    ...pro({ memory: '256m', pids_limit: 256 }),
    dataplane: 'crag',
    runtime: { capabilities: ['headless_claude_bridge_v1'], transport: 'native_shm' },
  }
  const msMax5 = { ...max5({ memory: '512m' }), dataplane: 'crag' }
  const msMax20 = { ...max20({ memory: '512m' }), dataplane: 'crag' }
  const msOverride = {
    ...pro({ memory: '512m' }),
    dataplane: 'crag',
    native_multisession_memory: '2g',
  }

  assert.equal(resolveSlotShmProfile(msPro), 'native_multisession')
  assert.equal(isNativeMultisessionSlot(msPro), true)
  assert.equal(resolveSlotShmProfile(msMax5), 'native_multisession')
  assert.equal(resolveSlotShmProfile(msMax20), 'native_multisession')

  // Explicit co_located_256m / native_multisession: false opts cleanly back into 256m.
  const optOutProfile = { ...msPro, shm_profile: 'co_located_256m' }
  const optOutFlag = { ...msPro, native_multisession: false }
  for (const optedOut of [optOutProfile, optOutFlag]) {
    assert.equal(resolveSlotShmProfile(optedOut), 'co_located_256m')
    assert.equal(isNativeMultisessionSlot(optedOut), false)
    assert.deepEqual(slotCreationLimits(optedOut), { memory: '256m', pids: 256 })
    assert.deepEqual(cragSlotProfileEnvArgs(optedOut), [])
    assert.equal(dockerSlotResourceArgs(optedOut).includes('--memory-reservation'), false)
  }

  assert.deepEqual(resolveNativeMultisessionCapacity(msPro), {
    shmProfile: 'native_multisession',
    plan: 'pro',
    slots: 20,
    ...NATIVE_MULTISESSION_TIER_SPECS['1g'],
  })
  assert.deepEqual(slotCapacityTarget(msPro), {
    shmProfile: 'native_multisession',
    plan: 'pro',
    slots: 20,
    memory: '1g',
    memoryMiB: 1024,
    memoryHighMiB: 850,
    memoryHigh: '850m',
    defaultWorkers: 4,
    maxWorkers: 6,
    pids: 512,
  })
  assert.deepEqual(slotCreationLimits(msPro), {
    memory: '1g',
    pids: 512,
    memoryHighMiB: 850,
    memoryHigh: '850m',
    shmProfile: 'native_multisession',
  })
  assert.deepEqual(slotCreationLimits(msMax5), {
    memory: '2g',
    pids: 1024,
    memoryHighMiB: 1700,
    memoryHigh: '1700m',
    shmProfile: 'native_multisession',
  })
  assert.deepEqual(slotCreationLimits(msMax20), {
    memory: '3g',
    pids: 1536,
    memoryHighMiB: 2550,
    memoryHigh: '2550m',
    shmProfile: 'native_multisession',
  })
  assert.deepEqual(slotCreationLimits(msOverride), {
    memory: '2g',
    pids: 1024,
    memoryHighMiB: 1700,
    memoryHigh: '1700m',
    shmProfile: 'native_multisession',
  })
  assert.equal(effectiveSlotCount({ ...msMax20, machine: { memory: '3g', pids_limit: 1536 } }), 20)
  assert.equal(effectiveSlotCount(msMax5), 12)
  assert.equal(effectiveSlotCount(msPro), 5)

  assert.deepEqual(dockerSlotResourceArgs(msMax20), [
    '--memory',
    '3g',
    '--memory-swap',
    '3g',
    '--memory-reservation',
    '2550m',
    '--pids-limit',
    '1536',
  ])
  assert.deepEqual(cragSlotProfileEnvArgs(msMax20), [
    '-e',
    'CRAG_SHM_PROFILE=native_multisession',
    '-e',
    'CRAG_MEMORY_HIGH_MIB=2550',
  ])
})
