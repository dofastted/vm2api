import type { ClusterApiNode } from '@/types/panel-cluster'
import type { Vm } from '@/types/panel-vm'
import { describe, expect, it, vi } from 'vitest'
import { geminiSlot } from './gemini-slot'
import {
  batchConfirmPhrase,
  matchesBatchConfirmPhrase,
  nodeGoneMapForTargets,
  orderBatchDeleteTargets,
  partitionBatchTargets,
  planBatchDeleteActiveVm,
  quickSelectIds,
  runVmBatchOperation,
  summarizeBatchOutcomes,
  type VmBatchExecutor,
} from './vm-batch-model'
import {
  batchActionPermissions,
  canUseVmBatch,
  toggleRangeSelection,
} from './vm-batch-selection'

function makeGemini(
  id: string,
  over: Partial<NonNullable<Vm['gemini']>> = {}
): Vm {
  return geminiSlot({
    id,
    name: `Gemini ${id}`,
    proxy_id: 'px-1',
    auth_state: 'authorized',
    auth_method: 'oauth',
    runtime_ready: true,
    billing_ready: true,
    kernel_version: '0.4.9',
    created_at: null,
    updated_at: null,
    models_discovered: true,
    models: ['gemini-2.5-pro'],
    account: null,
    ...over,
  })
}

describe('VM batch permissions', () => {
  it('aligns role capabilities with backend panel-acl', () => {
    expect(batchActionPermissions('admin')).toEqual({
      recover: true,
      schedule: true,
      reset: true,
      delete: true,
    })
    expect(batchActionPermissions('super')).toEqual({
      recover: true,
      schedule: true,
      reset: false,
      delete: false,
    })
    expect(batchActionPermissions('user')).toEqual({
      recover: true,
      schedule: true,
      reset: false,
      delete: false,
    })
    expect(canUseVmBatch('admin')).toBe(true)
    expect(canUseVmBatch('super')).toBe(true)
    expect(canUseVmBatch('user')).toBe(true)
    expect(canUseVmBatch(undefined)).toBe(false)
  })
})

describe('partitionBatchTargets & quickSelectIds', () => {
  const healthy: Vm = { id: 'vm-ok', has_token: true, schedule_state: 'on' }
  const off: Vm = {
    id: 'vm-off',
    has_token: true,
    schedulable: false,
    schedule_state: 'off',
  }
  const cooled: Vm = {
    id: 'vm-cool',
    has_token: true,
    schedule_state: 'on',
    cooldown_until: Date.now() + 60_000,
    cooldown_reason: 'rate_limit',
  }
  const dead: Vm = {
    id: 'vm-dead',
    has_token: false,
    schedule_state: 'unschedulable',
    unschedulable_reason: 'oauth_revoked',
  }
  const gemRestricted = makeGemini('gem-r', {
    account_health: { status: 'available' },
    availability_state: 'available',
    schedule_state: 'on',
    schedulable: true,
    restricted: true,
    restriction: { reason: 'cooldown', text: '冷却中', until: null },
    circuit: {
      state: 'open',
      failures: 3,
      threshold: 3,
      open_ms: 60_000,
      open_until: null,
    },
  })
  const gemDisabled = makeGemini('gem-dis', { auth_state: 'disabled' })
  const gemReauth = makeGemini('gem-reauth', {
    auth_state: 'reauth_required',
    account_health: { status: 'reauth_required', reason: 'invalid_grant' },
    availability_state: 'unavailable',
    schedule_state: 'unschedulable',
    schedulable: false,
  })
  const all = [
    healthy,
    off,
    cooled,
    dead,
    gemRestricted,
    gemDisabled,
    gemReauth,
  ]

  it('partitions targets per action and skips unsupported slots', () => {
    expect(
      partitionBatchTargets('recover', all).eligible.map((v) => v.id)
    ).toEqual(['vm-cool', 'gem-r'])
    expect(
      partitionBatchTargets('enable', all).eligible.map((v) => v.id)
    ).toEqual(['vm-off', 'vm-dead', 'gem-reauth'])
    expect(
      partitionBatchTargets('disable', all).eligible.map((v) => v.id)
    ).toEqual(['vm-ok', 'vm-cool', 'gem-r'])
    expect(
      partitionBatchTargets('reset', all).eligible.map((v) => v.id)
    ).toEqual(['vm-ok', 'vm-off', 'vm-cool', 'vm-dead'])
    expect(partitionBatchTargets('reset', all).skipped).toHaveLength(3)
    expect(
      partitionBatchTargets('delete', all).eligible.map((v) => v.id)
    ).toHaveLength(all.length)
  })

  it('computes restricted and dead quick-select IDs', () => {
    expect(quickSelectIds(all, 'restricted')).toEqual(['vm-cool', 'gem-r'])
    expect(quickSelectIds(all, 'dead')).toEqual(['vm-dead', 'gem-reauth'])
  })
})

