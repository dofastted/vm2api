import type { PoolProxySnapshot, PoolSeatSnapshot, Vm } from '@/types/panel-vm'
import { describe, expect, it } from 'vitest'
import {
  mergePoolQueue,
  mergeProxyVm,
  mergeSeatVm,
  parseSseFrames,
  isLiveSeatQueryKey,
} from './use-pool-seat-stream'

describe('seat stream frames', () => {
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
