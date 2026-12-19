import type { PoolProxySnapshot, PoolSeatSnapshot, Vm } from '@/types/panel-vm'
import { describe, expect, it } from 'vitest'
import type { GeminiEnvironment } from '@/features/import/gemini-environments'
import {
  mergeGeminiEnvironmentSeat,
  mergeQuotaVm,
  mergePoolQueue,
  mergeProxyVm,
  mergeSeatVm,
  parseSseFrames,
  patchDashboardVms,
  patchVmList,
  isLiveSeatQueryKey,
} from './use-pool-seat-stream'

describe('seat stream frames', () => {
  it('updates only the reported VM and replaces the Codex window used by the meter', () => {
    const vm = {
      id: 'a',
      codex_usage: { windows: [{ id: '5h', used_percent: 80 }] },
    } as Vm
    const delta = {
      utilization_5h: 0,
      windows: [{ id: '5h', used_percent: 0 }],
    }
    expect(mergeQuotaVm(vm, { b: delta })).toBe(vm)
    const updated = mergeQuotaVm(vm, { a: delta })
    expect(updated.codex_usage?.windows?.[0].used_percent).toBe(0)
    expect(updated.codex_usage?.quota?.utilization_5h).toBe(0)
    expect(vm.codex_usage?.windows?.[0].used_percent).toBe(80)
  })

  it('recognizes the caches the seat stream writes', () => {
    expect(isLiveSeatQueryKey(['panel', 'vms'])).toBe(true)
    expect(isLiveSeatQueryKey(['panel', 'dashboard'])).toBe(true)
    expect(isLiveSeatQueryKey(['panel', 'dashboard', 'extra'])).toBe(true)
    expect(isLiveSeatQueryKey(['panel', 'vm', 'vm-1'])).toBe(true)
    expect(isLiveSeatQueryKey(['panel', 'vm', 'vm-1', 'seed'])).toBe(false)
    expect(isLiveSeatQueryKey(['panel', 'vms', 'create-options'])).toBe(false)
    expect(isLiveSeatQueryKey(['panel', 'usage'])).toBe(false)
  })

  it('keeps a frame split across chunks until its blank line arrives', () => {
    const first = parseSseFrames('event: seats\ndata: {"seats":')
    expect(first.frames).toEqual([])
    const second = parseSseFrames(`${first.rest}{},"ts":1}\n\n: ping\n\n`)
    expect(second.frames).toEqual([
      { event: 'seats', data: '{"seats":{},"ts":1}' },
    ])
    expect(second.rest).toBe('')
  })

  it('treats CRLF line endings like LF', () => {
    const { frames } = parseSseFrames('event: seats\r\ndata: {}\r\n\r\n')
    expect(frames).toEqual([{ event: 'seats', data: '{}' }])
  })

  it('extracts optional SSE id fields for cursor-based streams', () => {
    const { frames, rest } = parseSseFrames(
      'id: 1734567890:7\nevent: log\ndata: {"id":"log_1"}\n\n'
    )
    expect(frames).toEqual([
      { event: 'log', data: '{"id":"log_1"}', id: '1734567890:7' },
    ])
    expect(rest).toBe('')
  })
})