describe('planBatchDeleteActiveVm & ordering', () => {
  const active: Vm = {
    id: 'vm-01',
    active: true,
    has_token: true,
    status: 'running',
    schedule_state: 'on',
  }
  const alsoDeleting: Vm = {
    id: 'vm-02',
    has_token: true,
    status: 'running',
    schedule_state: 'on',
  }
  const survivor: Vm = {
    id: 'vm-03',
    has_token: true,
    status: 'running',
    schedule_state: 'on',
  }
  const deadSurvivor: Vm = {
    id: 'vm-04',
    has_token: false,
    schedulable: false,
    status: 'stopped',
  }

  it('returns normal when active VM is not in targets', () => {
    expect(
      planBatchDeleteActiveVm([alsoDeleting], [active, alsoDeleting, survivor])
    ).toEqual({ kind: 'normal' })
  })

  it('never chooses another target being deleted as the active replacement', () => {
    const plan = planBatchDeleteActiveVm(
      [active, alsoDeleting],
      [active, alsoDeleting, survivor]
    )
    expect(plan).toEqual({
      kind: 'switch',
      activeVm: active,
      replacement: survivor,
    })
  })

  it('blocks deletion when remaining normal VMs have no usable replacement', () => {
    const plan = planBatchDeleteActiveVm(
      [active, alsoDeleting],
      [active, alsoDeleting, deadSurvivor]
    )
    expect(plan).toEqual({ kind: 'blocked', activeVm: active })
  })

  it('allows sole_active when deleting every normal VM and orders active VM last', () => {
    const gem = makeGemini('gem-1')
    const targets = [active, alsoDeleting, gem]
    const plan = planBatchDeleteActiveVm(targets, [active, alsoDeleting])
    expect(plan).toEqual({ kind: 'sole_active', activeVm: active })
    expect(orderBatchDeleteTargets(targets, plan).map((v) => v.id)).toEqual([
      'vm-02',
      'gem-1',
      'vm-01',
    ])
  })
})

describe('nodeGoneMapForTargets, range selection & confirmation phrase', () => {
  it('flags only normal VMs on offline or missing cluster nodes', () => {
    const nodes = [
      { id: 'n-ok', host: '1.1.1.1', link: { state: 'ready' } },
      { id: 'n-off', host: '2.2.2.2', link: { state: 'offline' } },
    ] as unknown as ClusterApiNode[]
    const targets: Vm[] = [
      { id: 'vm-local' },
      { id: 'vm-online', node_id: 'n-ok' },
      { id: 'vm-offline', node_id: 'n-off' },
      { id: 'vm-missing', node_id: 'n-gone' },
      makeGemini('gem-1'),
    ]
    const map = nodeGoneMapForTargets(targets, nodes)
    expect([...map.entries()]).toEqual([
      ['vm-offline', 'offline'],
      ['vm-missing', 'missing'],
    ])
  })

  it('supports single toggle and Shift+Click range selection', () => {
    const order = ['a', 'b', 'c', 'd', 'e']
    const s1 = toggleRangeSelection(order, new Set(), 'b', null, false)
    expect([...s1]).toEqual(['b'])
    const s2 = toggleRangeSelection(order, s1, 'd', 'b', true)
    expect([...s2]).toEqual(['b', 'c', 'd'])
    const s3 = toggleRangeSelection(order, s2, 'c', 'd', true)
    expect([...s3]).toEqual(['b'])
  })

  it('requires verb + count phrase only for reset and delete', () => {
    expect(batchConfirmPhrase('recover', 3)).toBeNull()
    expect(batchConfirmPhrase('enable', 3)).toBeNull()
    expect(batchConfirmPhrase('reset', 3)).toBe('RESET 3')
    expect(batchConfirmPhrase('delete', 4)).toBe('DELETE 4')
    expect(matchesBatchConfirmPhrase('delete', 4, '  delete   4 ')).toBe(true)
    expect(matchesBatchConfirmPhrase('delete', 4, 'DELETE 3')).toBe(false)
    expect(matchesBatchConfirmPhrase('recover', 4, '')).toBe(true)
  })
})

