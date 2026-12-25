import { describe, expect, it } from 'vitest'
import { ApiError, type VmKernelSwitchJob } from '@/lib/api'
import type { CragHostStatus } from '@/features/vm/queries'
import {
  cragShopSlotsQueryOptions,
  cragSlotsSummary,
  geminiSlotsSummary,
  quotaGrants,
  quotaLevels,
  switchErrorText,
  switchJobResult,
  type CragShopSlots,
} from './crag-shop-slots'

const NOW = 1_800_000_000
const host: CragHostStatus = {
  state: 'active',
  ready: true,
  slot_limit: 5,
  available_seats: 4,
}
const slots: CragShopSlots = {
  available_seats: 1,
  crag_matched: 3,
  crag_missing: 1,
  cli_node: 2,
  slots: [],
}

describe('槽位摘要', () => {
  it('运行数和空闲数以 /crag-shop/slots 为准，读不到时退回宿主订阅', () => {
    expect(cragSlotsSummary(host, slots)).toEqual({
      capacity: 5,
      running: 4,
      missing: 1,
      free: 1,
    })
    expect(cragSlotsSummary(host)).toMatchObject({ capacity: 5, free: 4 })
    // available_seats 为 null 表示未知，不能当成 0。
    expect(
      cragSlotsSummary(host, { ...slots, available_seats: null }).free
    ).toBe(4)
    expect(cragSlotsSummary(host, { ...slots, available_seats: 0 }).free).toBe(
      0
    )
  })

  it('没有读到就是待核对，没有兑换或已到期才是 0', () => {
    expect(cragSlotsSummary().capacity).toBeNull()
    for (const state of ['unredeemed', 'expired'] as const)
      expect(cragSlotsSummary({ ...host, state }).capacity).toBe(0)
    expect(geminiSlotsSummary().capacity).toBeNull()
  })

  it('旧后端没有接口时停止轮询', () => {
    const { refetchInterval, retry } = cragShopSlotsQueryOptions()
    expect(retry).toBe(false)
    const every = refetchInterval as (query: {
      state: { status: string }
    }) => number | false
    expect(every({ state: { status: 'success' } })).toBe(10_000)
    expect(every({ state: { status: 'error' } })).toBe(false)
  })
})

describe('内核切换结果', () => {
  const job = (extra: Partial<VmKernelSwitchJob>) =>
    ({ id: 'job', status: 'succeeded', ...extra }) as VmKernelSwitchJob

  it('succeeded 但 deferred_start 时说明槽已停机，不算成功', () => {
    expect(switchJobResult(job({}))).toEqual({
      state: 'done',
      text: '已切换到 CRAG',
    })
    expect(
      switchJobResult(
        job({ deferred_start: true, deferred_reason: 'slot_limit_reached' })
      )
    ).toEqual({
      state: 'deferred',
      text: '已切换但额度不足未启动（槽已停机）',
    })
    const other = switchJobResult(
      job({ deferred_start: true, start_error: '容器启动失败' })
    )
    expect(other.state).toBe('deferred')
    expect(other.text).toContain('槽已停机')
    expect(other.text).toContain('容器启动失败')
  })

  it('两种 409 分别说明谁在忙，结果不明时不让重复提交', () => {
    const conflict = (code: string) =>
      switchErrorText(new ApiError('busy', 409, code))
    expect(conflict('kernel_switch_in_progress')).toBe(
      '这个槽正在切换内核，请稍后重试。'
    )
    expect(conflict('crag_subscription_busy')).toBe(
      '订阅正在处理另一项操作，请稍后重试。'
    )
    expect(switchErrorText(new TypeError('offline'))).toContain('不要重复提交')
  })
})

describe('到期水位', () => {
  it('每份额度各自到期，水位逐级下降', () => {
    const grants = quotaGrants(
      {
        ...host,
        quota_grants: [
          { code_id: 'b', expires_at: NOW + 200, slot_limit: 3 },
          { code_id: 'a', expires_at: NOW + 100, slot_limit: 2 },
          { code_id: 'gone', expires_at: NOW - 1, slot_limit: 9 },
        ],
      } as CragHostStatus,
      NOW
    )
    expect(grants.map((grant) => grant.code_id)).toEqual(['a', 'b'])
    expect(quotaLevels(grants, NOW)).toEqual([
      { from: NOW, end: NOW + 100, slots: 5 },
      { from: NOW + 100, end: NOW + 200, slots: 3 },
    ])
  })

  it('没有明细时用整份订阅的到期时间，不限额不写成 0', () => {
    expect(
      quotaGrants(
        { ...host, slot_limit: 'unlimited', expires_at: NOW + 10 },
        NOW
      )
    ).toEqual([{ expires_at: NOW + 10, slots: Infinity }])
    expect(quotaGrants(undefined, NOW)).toEqual([])
  })
})