describe('seat snapshot merge', () => {
  const claude = {
    id: 'vm-1',
    seats_max: 2,
    seats_used: 2,
    queue_depth: 3,
    inflight: 1,
    schedule_rank: 1,
    schedule_rank_reason: 'eligible',
  } as Vm
  const codex = { id: 'vm-2', seats_max: null, seats_used: null } as Vm
  const snap = (seats: PoolSeatSnapshot['seats']): PoolSeatSnapshot => ({
    seats,
    global_queue_depth: 0,
    queue_max: 50,
    ts: 1,
  })

  it('zeroes Claude rows absent from the snapshot and leaves Codex rows alone', () => {
    const nextClaude = mergeSeatVm(claude, snap({}))
    const nextCodex = mergeSeatVm(codex, snap({}))
    expect(nextClaude).toMatchObject({
      seats_used: 0,
      seats_max: 2,
      seat_sessions: [],
      queue_depth: 0,
      inflight: 0,
      schedule_rank: null,
      schedule_rank_reason: null,
    })
    expect(nextCodex).toBe(codex)
  })

  it('applies live seat, queue, rank counts and the sessions holding those slots', () => {
    const live = {
      seats_used: 1,
      seats_max: 4,
      queue_depth: 2,
      inflight: 0,
      schedule_rank: 2,
      schedule_rank_reason: 'eligible',
      sessions: [
        {
          index: 0,
          session_id: '01a17519-60b0-7218-9d67-d31c47ceedbc',
          state: 'held',
          inflight: 0,
          held_until: 9,
        },
      ],
    }
    const next = mergeSeatVm(claude, snap({ 'vm-1': live }))
    const { sessions, ...counts } = live
    expect(next).toMatchObject({ ...counts, seat_sessions: sessions })
  })

  it('keeps the row identity when nothing changed', () => {
    const seated = {
      ...claude,
      seat_sessions: [
        {
          index: 0,
          session_id: 'sess-a',
          state: 'active',
          inflight: 1,
          held_until: null,
        },
      ],
    } as Vm
    const live = {
      seats_used: 2,
      seats_max: 2,
      queue_depth: 3,
      inflight: 1,
      schedule_rank: 1,
      schedule_rank_reason: 'eligible',
      sessions: seated.seat_sessions ?? undefined,
    }
    const next = mergeSeatVm(seated, snap({ 'vm-1': live }))
    expect(next).toBe(seated)
  })

  it('updates the root even when only its child counts or limit change', () => {
    const session = {
      index: 0,
      session_id: 'root',
      state: 'active',
      inflight: 1,
      subagents_running: 1,
      subagents_queued: 0,
      subagents_max: 1,
    }
    const vm = { ...claude, seat_sessions: [session] }
    for (const field of [
      'subagents_running',
      'subagents_queued',
      'subagents_max',
    ] as const) {
      const updated = { ...session, [field]: 2 }
      const next = mergeSeatVm(
        vm,
        snap({
          'vm-1': { ...claude, sessions: [updated] },
        } as PoolSeatSnapshot['seats'])
      )
      expect(next.seat_sessions).toEqual([updated])
    }
  })

  it('merges Codex inflight and session_active from snap.codex_seats without clobbering seats_*', () => {
    const codexVm = {
      id: 'vm-c1',
      platform: 'openai',
      seats_max: null,
      seats_used: null,
      seat_sessions: null,
      inflight: 0,
      queue_depth: 0,
      session_active: 0,
      sessions: { active: 0, max: 6 },
      schedule_rank: null,
      schedule_rank_reason: null,
    } as Vm
    const codexSnap: PoolSeatSnapshot = {
      seats: {},
      codex_seats: {
        'vm-c1': {
          seats_used: 3,
          seats_max: 6,
          queue_depth: 1,
          inflight: 4,
          schedule_rank: 1,
          schedule_rank_reason: 'eligible',
          availability_state: 'available',
          restricted: true,
          restrict_reasons: ['concurrency_full'],
        },
      },
      global_queue_depth: 1,
      queue_max: 50,
      ts: 2,
    }
    const next = mergeSeatVm(codexVm, codexSnap)
    expect(next).toMatchObject({
      inflight: 4,
      queue_depth: 1,
      session_active: 3,
      sessions: { active: 3, max: 6 },
      schedule_rank: 1,
      schedule_rank_reason: 'eligible',
      availability_state: 'available',
      restricted: true,
      restrict_reasons: ['concurrency_full'],
      seats_max: null,
      seats_used: null,
      seat_sessions: null,
    })
    // Same snapshot keeps object identity.
    expect(mergeSeatVm(next, codexSnap)).toBe(next)
    // Legacy snapshot without codex_seats does not wipe Codex counts.
    expect(mergeSeatVm(next, snap({}))).toBe(next)
    // Empty codex_seats snapshot resets active counts to 0 while keeping seats_* null.
    const idle = mergeSeatVm(next, { ...codexSnap, codex_seats: {} })
    expect(idle).toMatchObject({
      inflight: 0,
      queue_depth: 0,
      session_active: 0,
      sessions: { active: 0, max: 6 },
      seats_max: null,
      seats_used: null,
      seat_sessions: null,
    })
  })
})

