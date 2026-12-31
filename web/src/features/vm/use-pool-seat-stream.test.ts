import {
  environmentManager,
  QueryClient,
  QueryObserver,
} from '@tanstack/react-query'
import type {
  PoolProxySnapshot,
  PoolSeatLive,
  PoolSeatSnapshot,
  Vm,
} from '@/types/panel-vm'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { untilNextPoll } from '@/lib/query-poll'
import { LS_TOKEN } from '@/lib/session'
import { seatTitle, vmSessionOccupancy } from '@/lib/vm-status'
import type {
  GeminiEnvironment,
  GeminiInventory,
} from '@/features/import/gemini-environments'
import {
  GEMINI_AUTH_POLL_MS,
  geminiInventoryOptions,
  geminiInventoryRefetchInterval,
} from '@/features/import/gemini-operations'
import { vmsListQueryOptions } from '@/features/vm/queries'
import { vmSlotsPollIntervals } from '@/features/vm/use-vm-slots'
import {
  POOL_STREAM_WATCHDOG_MS,
  mergeGeminiEnvironmentSeat,
  mergeQuotaVm,
  mergePoolQueue,
  mergeProxyVm,
  mergeSeatVm,
  parseSseFrames,
  patchDashboardVms,
  updateGeminiSeats,
  patchVmList,
  isLiveSeatQueryKey,
  usePoolSeatStream,
} from './use-pool-seat-stream'

const hook = vi.hoisted(() => ({
  client: undefined as unknown,
  effects: [] as Array<() => void | (() => void)>,
  deps: [] as Array<readonly unknown[] | undefined>,
  refs: [] as Array<{ current: unknown }>,
  refIndex: 0,
}))