describe('runVmBatchOperation', () => {
  function baseExecutor(over: Partial<VmBatchExecutor> = {}): VmBatchExecutor {
    return {
      recover: vi.fn(async () => undefined),
      setSchedulable: vi.fn(async () => undefined),
      reset: vi.fn(async () => ({ runtime: { ok: true } })),
      activate: vi.fn(async () => ({})),
      remove: vi.fn(async (vm) => ({ deleted: vm.id })),
      ...over,
    }
  }

  it('runs reset strictly sequentially, captures start warnings, and honors mid-batch stop', async () => {
    let inflight = 0
    let maxInflight = 0
    let stop = false
    const vms: Vm[] = [{ id: 'vm-1' }, { id: 'vm-2' }, { id: 'vm-3' }]
    const executor = baseExecutor({
      reset: vi.fn(async (vm) => {
        inflight += 1
        maxInflight = Math.max(maxInflight, inflight)
        await new Promise((r) => setTimeout(r, 5))
        inflight -= 1
        if (vm.id === 'vm-2') {
          stop = true
          return { runtime: { ok: false } }
        }
        return { runtime: { ok: true } }
      }),
    })

    const res = await runVmBatchOperation({
      action: 'reset',
      targets: vms,
      resetMode: 'keep',
      shouldStop: () => stop,
      executor,
    })

    expect(maxInflight).toBe(1)
    expect(res.outcomes).toEqual([
      { id: 'vm-1', name: undefined, status: 'succeeded', warning: undefined },
      {
        id: 'vm-2',
        name: undefined,
        status: 'succeeded',
        warning: '槽位已重建，但启动失败，当前已停止',
      },
      { id: 'vm-3', name: undefined, status: 'cancelled' },
    ])
    expect(summarizeBatchOutcomes(res.outcomes)).toEqual({
      succeeded: 2,
      warned: 1,
      failed: 0,
      cancelled: 1,
    })
  })

  it('aborts batch delete if switching active VM fails, without deleting anything', async () => {
    const active: Vm = { id: 'vm-1', active: true }
    const other: Vm = { id: 'vm-2' }
    const survivor: Vm = { id: 'vm-3' }
    const executor = baseExecutor({
      activate: vi.fn(async () => {
        throw new Error('slot busy')
      }),
    })

    const res = await runVmBatchOperation({
      action: 'delete',
      targets: [active, other],
      activePlan: { kind: 'switch', activeVm: active, replacement: survivor },
      executor,
    })

    expect(executor.activate).toHaveBeenCalledExactlyOnceWith('vm-3')
    expect(executor.remove).not.toHaveBeenCalled()
    expect(res.outcomes.every((o) => o.status === 'failed')).toBe(true)
    expect(res.outcomes[0].error).toContain('切换活跃槽到 vm-3 失败')
  })

  it('applies force=true only to unreachable-node normal VMs and records delete warnings', async () => {
    const calls: [string, boolean][] = []
    const vms: Vm[] = [
      { id: 'vm-online', node_id: 'n1' },
      { id: 'vm-gone', node_id: 'n2' },
      makeGemini('gem-1'),
    ]
    const executor = baseExecutor({
      remove: vi.fn(async (vm: Vm, force: boolean) => {
        calls.push([vm.id, force])
        if (vm.id === 'vm-gone') {
          return {
            deleted: vm.id,
            remote_teardown: 'skipped' as const,
            reclaim_pending: true,
          }
        }
        return { deleted: vm.id }
      }),
    })

    const res = await runVmBatchOperation({
      action: 'delete',
      targets: vms,
      forceNodeGone: true,
      goneIds: new Set(['vm-gone']),
      executor,
    })

    expect(calls).toEqual([
      ['vm-online', false],
      ['vm-gone', true],
      ['gem-1', false],
    ])
    expect(res.outcomes[1].warning).toContain('CRAG 绑定额度待回收确认')
    expect(res.outcomes[1].warning).toContain('节点不可达')
  })

  it('runs recover with bounded concurrency and continues after partial failure', async () => {
    let inflight = 0
    let maxInflight = 0
    const vms: Vm[] = Array.from({ length: 6 }, (_, i) => ({
      id: `vm-${i + 1}`,
    }))
    const executor = baseExecutor({
      recover: vi.fn(async (vm) => {
        inflight += 1
        maxInflight = Math.max(maxInflight, inflight)
        await new Promise((r) => setTimeout(r, 5))
        inflight -= 1
        if (vm.id === 'vm-3') throw new Error('timeout')
      }),
    })

    const res = await runVmBatchOperation({
      action: 'recover',
      targets: vms,
      executor,
    })

    expect(maxInflight).toBeLessThanOrEqual(3)
    expect(summarizeBatchOutcomes(res.outcomes)).toEqual({
      succeeded: 5,
      warned: 0,
      failed: 1,
      cancelled: 0,
    })
    expect(res.outcomes.find((o) => o.id === 'vm-3')?.error).toBe('timeout')
  })
})