describe('proxy health merge', () => {
  const vm = {
    id: 'vm-1',
    proxy: { id: 'px-1', host: '1.2.3.4', status: 'ok', latency_ms: 80 },
  } as Vm
  const frame = (proxies: PoolProxySnapshot['proxies']): PoolProxySnapshot => ({
    proxies,
    ts: 1,
  })

  it('applies live health for the same bound proxy', () => {
    const next = mergeProxyVm(
      vm,
      frame({
        'vm-1': {
          id: 'px-1',
          status: 'dead',
          enabled: false,
          latency_ms: 80,
          last_error: 'timeout',
        },
      })
    )
    expect(next.proxy).toMatchObject({
      id: 'px-1',
      host: '1.2.3.4',
      status: 'dead',
      last_error: 'timeout',
    })
  })

  it('ignores a frame for a different proxy or a missing VM', () => {
    expect(
      mergeProxyVm(vm, frame({ 'vm-1': { id: 'px-2', status: 'dead' } }))
    ).toBe(vm)
    expect(mergeProxyVm(vm, frame({}))).toBe(vm)
  })
})

describe('global queue merge', () => {
  const frame = (depth: number, max: number): PoolSeatSnapshot => ({
    seats: {},
    global_queue_depth: depth,
    queue_max: max,
    ts: 1,
  })

  it('writes the global queue depth and cap from the frame', () => {
    expect(mergePoolQueue(undefined, frame(4, 50))).toEqual({
      global_queue_depth: 4,
      queue_max: 50,
    })
  })

  it('keeps the previous object when unchanged', () => {
    const prev = { global_queue_depth: 4, queue_max: 50 }
    expect(mergePoolQueue(prev, frame(4, 50))).toBe(prev)
    expect(mergePoolQueue(prev, frame(0, 50))).toEqual({
      global_queue_depth: 0,
      queue_max: 50,
    })
  })
})

it('does not clear Gemini request counts using an unrelated worker seat stream', () => {
  const gemini = {
    id: 'gemini-1',
    gemini: { id: 'gemini-1' },
    seats_max: 10,
    seats_used: 4,
    inflight: 4,
  } as Vm
  const result = mergeSeatVm(gemini, {
    seats: {},
    global_queue_depth: 0,
    queue_max: 50,
    ts: 1,
  })
  expect(result).toBe(gemini)
  expect(result.inflight).toBe(4)
})

it('merges Rust two-state live fields (availability_state / restricted / restrict_reasons) and preserves identity when unchanged', () => {
  const vm = {
    id: 'vm-1',
    seats_max: 4,
    seats_used: 1,
    queue_depth: 0,
    inflight: 1,
    schedule_rank: 0,
    schedule_rank_reason: 'eligible',
    availability_state: 'available',
    restricted: false,
    restrict_reasons: [],
  } as Vm
  const next = mergeSeatVm(vm, {
    seats: {
      'vm-1': {
        seats_used: 4,
        seats_max: 4,
        queue_depth: 2,
        inflight: 4,
        schedule_rank: 3,
        schedule_rank_reason: 'seats_full',
        availability_state: 'available',
        restricted: true,
        restrict_reasons: ['seats_full'],
      },
    },
    global_queue_depth: 2,
    queue_max: 50,
    ts: 2,
  })
  expect(next.availability_state).toBe('available')
  expect(next.restricted).toBe(true)
  expect(next.restrict_reasons).toEqual(['seats_full'])
  const same = mergeSeatVm(next, {
    seats: {
      'vm-1': {
        seats_used: 4,
        seats_max: 4,
        queue_depth: 2,
        inflight: 4,
        schedule_rank: 3,
        schedule_rank_reason: 'seats_full',
        availability_state: 'available',
        restricted: true,
        restrict_reasons: ['seats_full'],
      },
    },
    global_queue_depth: 2,
    queue_max: 50,
    ts: 3,
  })
  expect(same).toBe(next)
})

it('merges live gemini_seats SSE updates onto GeminiEnvironment and preserves identity when unchanged', () => {
  const env = {
    id: 'gemini-001',
    name: 'G1',
    proxy_id: 'proxy-1',
    auth_state: 'authorized',
    auth_method: 'oauth',
    runtime_ready: true,
    billing_ready: true,
    kernel_version: '0.6.14',
    max_concurrency: 20,
    effective_max_concurrency: 1,
    inflight: 0,
    created_at: null,
    updated_at: null,
    models: [],
    account: null,
  } as GeminiEnvironment
  const frame: PoolSeatSnapshot = {
    seats: {},
    gemini_seats: {
      'gemini-001': {
        seats_used: 1,
        seats_max: 1,
        queue_depth: 0,
        inflight: 1,
        availability_state: 'available',
        restricted: true,
        restrict_reasons: ['seats_full'],
      },
    },
    global_queue_depth: 0,
    queue_max: 50,
    ts: 10,
  }
  const updated = mergeGeminiEnvironmentSeat(env, frame)
  expect(updated.inflight).toBe(1)
  expect(updated.effective_max_concurrency).toBe(1)
  expect(updated.restricted).toBe(true)
  expect(updated.restrict_reasons).toEqual(['seats_full'])
  expect(mergeGeminiEnvironmentSeat(updated, frame)).toBe(updated)
})