vi.mock('react', async (importOriginal) => ({
  ...(await importOriginal<typeof import('react')>()),
  useRef: <T>(initial: T) => {
    const idx = hook.refIndex++
    if (!hook.refs[idx]) hook.refs[idx] = { current: initial }
    return hook.refs[idx] as { current: T }
  },
  useEffect: (effect: () => void | (() => void), deps?: readonly unknown[]) => {
    hook.effects.push(effect)
    hook.deps.push(deps)
  },
}))
vi.mock('@tanstack/react-query', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@tanstack/react-query')>()),
  useQueryClient: () => hook.client,
}))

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
    expect(isLiveSeatQueryKey(['panel', 'gemini-environments'])).toBe(true)
    expect(isLiveSeatQueryKey(['panel', 'gemini-environments', 'extra'])).toBe(
      false
    )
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

  it('updates the effective Codex denominator even when only the limit changes', () => {
    const vm: Vm = {
      id: 'c',
      platform: 'openai',
      sessions: { active: 1, max: 0 },
    }
    const frame = (max: number): PoolSeatSnapshot => ({
      ...snap({}),
      codex_seats: {
        c: { seats_used: 1, seats_max: max, inflight: 1, queue_depth: 0 },
      },
    })
    const full = mergeSeatVm(vm, frame(1))
    expect(vmSessionOccupancy(full)).toMatchObject({ max: 1, isFull: true })
    expect(seatTitle(full)).toContain('会话占用 1/1')
    const expanded = mergeSeatVm(full, frame(2))
    expect(expanded.session_max).toBe(2)
    expect(vmSessionOccupancy(expanded)?.isFull).toBe(false)
    expect(vmSessionOccupancy(mergeSeatVm(expanded, frame(0)))?.max).toBeNull()
  })

  it('follows the live request limit and why returning sessions get fewer extra ones', () => {
    const short = {
      effective_max_concurrency: 5,
      sticky_overflow: 3,
      sticky_overflow_usable: 0,
      sticky_overflow_limit: 'kernel_not_reloaded' as const,
    }
    const full = {
      effective_max_concurrency: 8,
      sticky_overflow: 3,
      sticky_overflow_usable: 3,
    }
    const seat = { seats_used: 0, seats_max: 2, queue_depth: 0 }
    const seats = (live?: Partial<PoolSeatLive>): PoolSeatSnapshot['seats'] =>
      live ? { 'vm-1': { ...seat, ...live } } : {}
    const cases: [Vm, (live?: Partial<PoolSeatLive>) => PoolSeatSnapshot][] = [
      [{ ...claude, max_concurrency: 8 }, (live) => snap(seats(live))],
      [
        { id: 'vm-1', platform: 'openai', max_concurrency: 8 },
        (live) => ({ ...snap({}), codex_seats: seats(live) }),
      ],
    ]
    for (const [vm, frame] of cases) {
      const lowered = mergeSeatVm(vm, frame(short))
      expect(lowered).toMatchObject({ ...short, max_concurrency: 8 })
      expect(mergeSeatVm(lowered, frame(short))).toBe(lowered)
      // 帧里没有这台、或旧网关的帧不带这些字段：上限不变。
      expect(mergeSeatVm(lowered, frame())).toMatchObject(short)
      expect(mergeSeatVm(lowered, frame({}))).toMatchObject(short)
      // 内核换上新槽数后，帧里不再带原因。
      const restored = mergeSeatVm(lowered, frame(full))
      expect(restored).toMatchObject(full)
      expect(restored.sticky_overflow_limit).toBeUndefined()
    }
  })

  it('updates and clears the weekly limit before the next Codex list poll', () => {
    const vm: Vm = { id: 'vm-1', platform: 'openai', has_token: true }
    const frame = (until?: number) => ({
      ...snap({}),
      codex_seats: {
        'vm-1': {
          seats_used: 0,
          seats_max: 1,
          queue_depth: 0,
          restricted: !!until,
          restrict_reasons: until ? ['quota_7d_exhausted'] : [],
          restriction_until_ms: until,
        },
      },
    })
    const reset = Date.now() + 86_400_000
    const spent = mergeSeatVm(vm, frame(reset))
    expect(spent.restriction_until).toBe(reset)
    const recovered = mergeSeatVm(
      {
        ...spent,
        availability: { key: 'quota', reason: 'quota_7d_header', usable: true },
        restriction_reason: 'quota_7d_exhausted',
      },
      frame()
    )
    expect(recovered.restriction_until).toBeNull()
    expect(recovered.availability?.key).not.toBe('quota')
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

  it('keeps the latency measured from the node the VM runs on', () => {
    const onNode = {
      ...vm,
      proxy: { ...vm.proxy, latency_scope: 'node' },
    } as Vm
    const next = mergeProxyVm(
      onNode,
      frame({ 'vm-1': { id: 'px-1', status: 'dead', latency_ms: 300 } })
    )
    expect(next.proxy).toMatchObject({ status: 'dead', latency_ms: 80 })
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

it('recovers after a timeout and keeps polling Google while seats change every second', async () => {
  const server = environmentManager.isServer()
  environmentManager.setIsServer(() => false)
  vi.useFakeTimers()
  const client = new QueryClient()
  const options = geminiInventoryOptions()
  const load = vi
    .fn<() => Promise<GeminiInventory>>()
    .mockResolvedValueOnce({
      available: false,
      host_error: 'gemini_host_timeout',
      environments: [],
    })
    .mockResolvedValue({
      available: true,
      environments: [{ id: 'gemini-1' } as GeminiEnvironment],
    })
  const observer = new QueryObserver(client, { ...options, queryFn: load })
  const unsubscribe = observer.subscribe(() => {})
  try {
    await vi.advanceTimersByTimeAsync(0)
    expect(observer.getCurrentResult().data?.available).toBe(false)
    for (let i = 1; i <= 10; i++) {
      await vi.advanceTimersByTimeAsync(1000)
      updateGeminiSeats(client, {
        seats: {},
        gemini_seats: {
          'gemini-1': { seats_used: i % 2, seats_max: 4, queue_depth: 0 },
        },
        global_queue_depth: 0,
        queue_max: 50,
        ts: i,
      })
      expect(load).toHaveBeenCalledTimes(1 + Math.floor(i / 5))
    }
    expect(observer.getCurrentResult().data?.environments[0]?.id).toBe(
      'gemini-1'
    )
  } finally {
    unsubscribe()
    client.clear()
    vi.useRealTimers()
    environmentManager.setIsServer(() => server)
  }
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
        sticky_overflow: 2,
        sticky_overflow_usable: 0,
        sticky_overflow_limit: 'kernel_not_reloaded',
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
  expect(updated).toMatchObject({
    max_concurrency: 20,
    sticky_overflow: 2,
    sticky_overflow_usable: 0,
    sticky_overflow_limit: 'kernel_not_reloaded',
  })
  expect(mergeGeminiEnvironmentSeat(updated, frame)).toBe(updated)

  const { sticky_overflow_limit: _gone, ...seat } =
    frame.gemini_seats!['gemini-001']
  const reloaded = mergeGeminiEnvironmentSeat(updated, {
    ...frame,
    gemini_seats: { 'gemini-001': { ...seat, sticky_overflow_usable: 2 } },
  })
  expect(reloaded.sticky_overflow_usable).toBe(2)
  expect(reloaded.sticky_overflow_limit).toBeUndefined()
})

it('updates Codex weekly tiers across verdicts and preserves Gemini manual mode', () => {
  const codexAuto = {
    id: 'vm-cx',
    platform: 'openai',
    seats_max: null,
    seats_used: null,
    seat_sessions: null,
    schedule_level: 1,
    schedule_level_mode: 'auto',
    inflight: 0,
    rpm: 0,
    session_active: 0,
    sessions: { active: 0, max: 6, items: [] },
  } as Vm
  const codexManual = {
    ...codexAuto,
    id: 'vm-cx-man',
    schedule_level: 9,
    schedule_level_mode: 'manual',
  } as Vm
  const snap: PoolSeatSnapshot = {
    seats: {},
    codex_seats: {
      'vm-cx': {
        seats_used: 2,
        seats_max: 6,
        queue_depth: 1,
        inflight: 1,
        rpm: 14,
        weight_tier: 5,
        sessions: [
          { index: 1, session_id: 's-active', state: 'active', inflight: 1 },
          { index: 2, session_id: 's-held', state: 'held', inflight: 0 },
        ],
      },
      'vm-cx-man': {
        seats_used: 1,
        seats_max: 6,
        queue_depth: 0,
        inflight: 1,
        rpm: 4,
        weight_tier: 3,
      },
    },
    gemini_seats: {
      'gem-1': {
        seats_used: 1,
        seats_max: 10,
        queue_depth: 2,
        inflight: 1,
        active_sessions: 3,
        rpm: 9,
        weight_tier: 6,
      },
    },
    global_queue_depth: 0,
    queue_max: 50,
    ts: 20,
  }
  const nextAuto = mergeSeatVm(codexAuto, snap)
  expect(nextAuto.schedule_level).toBe(5)
  expect(nextAuto.rpm).toBe(14)
  expect(nextAuto.inflight).toBe(1)
  expect(nextAuto.session_active).toBe(2)
  expect(nextAuto.sessions?.items).toHaveLength(2)
  expect(nextAuto.seats_max).toBeNull()

  const nextManual = mergeSeatVm(codexManual, snap)
  expect(nextManual.schedule_level).toBe(3)
  expect(nextManual.schedule_level_mode).toBe('auto')
  const seat = snap.codex_seats!['vm-cx']
  Object.assign(seat, { openai_degraded: true })
  const fixed = mergeSeatVm(nextAuto, snap)
  expect(fixed).toMatchObject({
    schedule_level: 1,
    schedule_level_mode: 'fixed',
  })
  Object.assign(seat, { openai_degraded: false, weight_tier: 6 })
  expect(mergeSeatVm(fixed, snap)).toMatchObject({
    schedule_level: 6,
    schedule_level_mode: 'auto',
  })

  const gemAuto = {
    id: 'gem-1',
    name: 'Gem 1',
    proxy_id: 'px-1',
    auth_state: 'authorized',
    auth_method: 'oauth',
    runtime_ready: true,
    billing_ready: true,
    kernel_version: '0.6.14',
    schedule_level: 5,
    schedule_level_mode: 'auto',
    inflight: 0,
    created_at: null,
    updated_at: null,
    models: [],
    account: null,
  } as GeminiEnvironment
  const nextGem = mergeGeminiEnvironmentSeat(gemAuto, snap)
  expect(nextGem.schedule_level).toBe(6)
  expect(nextGem.queue_depth).toBe(2)
  expect(nextGem.active_sessions).toBe(3)
  expect(nextGem.rpm).toBe(9)

  const gemManual = {
    ...gemAuto,
    schedule_level: 8,
    schedule_level_mode: 'manual' as const,
  }
  expect(mergeGeminiEnvironmentSeat(gemManual, snap).schedule_level).toBe(8)
})

it('zeros stale Gemini live counts when gemini_seats frame omits the environment id', () => {
  const activeGem = {
    id: 'gem-omit',
    name: 'Gem Omit',
    proxy_id: 'px-1',
    auth_state: 'authorized',
    auth_method: 'oauth',
    runtime_ready: true,
    billing_ready: true,
    kernel_version: '0.6.14',
    effective_max_concurrency: 4,
    sticky_overflow_limit: 'kernel_capacity',
    schedule_level: 6,
    schedule_level_mode: 'auto',
    inflight: 3,
    queue_depth: 2,
    rpm: 11,
    active_sessions: 4,
    created_at: null,
    updated_at: null,
    models: [],
    account: null,
  } as GeminiEnvironment

  // Frame without gemini_seats map leaves the row untouched.
  const noMapFrame: PoolSeatSnapshot = {
    seats: {},
    global_queue_depth: 0,
    queue_max: 50,
    ts: 30,
  }
  expect(mergeGeminiEnvironmentSeat(activeGem, noMapFrame)).toBe(activeGem)

  // Present gemini_seats frame omitting gem-omit clears stale live counts while preserving cap/tier.
  const omittedFrame: PoolSeatSnapshot = {
    seats: {},
    gemini_seats: {
      'other-gem': { seats_used: 1, seats_max: 4, queue_depth: 0, inflight: 1 },
    },
    global_queue_depth: 0,
    queue_max: 50,
    ts: 31,
  }
  const cleared = mergeGeminiEnvironmentSeat(activeGem, omittedFrame)
  expect(cleared.inflight).toBe(0)
  expect(cleared.queue_depth).toBe(0)
  expect(cleared.rpm).toBe(0)
  expect(cleared.active_sessions).toBe(0)
  expect(cleared.effective_max_concurrency).toBe(4)
  expect(cleared.sticky_overflow_limit).toBe('kernel_capacity')
  expect(cleared.schedule_level).toBe(6)
  // Second omitted frame preserves object identity.
  expect(mergeGeminiEnvironmentSeat(cleared, omittedFrame)).toBe(cleared)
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

describe('the seat stream and the list it writes into', () => {
  const onServer = environmentManager.isServer()
  const listKey = vmsListQueryOptions().queryKey
  let client: QueryClient
  let out: ReadableStreamDefaultController<Uint8Array>
  let send: (event: string, data: unknown) => Promise<void>
  let close: () => void
  /** 执行 hook 登记的 effect，留下它的清理函数。 */
  const mount = async (run: () => void) => {
    hook.effects.length = 0
    run()
    close = hook.effects[0]() as () => void
    await vi.advanceTimersByTimeAsync(0)
  }

  const row = (over: Partial<Vm> = {}) =>
    ({
      id: 'vm-1',
      seats_max: 4,
      seats_used: 0,
      inflight: 0,
      max_concurrency: 2,
      ...over,
    }) as Vm
  const seats = (inflight: number): PoolSeatSnapshot => ({
    seats: {
      'vm-1': { seats_used: inflight, seats_max: 4, queue_depth: 0, inflight },
    },
    global_queue_depth: 0,
    queue_max: 50,
    ts: 1,
  })
  /** 打开着的 VM 页：每 5 秒读一次列表。 */
  const watch = (load: () => Promise<{ items: Vm[] }>) => {
    const observer = new QueryObserver(client, {
      ...vmsListQueryOptions(5000),
      queryFn: load as never,
    })
    observer.subscribe(() => {})
    return () => observer.getCurrentResult()
  }

  beforeEach(async () => {
    environmentManager.setIsServer(() => false)
    vi.useFakeTimers()
    vi.stubGlobal('location', { hostname: 'panel.test' })
    vi.stubGlobal('localStorage', {
      getItem: (key: string) => (key === LS_TOKEN ? 'token' : null),
    })
    vi.stubGlobal(
      'fetch',
      async () =>
        new Response(
          new ReadableStream<Uint8Array>({
            start: (controller) => {
              out = controller
            },
          })
        )
    )
    client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    hook.client = client
    await mount(() => usePoolSeatStream())
    send = async (event, data) => {
      out.enqueue(
        new TextEncoder().encode(
          `event: ${event}\ndata: ${JSON.stringify(data)}\n\n`
        )
      )
      await vi.advanceTimersByTimeAsync(0)
    }
  })
  afterEach(() => {
    close()
    client.clear()
    vi.unstubAllGlobals()
    vi.useRealTimers()
    environmentManager.setIsServer(() => onServer)
  })

  it('reads the list every 5 seconds while seats change every second', async () => {
    let limit = 2
    const load = vi.fn(async () => ({
      items: [row({ max_concurrency: limit })],
    }))
    const list = watch(load)
    await vi.advanceTimersByTimeAsync(0)
    limit = 5
    for (let i = 1; i <= 10; i++) {
      await vi.advanceTimersByTimeAsync(1000)
      await send('seats', seats(i % 2))
      expect(load).toHaveBeenCalledTimes(1 + Math.floor(i / 5))
      expect(list().data?.items[0].inflight).toBe(i % 2)
    }
    expect(list().data?.items[0].max_concurrency).toBe(5)
  })

  it('leaves the load time, the refresh mark and the read error to the list itself', async () => {
    const load = vi
      .fn<() => Promise<{ items: Vm[] }>>()
      .mockResolvedValueOnce({ items: [row()] })
      .mockRejectedValue(new Error('upstream 502'))
    const list = watch(load)
    await vi.advanceTimersByTimeAsync(0)
    const loadedAt = list().dataUpdatedAt
    await vi.advanceTimersByTimeAsync(1000)
    await send('seats', seats(1))
    expect(list().data?.items[0].inflight).toBe(1)
    expect(list().dataUpdatedAt).toBe(loadedAt)

    await vi.advanceTimersByTimeAsync(4000)
    expect(list().error?.message).toBe('upstream 502')
    void client.invalidateQueries({ queryKey: listKey, refetchType: 'none' })
    await send('seats', seats(2))
    expect(list().data?.items[0].inflight).toBe(2)
    expect(list().error?.message).toBe('upstream 502')
    expect(client.getQueryState(listKey)?.isInvalidated).toBe(true)

    // 读取失败后也隔 5 秒再读。
    await vi.advanceTimersByTimeAsync(4900)
    expect(load).toHaveBeenCalledTimes(2)
    await vi.advanceTimersByTimeAsync(100)
    expect(load).toHaveBeenCalledTimes(3)
  })

  it('schedules no further read while one is on its way', () => {
    const state = { dataUpdatedAt: 0, errorUpdatedAt: 0 }
    expect(untilNextPoll({ ...state, fetchStatus: 'fetching' }, 5000)).toBe(
      false
    )
  })

  it('puts pushed quota and exit health back over a list the server built earlier', async () => {
    const proxy = { id: 'px-1', status: 'ok' } as Vm['proxy']
    let used = 20
    const list = watch(async () => ({
      items: [row({ utilization_5h: used, proxy })],
    }))
    await vi.advanceTimersByTimeAsync(0)
    await send('seats', seats(1))
    await send('quota', { 'vm-1': { utilization_5h: 21 } })
    await send('proxy', {
      proxies: { 'vm-1': { id: 'px-1', status: 'dead' } },
    })
    const shown = () => {
      const vm = list().data?.items[0]
      return [vm?.inflight, vm?.utilization_5h, vm?.proxy?.status]
    }
    expect(shown()).toEqual([1, 21, 'dead'])
    await vi.advanceTimersByTimeAsync(5000)
    expect(shown()).toEqual([1, 21, 'dead'])
    await vi.advanceTimersByTimeAsync(5000)
    expect(shown()).toEqual([1, 21, 'dead'])

    // 列表最多旧 15 秒，再往后额度和代理以列表为准。
    used = 23
    await vi.advanceTimersByTimeAsync(10_000)
    expect(shown()).toEqual([1, 23, 'ok'])
  })

  it('keeps a quota pushed while a slow list read was on its way', async () => {
    close()
    const list = watch(
      () =>
        new Promise((resolve) => {
          const items = [row({ utilization_5h: 20 })]
          setTimeout(() => resolve({ items }), 20_000)
        })
    )
    const shown = () => list().data?.items[0].utilization_5h
    // 页面先发出读取，再连上推送。
    await mount(() => usePoolSeatStream())
    await vi.advanceTimersByTimeAsync(1000)
    await send('quota', { 'vm-1': { utilization_5h: 21 } })
    await vi.advanceTimersByTimeAsync(19_000)
    expect(shown()).toBe(21)

    await vi.advanceTimersByTimeAsync(6000)
    await send('quota', { 'vm-1': { utilization_5h: 22 } })
    await vi.advanceTimersByTimeAsync(19_000)
    expect(shown()).toBe(22)

    // 再下一次读取发出时，22 已经推送过 24 秒。
    await vi.advanceTimersByTimeAsync(25_000)
    expect(shown()).toBe(20)
  })

  it('does not let a slow read of another page undo what the list just read', async () => {
    await send('quota', { 'vm-1': { utilization_5h: 21 } })
    // 列表读到的已经是 21 之后的值，此时总览还在等更早发出的请求。
    await vi.advanceTimersByTimeAsync(10_000)
    const overview = new QueryObserver(client, {
      queryKey: ['panel', 'dashboard'],
      queryFn: () =>
        new Promise((resolve) => {
          setTimeout(
            () => resolve({ vms: [row({ utilization_5h: 20 })] }),
            8000
          )
        }),
    })
    overview.subscribe(() => {})
    await vi.advanceTimersByTimeAsync(7000)
    const list = watch(async () => ({ items: [row({ utilization_5h: 3 })] }))
    await vi.advanceTimersByTimeAsync(0)
    expect(list().data?.items[0].utilization_5h).toBe(3)
    await vi.advanceTimersByTimeAsync(1000)
    expect(overview.getCurrentResult().data).toMatchObject({
      vms: [{ utilization_5h: 21 }],
    })
    expect(list().data?.items[0].utilization_5h).toBe(3)
  })

  it('drops what was pushed before the connection was lost', async () => {
    vi.stubGlobal('window', globalThis)
    let used = 20
    const list = watch(async () => ({ items: [row({ utilization_5h: used })] }))
    await vi.advanceTimersByTimeAsync(0)
    await send('seats', seats(1))
    await send('quota', { 'vm-1': { utilization_5h: 21 } })
    // 断线期间请求结束、额度也变了，都没有推送。5 秒后重连，再过 5 秒读列表。
    out.close()
    used = 3
    await vi.advanceTimersByTimeAsync(10_000)
    expect(list().data?.items[0]).toMatchObject({
      inflight: 0,
      utilization_5h: 3,
    })
    await send('seats', seats(2))
    expect(list().data?.items[0].inflight).toBe(2)
  })

  it('lets the list read after a write win over what was pushed before it', async () => {
    let answer = row({
      utilization_5h: 20,
      proxy: { id: 'px-1', status: 'ok' } as Vm['proxy'],
    })
    const list = watch(async () => ({ items: [answer] }))
    await vi.advanceTimersByTimeAsync(0)
    await send('quota', { 'vm-1': { utilization_5h: 90 } })
    await send('proxy', { proxies: { 'vm-1': { id: 'px-1', status: 'dead' } } })
    expect(list().data?.items[0]).toMatchObject({
      utilization_5h: 90,
      proxy: { status: 'dead' },
    })

    answer = { ...answer, utilization_5h: 3 }
    void client.invalidateQueries({ queryKey: listKey })
    await vi.advanceTimersByTimeAsync(0)
    expect(list().data?.items[0]).toMatchObject({
      utilization_5h: 3,
      proxy: { status: 'ok' },
    })
  })

  it('leaves the list alone when a frame repeats what it already shows', async () => {
    watch(async () => ({
      items: [row({ proxy: { id: 'px-1' } as Vm['proxy'] })],
    }))
    await vi.advanceTimersByTimeAsync(0)
    const frames = async () => {
      await send('seats', seats(1))
      await send('quota', { 'vm-1': { utilization_5h: 21 } })
      await send('proxy', {
        proxies: { 'vm-1': { id: 'px-1', status: 'dead' } },
      })
    }
    let writes = 0
    client.getQueryCache().subscribe(({ type }) => {
      if (type === 'updated') writes++
    })
    await frames()
    expect(writes).toBe(3)
    await frames()
    expect(writes).toBe(3)
  })

  it('reports SSE connection status only after first byte and drops back to false on close', async () => {
    vi.stubGlobal('window', globalThis)
    const transitions: boolean[] = []
    hook.effects.length = 0
    hook.deps.length = 0
    hook.refs.length = 0
    hook.refIndex = 0
    usePoolSeatStream(true, (connected) => transitions.push(connected))
    const stop = hook.effects.pop()?.()
    await vi.advanceTimersByTimeAsync(0)
    expect(transitions).toEqual([])
    out.enqueue(new TextEncoder().encode(': ping\n\n'))
    await vi.advanceTimersByTimeAsync(0)
    expect(transitions).toEqual([true])
    out.close()
    await vi.advanceTimersByTimeAsync(0)
    expect(transitions).toEqual([true, false])
    stop?.()
  })

  it('aborts hung SSE stream after watchdog timeout, clears stale liveSnap, and reconnects', async () => {
    vi.stubGlobal('window', globalThis)
    close()
    const transitions: boolean[] = []
    const controllers: ReadableStreamDefaultController<Uint8Array>[] = []
    const fetchMock = vi.fn(() =>
      Promise.resolve(
        new Response(
          new ReadableStream<Uint8Array>({
            start: (c) => {
              controllers.push(c)
              out = c
            },
          })
        )
      )
    )
    vi.stubGlobal('fetch', fetchMock)
    let used = 20
    const list = watch(async () => ({ items: [row({ utilization_5h: used })] }))
    hook.effects.length = 0
    hook.deps.length = 0
    hook.refs.length = 0
    hook.refIndex = 0
    usePoolSeatStream(true, (connected) => transitions.push(connected))
    const stop = hook.effects.pop()?.()
    try {
      await vi.advanceTimersByTimeAsync(0)
      await send('seats', seats(3))
      await send('quota', { 'vm-1': { utilization_5h: 95 } })
      expect(transitions).toEqual([true])
      expect(list().data?.items[0].utilization_5h).toBe(95)

      used = 12
      await vi.advanceTimersByTimeAsync(POOL_STREAM_WATCHDOG_MS)
      expect(transitions).toEqual([true, false])

      void client.invalidateQueries({ queryKey: listKey })
      await vi.advanceTimersByTimeAsync(0)
      expect(list().data?.items[0].utilization_5h).toBe(12)

      await vi.advanceTimersByTimeAsync(5000)
      expect(fetchMock).toHaveBeenCalledTimes(2)
    } finally {
      stop?.()
    }
  })

  it('aborts hung response headers after watchdog timeout and retries', async () => {
    vi.stubGlobal('window', globalThis)
    close()
    let aborted = 0
    const fetchMock = vi.fn(
      (_url: unknown, init?: RequestInit) =>
        new Promise<Response>((_resolve, reject) => {
          init?.signal?.addEventListener('abort', () => {
            aborted += 1
            reject(new DOMException('Aborted', 'AbortError'))
          })
        })
    )
    vi.stubGlobal('fetch', fetchMock)
    const transitions: boolean[] = []
    hook.effects.length = 0
    hook.deps.length = 0
    hook.refs.length = 0
    hook.refIndex = 0
    usePoolSeatStream(true, (connected) => transitions.push(connected))
    const stop = hook.effects.pop()?.()
    try {
      await vi.advanceTimersByTimeAsync(0)
      expect(fetchMock).toHaveBeenCalledTimes(1)
      await vi.advanceTimersByTimeAsync(POOL_STREAM_WATCHDOG_MS)
      expect(aborted).toBe(1)
      expect(transitions).toEqual([])
      await vi.advanceTimersByTimeAsync(5000)
      expect(fetchMock).toHaveBeenCalledTimes(2)
    } finally {
      stop?.()
    }
  })

  it('keeps SSE alive across >40s when backend sends 15s : ping heartbeats', async () => {
    vi.stubGlobal('window', globalThis)
    close()
    const fetchMock = vi.fn(() =>
      Promise.resolve(
        new Response(
          new ReadableStream<Uint8Array>({
            start: (c) => {
              out = c
            },
          })
        )
      )
    )
    vi.stubGlobal('fetch', fetchMock)
    const transitions: boolean[] = []
    hook.effects.length = 0
    hook.deps.length = 0
    hook.refs.length = 0
    hook.refIndex = 0
    usePoolSeatStream(true, (connected) => transitions.push(connected))
    const stop = hook.effects.pop()?.()
    try {
      await vi.advanceTimersByTimeAsync(0)
      for (let i = 0; i < 4; i++) {
        out.enqueue(new TextEncoder().encode(': ping\n\n'))
        await vi.advanceTimersByTimeAsync(15_000)
      }
      expect(transitions).toEqual([true])
      expect(fetchMock).toHaveBeenCalledTimes(1)
    } finally {
      stop?.()
    }
  })

  it('holds onStatusChange in a ref without adding it to useEffect dependencies', async () => {
    vi.stubGlobal('window', globalThis)
    close()
    const first = vi.fn()
    const second = vi.fn()
    hook.effects.length = 0
    hook.deps.length = 0
    hook.refs.length = 0
    hook.refIndex = 0
    usePoolSeatStream(true, first)
    const firstDeps = hook.deps[0]
    const stop = hook.effects[0]?.()

    hook.refIndex = 0
    usePoolSeatStream(true, second)
    const secondDeps = hook.deps[1]

    expect(firstDeps).toEqual([client, true])
    expect(secondDeps).toEqual([client, true])

    await vi.advanceTimersByTimeAsync(0)
    out.enqueue(new TextEncoder().encode(': ping\n\n'))
    await vi.advanceTimersByTimeAsync(0)
    expect(first).not.toHaveBeenCalled()
    expect(second).toHaveBeenCalledWith(true)
    stop?.()
  })
})

describe('slot polling intervals with SSE backoff', () => {
  it('relaxes polling to 30s when SSE is live, falls back to 5s when disconnected, and 60s in background', () => {
    expect(vmSlotsPollIntervals({ live: true, streamConnected: true })).toEqual(
      {
        vmsPollMs: 30_000,
        geminiPollMs: 30_000,
      }
    )
    expect(
      vmSlotsPollIntervals({ live: true, streamConnected: false })
    ).toEqual({
      vmsPollMs: 5000,
      geminiPollMs: 5000,
    })
    expect(
      vmSlotsPollIntervals({ live: false, streamConnected: false })
    ).toEqual({
      vmsPollMs: 60_000,
      geminiPollMs: 60_000,
    })
  })

  it('honors custom normalPollMs in geminiInventoryRefetchInterval while keeping 1.5s during authorizing', () => {
    expect(
      geminiInventoryRefetchInterval(
        'success',
        { available: true, environments: [] },
        30_000
      )
    ).toBe(30_000)
    expect(
      geminiInventoryRefetchInterval(
        'success',
        {
          available: true,
          environments: [
            { id: 'g-1', auth_state: 'authorizing' } as GeminiEnvironment,
          ],
        },
        30_000
      )
    ).toBe(GEMINI_AUTH_POLL_MS)
  })
})