describe('patchVmList & patchDashboardVms reference stability', () => {
  it('returns the exact previous list and dashboard objects when an SSE frame changes nothing', () => {
    const vms = Array.from({ length: 80 }, (_, idx) => ({
      id: `vm-${idx + 1}`,
      seats_max: 4,
      seats_used: 1,
      queue_depth: 0,
      inflight: 1,
      schedule_rank: idx,
      schedule_rank_reason: 'eligible',
      seat_sessions: [],
    })) as Vm[]
    const seats: PoolSeatSnapshot['seats'] = Object.fromEntries(
      vms.map((vm, idx) => [
        vm.id,
        {
          seats_used: 1,
          seats_max: 4,
          queue_depth: 0,
          inflight: 1,
          schedule_rank: idx,
          schedule_rank_reason: 'eligible',
          sessions: [],
        },
      ])
    )
    const mainPools = {
      anthropic: {
        main_pool: 'anthropic' as const,
        pool_id: 'pool-a',
        strategy: 'balanced' as const,
        available_count: 80,
        unrestricted_count: 80,
        restricted_count: 0,
        unavailable_count: 0,
        queue_depth: 0,
        queue_max: 50,
      },
    }
    const prevList = {
      items: vms,
      pool_queue: { global_queue_depth: 0, queue_max: 50 },
      main_pools: mainPools,
    }
    const prevDashboard = { vms }
    const sameFrame: PoolSeatSnapshot = {
      seats,
      global_queue_depth: 0,
      queue_max: 50,
      main_pools: {
        anthropic: { ...mainPools.anthropic },
      },
      ts: 100,
    }

    const nextList = patchVmList(
      prevList,
      (vm) => mergeSeatVm(vm, sameFrame),
      sameFrame
    )
    const nextDashboard = patchDashboardVms(prevDashboard, (vm) =>
      mergeSeatVm(vm, sameFrame)
    )

    expect(nextList).toBe(prevList)
    expect(nextList?.items).toBe(prevList.items)
    expect(nextDashboard).toBe(prevDashboard)
  })

  it('replaces only changed VM items while keeping unchanged item references intact', () => {
    const vm1 = {
      id: 'vm-1',
      seats_max: 4,
      seats_used: 1,
      queue_depth: 0,
      inflight: 1,
      schedule_rank: 0,
      schedule_rank_reason: 'eligible',
      seat_sessions: [],
    } as Vm
    const vm2 = {
      id: 'vm-2',
      seats_max: 4,
      seats_used: 0,
      queue_depth: 0,
      inflight: 0,
      schedule_rank: 1,
      schedule_rank_reason: 'eligible',
      seat_sessions: [],
    } as Vm
    const prevList = {
      items: [vm1, vm2],
      pool_queue: { global_queue_depth: 0, queue_max: 50 },
    }
    const changedFrame: PoolSeatSnapshot = {
      seats: {
        'vm-1': {
          seats_used: 1,
          seats_max: 4,
          queue_depth: 0,
          inflight: 1,
          schedule_rank: 0,
          schedule_rank_reason: 'eligible',
          sessions: [],
        },
        'vm-2': {
          seats_used: 2,
          seats_max: 4,
          queue_depth: 1,
          inflight: 2,
          schedule_rank: 1,
          schedule_rank_reason: 'eligible',
          sessions: [],
        },
      },
      global_queue_depth: 0,
      queue_max: 50,
      ts: 101,
    }

    const nextList = patchVmList(
      prevList,
      (vm) => mergeSeatVm(vm, changedFrame),
      changedFrame
    )
    expect(nextList).not.toBe(prevList)
    expect(nextList?.items[0]).toBe(vm1)
    expect(nextList?.items[1]).not.toBe(vm2)
    expect(nextList?.items[1].seats_used).toBe(2)
    expect(nextList?.pool_queue).toBe(prevList.pool_queue)
  })
})
