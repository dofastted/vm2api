import { useEffect, useRef } from 'react'
import {
  useQueryClient,
  type Query,
  type QueryClient,
  type QueryFilters,
} from '@tanstack/react-query'
import type { MainPoolKind, MainPoolLiveSummary } from '@/types/panel-pools'
import type {
  PoolProxySnapshot,
  PoolQueueSummary,
  PoolSeatLive,
  PoolSeatSnapshot,
  Vm,
  VmDetailPayload,
} from '@/types/panel-vm'
import { panelFetch } from '@/lib/api'
import { hasSession } from '@/lib/session'
import { isCodexVm } from '@/lib/vm-kind'
import type {
  GeminiEnvironment,
  GeminiInventory,
} from '@/features/import/gemini-environments'
import { GEMINI_INVENTORY_KEY } from '@/features/import/gemini-operations'
import { vmsListQueryOptions } from '@/features/vm/queries'

type QuotaDelta = Pick<
  Vm,
  'utilization_5h' | 'utilization_7d' | 'reset_5h' | 'reset_7d'
> &
  Partial<Pick<Vm, 'utilization_7d_oi' | 'reset_7d_oi'>> &
  Pick<NonNullable<Vm['codex_usage']>, 'windows'>

export function mergeQuotaVm(vm: Vm, changes: Record<string, QuotaDelta>): Vm {
  if (!Object.prototype.hasOwnProperty.call(changes, vm.id)) return vm
  const { windows, ...quota } = changes[vm.id]
  if (!windows) {
    const keys = Object.keys(quota) as (keyof typeof quota)[]
    return keys.every((key) => vm[key] === quota[key])
      ? vm
      : { ...vm, ...quota }
  }
  return {
    ...vm,
    ...quota,
    codex_usage: {
      ...vm.codex_usage,
      windows,
      quota: {
        ...vm.codex_usage?.quota,
        utilization_5h: quota.utilization_5h,
        utilization_7d: quota.utilization_7d,
      },
    },
  }
}

const RETRY_MS = 5000
export const POOL_STREAM_WATCHDOG_MS = 40_000

/** 列表和总览在服务端最多缓存这么久，读到的可能比推送旧。 */
const SNAPSHOT_MAX_AGE_MS = 15_000

export type SseFrame = { event: string; data: string; id?: string }

/** 解析 `text/event-stream` 缓冲区；返回完整帧与未结束的尾部。 */
export function parseSseFrames(buffer: string): {
  frames: SseFrame[]
  rest: string
} {
  const blocks = buffer.replace(/\r\n/g, '\n').split('\n\n')
  const rest = blocks.pop() ?? ''
  const frames: SseFrame[] = []
  for (const block of blocks) {
    let event = 'message'
    let id: string | undefined
    const data: string[] = []
    for (const line of block.split('\n')) {
      if (!line || line.startsWith(':')) continue
      const colon = line.indexOf(':')
      const field = colon < 0 ? line : line.slice(0, colon)
      const value = colon < 0 ? '' : line.slice(colon + 1).replace(/^ /, '')
      if (field === 'event') event = value
      else if (field === 'data') data.push(value)
      else if (field === 'id' && !value.includes('\0')) id = value
    }
    if (data.length) {
      frames.push(
        id !== undefined
          ? { event, data: data.join('\n'), id }
          : { event, data: data.join('\n') }
      )
    }
  }
  return { frames, rest }
}

const SEAT_FIELDS = [
  'seats_used',
  'online_sessions',
  'held_sessions',
  'seats_max',
  'queue_depth',
  'inflight',
  'schedule_rank',
  'schedule_rank_reason',
] as const

const LIMIT_FIELDS = [
  'effective_max_concurrency',
  'sticky_overflow',
  'sticky_overflow_usable',
  'sticky_overflow_limit',
] as const
type LiveLimits = Pick<Vm, (typeof LIMIT_FIELDS)[number]>

/**
 * 帧里的执行位上限；帧里没有这台 VM 或没带这些字段时保留原值。
 * 带了可超出个数却没有 `sticky_overflow_limit`，表示原因已经消失。
 */
function liveLimits(row: LiveLimits, live?: PoolSeatLive): LiveLimits {
  const overflow = live?.sticky_overflow === undefined ? row : live
  return {
    effective_max_concurrency:
      live?.effective_max_concurrency ?? row.effective_max_concurrency,
    sticky_overflow: overflow.sticky_overflow,
    sticky_overflow_usable: overflow.sticky_overflow_usable,
    sticky_overflow_limit: overflow.sticky_overflow_limit,
  }
}

const sameLimits = (a: LiveLimits, b: LiveLimits) =>
  LIMIT_FIELDS.every((key) => a[key] === b[key])

function sameSessions(a: Vm['seat_sessions'], b: Vm['seat_sessions']) {
  const left = a ?? []
  const right = b ?? []
  if (left.length !== right.length) return false
  return left.every((seat, i) => {
    const other = right[i]
    return (
      seat.index === other?.index &&
      seat.session_id === other?.session_id &&
      seat.state === other?.state &&
      seat.is_primary === other?.is_primary &&
      seat.parent_session_id === other?.parent_session_id &&
      seat.inflight === other?.inflight &&
      seat.subagents_running === other?.subagents_running &&
      seat.subagents_queued === other?.subagents_queued &&
      seat.subagents_max === other?.subagents_max &&
      (seat.held_until ?? null) === (other?.held_until ?? null)
    )
  })
}

/** 会话占位流会改写的查询。列表轮询和这些键共用缓存，旧响应不能盖掉更新的会话占位帧。 */
export function isLiveSeatQueryKey(key: readonly unknown[]): boolean {
  if (key[0] !== 'panel') return false
  if (key[1] === 'vms' && key.length === 2) return true
  if (key[1] === 'gemini-environments' && key.length === 2) return true
  if (key[1] === 'dashboard') return true
  if (key[1] === 'vm' && key.length === 3) return true
  return false
}

function sameStringArray(a: string[] | undefined, b: string[] | undefined) {
  if (a === b) return true
  if (!a || !b || a.length !== b.length) return false
  return a.every((item, i) => item === b[i])
}

export function mergeGeminiEnvironmentSeat(
  env: GeminiEnvironment,
  snap: PoolSeatSnapshot
): GeminiEnvironment {
  const geminiSeats = snap.gemini_seats
  if (!geminiSeats) return env
  const live = geminiSeats[env.id]
  const nextInflight = live ? Number(live.inflight ?? live.seats_used) || 0 : 0
  const nextLimits = {
    ...liveLimits(env, live),
    effective_max_concurrency:
      typeof live?.seats_max === 'number' &&
      Number.isFinite(live.seats_max) &&
      live.seats_max > 0
        ? live.seats_max
        : env.effective_max_concurrency,
  }
  const nextQueue =
    typeof live?.queue_depth === 'number' && Number.isFinite(live.queue_depth)
      ? live.queue_depth
      : !live && env.queue_depth !== undefined
        ? 0
        : env.queue_depth
  const nextRpm =
    typeof live?.rpm === 'number' && Number.isFinite(live.rpm)
      ? live.rpm
      : !live && env.rpm !== undefined
        ? 0
        : env.rpm
  const nextActiveSessions =
    typeof live?.active_sessions === 'number' &&
    Number.isFinite(live.active_sessions)
      ? live.active_sessions
      : !live && env.active_sessions !== undefined
        ? 0
        : env.active_sessions
  const nextAutoLevel =
    env.schedule_level_mode !== 'manual' &&
    typeof live?.weight_tier === 'number' &&
    Number.isInteger(live.weight_tier) &&
    live.weight_tier >= 1 &&
    live.weight_tier <= 7
      ? live.weight_tier
      : env.schedule_level
  const sameAvail =
    live?.availability_state === undefined ||
    env.availability_state === live.availability_state
  const sameRestr =
    live?.restricted === undefined || env.restricted === live.restricted
  const sameRestrReasons =
    live?.restrict_reasons === undefined ||
    sameStringArray(env.restrict_reasons, live.restrict_reasons)
  const sameUnavailReasons =
    live?.unavailable_reasons === undefined ||
    sameStringArray(env.unavailable_reasons, live.unavailable_reasons)
  if (
    env.inflight === nextInflight &&
    sameLimits(env, nextLimits) &&
    env.queue_depth === nextQueue &&
    env.rpm === nextRpm &&
    env.active_sessions === nextActiveSessions &&
    env.schedule_level === nextAutoLevel &&
    sameAvail &&
    sameRestr &&
    sameRestrReasons &&
    sameUnavailReasons
  ) {
    return env
  }
  return {
    ...env,
    inflight: nextInflight,
    ...nextLimits,
    ...(nextQueue !== undefined ? { queue_depth: nextQueue } : {}),
    ...(nextRpm !== undefined ? { rpm: nextRpm } : {}),
    ...(nextActiveSessions !== undefined
      ? { active_sessions: nextActiveSessions }
      : {}),
    ...(nextAutoLevel !== undefined ? { schedule_level: nextAutoLevel } : {}),
    ...(live?.availability_state !== undefined
      ? { availability_state: live.availability_state }
      : {}),
    ...(live?.restricted !== undefined ? { restricted: live.restricted } : {}),
    ...(live?.restrict_reasons !== undefined
      ? { restrict_reasons: live.restrict_reasons }
      : {}),
    ...(live?.unavailable_reasons !== undefined
      ? { unavailable_reasons: live.unavailable_reasons }
      : {}),
  }
}

/**
 * 把推送合进缓存。没变化不写；有变化也只换数据，读取时间、失效标记和错误只由接口读取来改，
 * 否则页面会把推送当成刚读过，不再重读。
 */
function patchCache<T>(
  client: QueryClient,
  filters: QueryFilters,
  patch: (data: T) => T
) {
  for (const query of client.getQueryCache().findAll(filters)) {
    const data = query.state.data as T | undefined
    if (data === undefined) continue
    const next = patch(data)
    if (next !== data) query.setState({ data: next })
  }
}

export function patchGeminiInventorySeats(
  prev: GeminiInventory,
  queue: PoolSeatSnapshot
) {
  if (!prev.available || !Array.isArray(prev.environments)) return prev
  let changed = false
  const environments = prev.environments.map((env) => {
    const next = mergeGeminiEnvironmentSeat(env, queue)
    if (next !== env) changed = true
    return next
  })
  return changed ? { ...prev, environments } : prev
}

export function updateGeminiSeats(
  client: QueryClient,
  queue: PoolSeatSnapshot
) {
  patchCache<GeminiInventory>(
    client,
    { queryKey: GEMINI_INVENTORY_KEY, exact: true },
    (prev) => patchGeminiInventorySeats(prev, queue)
  )
}

/**
 * 会话占位快照覆盖实时字段：
 * - Codex 行只从 `snap.codex_seats` 合并 `inflight`/`queue_depth`/`schedule_rank`/`session_active` 与二态字段，不触碰 Claude `seats_*`；
 * - Claude 行（`seats_max` 非空）从 `snap.seats` 合并，缺席即清零计数；
 * - 两者都更新执行位上限，但不改设置值 `max_concurrency`，编辑表单以它为准。
 */
export function mergeSeatVm(vm: Vm, snap: PoolSeatSnapshot): Vm {
  if (vm.gemini) return vm
  if (isCodexVm(vm)) {
    const codexSeats = snap.codex_seats
    if (!codexSeats) return vm
    const live = codexSeats[vm.id]
    const weekly = live?.restrict_reasons?.includes('quota_7d_exhausted')
    const recovered =
      weekly === false && vm.restrict_reasons?.includes('quota_7d_exhausted')
    const until =
      weekly || recovered
        ? (live?.restriction_until_ms ?? null)
        : vm.restriction_until
    const nextLimits = liveLimits(vm, live)
    const nextInflight = live?.inflight ?? 0
    const nextQueue = live?.queue_depth ?? 0
    const nextRank = live?.schedule_rank ?? null
    const nextRankReason = live?.schedule_rank_reason ?? null
    const nextSessionActive = live?.seats_used ?? 0
    const nextSessionMax = live?.seats_max ?? vm.sessions?.max ?? vm.session_max
    const nextSessionItems =
      live?.sessions !== undefined
        ? live.sessions
        : !live && vm.sessions?.items !== undefined
          ? []
          : vm.sessions?.items
    const nextRpm =
      typeof live?.rpm === 'number' && Number.isFinite(live.rpm)
        ? live.rpm
        : !live && vm.rpm !== undefined
          ? 0
          : vm.rpm
    const fixed =
      live?.openai_degraded ??
      (vm.schedule_level_mode === 'fixed' ||
        vm.openai_degradation?.status === 'degraded' ||
        vm.openai_degradation?.restricted === true)
    const nextAutoLevel = fixed
      ? 1
      : typeof live?.weight_tier === 'number' &&
          Number.isInteger(live.weight_tier) &&
          live.weight_tier >= 1 &&
          live.weight_tier <= 7
        ? live.weight_tier
        : vm.schedule_level_mode === 'manual'
          ? 1
          : vm.schedule_level
    const nextMode = fixed
      ? 'fixed'
      : nextAutoLevel !== undefined
        ? 'auto'
        : vm.schedule_level_mode
    const nextSessions =
      vm.sessions ||
      nextSessionItems !== undefined ||
      nextSessionMax !== undefined
        ? {
            ...vm.sessions,
            max: nextSessionMax ?? (Number(vm.max_sessions) || 0),
            active: nextSessionActive,
            ...(nextSessionItems !== undefined
              ? { items: nextSessionItems }
              : {}),
          }
        : undefined
    const sameSessionsObj =
      nextSessions === undefined
        ? vm.sessions === undefined
        : vm.sessions?.active === nextSessionActive &&
          vm.sessions?.max === nextSessions.max &&
          sameSessions(vm.sessions?.items, nextSessions.items)
    if (
      sameLimits(vm, nextLimits) &&
      vm.inflight === nextInflight &&
      vm.queue_depth === nextQueue &&
      vm.schedule_rank === nextRank &&
      vm.schedule_rank_reason === nextRankReason &&
      vm.session_active === nextSessionActive &&
      vm.restriction_until === until &&
      vm.session_max === nextSessionMax &&
      vm.online_sessions === live?.online_sessions &&
      vm.held_sessions === live?.held_sessions &&
      vm.rpm === nextRpm &&
      vm.schedule_level === nextAutoLevel &&
      vm.schedule_level_mode === nextMode &&
      sameSessionsObj &&
      (live?.availability_state === undefined ||
        vm.availability_state === live.availability_state) &&
      (live?.restricted === undefined || vm.restricted === live.restricted) &&
      (live?.restrict_reasons === undefined ||
        sameStringArray(vm.restrict_reasons, live.restrict_reasons)) &&
      (live?.unavailable_reasons === undefined ||
        sameStringArray(vm.unavailable_reasons, live.unavailable_reasons))
    ) {
      return vm
    }
    return {
      ...vm,
      ...nextLimits,
      inflight: nextInflight,
      queue_depth: nextQueue,
      schedule_rank: nextRank,
      schedule_rank_reason: nextRankReason,
      session_active: nextSessionActive,
      restriction_until: until,
      // A seat frame can lift the gate before the cached list refreshes its quota verdict.
      ...(recovered && vm.restriction_reason === 'quota_7d_exhausted'
        ? {
            restriction_reason: null,
            restriction_text: null,
            restriction_scope: null,
            ...(vm.availability?.reason === 'quota_7d_header'
              ? { availability: { key: 'ok' as const, usable: true } }
              : {}),
          }
        : {}),
      session_max: nextSessionMax,
      online_sessions: live?.online_sessions,
      held_sessions: live?.held_sessions,
      ...(nextRpm !== undefined ? { rpm: nextRpm } : {}),
      ...(nextAutoLevel !== undefined ? { schedule_level: nextAutoLevel } : {}),
      schedule_level_mode: nextMode,
      ...(nextSessions !== undefined ? { sessions: nextSessions } : {}),
      ...(live?.availability_state !== undefined
        ? { availability_state: live.availability_state }
        : {}),
      ...(live?.restricted !== undefined
        ? { restricted: live.restricted }
        : {}),
      ...(live?.restrict_reasons !== undefined
        ? { restrict_reasons: live.restrict_reasons }
        : {}),
      ...(live?.unavailable_reasons !== undefined
        ? { unavailable_reasons: live.unavailable_reasons }
        : {}),
    }
  }
  if (vm.seats_max == null) return vm
  const live = snap.seats[vm.id]
  const nextRpm =
    typeof live?.rpm === 'number' && Number.isFinite(live.rpm)
      ? live.rpm
      : !live && vm.rpm !== undefined
        ? 0
        : vm.rpm
  const nextAutoLevel =
    vm.schedule_level_mode !== 'manual' &&
    typeof live?.weight_tier === 'number' &&
    Number.isInteger(live.weight_tier) &&
    live.weight_tier >= 1 &&
    live.weight_tier <= 7
      ? live.weight_tier
      : vm.schedule_level
  // 缺席的 VM 只清零计数，上限保留列表接口给的值。
  const next = {
    ...liveLimits(vm, live),
    seats_used: live?.seats_used ?? 0,
    online_sessions: live?.online_sessions,
    held_sessions: live?.held_sessions,
    seats_max: live?.seats_max ?? vm.seats_max,
    seat_sessions: live?.sessions ?? [],
    queue_depth: live?.queue_depth ?? 0,
    inflight: live?.inflight ?? 0,
    schedule_rank: live?.schedule_rank ?? null,
    schedule_rank_reason: live?.schedule_rank_reason ?? null,
    ...(nextRpm !== undefined ? { rpm: nextRpm } : {}),
    ...(nextAutoLevel !== undefined ? { schedule_level: nextAutoLevel } : {}),
    ...(live?.availability_state !== undefined
      ? { availability_state: live.availability_state }
      : {}),
    ...(live?.restricted !== undefined ? { restricted: live.restricted } : {}),
    ...(live?.restrict_reasons !== undefined
      ? { restrict_reasons: live.restrict_reasons }
      : {}),
    ...(live?.unavailable_reasons !== undefined
      ? { unavailable_reasons: live.unavailable_reasons }
      : {}),
  }
  if (
    SEAT_FIELDS.every((key) => vm[key] === next[key]) &&
    sameLimits(vm, next) &&
    vm.rpm === nextRpm &&
    vm.schedule_level === nextAutoLevel &&
    sameSessions(vm.seat_sessions, next.seat_sessions) &&
    (live?.availability_state === undefined ||
      vm.availability_state === live.availability_state) &&
    (live?.restricted === undefined || vm.restricted === live.restricted) &&
    (live?.restrict_reasons === undefined ||
      sameStringArray(vm.restrict_reasons, live.restrict_reasons)) &&
    (live?.unavailable_reasons === undefined ||
      sameStringArray(vm.unavailable_reasons, live.unavailable_reasons))
  ) {
    return vm
  }
  return { ...vm, ...next }
}

const PROXY_FIELDS = [
  'status',
  'enabled',
  'blocked_reason',
  'latency_ms',
  'last_error',
  'last_probe_at',
] as const

/** 代理帧只改同一个代理的健康字段；换绑（id 不同）等列表轮询带回新的 `proxy`。 */
export function mergeProxyVm(vm: Vm, snap: PoolProxySnapshot): Vm {
  const live = snap.proxies[vm.id]
  const current = vm.proxy
  if (!live || !current || current.id !== live.id) return vm
  const next = {
    status: live.status,
    enabled: live.enabled,
    blocked_reason: live.blocked_reason ?? null,
    // 帧里只有控制面测的延迟。
    latency_ms:
      current.latency_scope === 'node' ? current.latency_ms : live.latency_ms,
    last_error: live.last_error,
    last_probe_at: live.last_probe_at,
  }
  if (PROXY_FIELDS.every((key) => current[key] === next[key])) return vm
  return { ...vm, proxy: { ...current, ...next } }
}

/** 全局排队不挂在任何 VM 上，单独写进列表缓存的 `pool_queue`。 */
export function mergePoolQueue(
  prev: PoolQueueSummary | undefined,
  snap: PoolSeatSnapshot
): PoolQueueSummary {
  if (
    prev?.global_queue_depth === snap.global_queue_depth &&
    prev.queue_max === snap.queue_max
  ) {
    return prev
  }
  return {
    global_queue_depth: snap.global_queue_depth,
    queue_max: snap.queue_max,
  }
}

type VmList = {
  items: Vm[]
  pool_queue?: PoolQueueSummary
  main_pools?: Partial<Record<MainPoolKind, MainPoolLiveSummary>>
}
type Dashboard = { vms?: Vm[] }

function sameMainPoolSummary(
  a: MainPoolLiveSummary | undefined,
  b: MainPoolLiveSummary | undefined
): boolean {
  if (a === b) return true
  if (!a || !b) return false
  if (
    a.main_pool !== b.main_pool ||
    a.pool_id !== b.pool_id ||
    a.strategy !== b.strategy ||
    a.available_count !== b.available_count ||
    a.unrestricted_count !== b.unrestricted_count ||
    a.restricted_count !== b.restricted_count ||
    a.unavailable_count !== b.unavailable_count ||
    a.queue_depth !== b.queue_depth ||
    a.queue_max !== b.queue_max
  ) {
    return false
  }
  const an = a.nodes
  const bn = b.nodes
  if (an === bn) return true
  if (!an || !bn || an.length !== bn.length) return false
  return an.every((node, i) => {
    const other = bn[i]
    return (
      node.node_key === other?.node_key &&
      (node.rank ?? null) === (other?.rank ?? null) &&
      node.availability_state === other?.availability_state &&
      node.restricted === other?.restricted &&
      node.effective_weight_tier === other?.effective_weight_tier &&
      node.effective_sub_weight === other?.effective_sub_weight &&
      sameStringArray(node.restrict_reasons, other?.restrict_reasons) &&
      sameStringArray(node.unavailable_reasons, other?.unavailable_reasons)
    )
  })
}

function sameMainPools(
  a: Partial<Record<MainPoolKind, MainPoolLiveSummary>> | undefined,
  b: Partial<Record<MainPoolKind, MainPoolLiveSummary>> | undefined
): boolean {
  if (a === b) return true
  if (!a || !b) return false
  const keysA = Object.keys(a) as MainPoolKind[]
  const keysB = Object.keys(b) as MainPoolKind[]
  if (keysA.length !== keysB.length) return false
  return keysA.every((key) => sameMainPoolSummary(a[key], b[key]))
}

/**
 * 原地稳定地把 SSE 补丁写进 VM 列表缓存：
 * 未变化的槽位保留原项引用，整帧无变化时直接返回原 `prev` 对象，
 * 避免每 250ms–1s 的 SSE 心跳帧击穿 `React.memo` 触发整页重渲。
 */
export function patchVmList(
  prev: VmList,
  patch: (vm: Vm) => Vm,
  queue?: PoolSeatSnapshot
): VmList {
  let itemsChanged = false
  const nextItems = prev.items.map((item) => {
    const next = patch(item)
    if (next !== item) itemsChanged = true
    return next
  })
  const nextQueue = queue
    ? mergePoolQueue(prev.pool_queue, queue)
    : prev.pool_queue
  const queueChanged = Boolean(queue && nextQueue !== prev.pool_queue)
  const nextMainPools = queue?.main_pools
    ? sameMainPools(prev.main_pools, queue.main_pools)
      ? prev.main_pools
      : queue.main_pools
    : prev.main_pools
  const mainPoolsChanged = nextMainPools !== prev.main_pools
  if (!itemsChanged && !queueChanged && !mainPoolsChanged) return prev
  return {
    ...prev,
    items: itemsChanged ? nextItems : prev.items,
    ...(queue
      ? {
          pool_queue: nextQueue,
          ...(queue.main_pools ? { main_pools: nextMainPools } : {}),
        }
      : {}),
  }
}

export function patchDashboardVms(
  prev: Dashboard,
  patch: (vm: Vm) => Vm
): Dashboard {
  if (!prev.vms) return prev
  let changed = false
  const vms = prev.vms.map((item) => {
    const next = patch(item)
    if (next !== item) changed = true
    return next
  })
  return changed ? { ...prev, vms } : prev
}

/**
 * 订阅 `/api/panel/pool/stream`，把会话占位/在飞/排队与代理健康写进 VM 列表、
 * 总览和详情缓存。EventSource 不能带 Bearer，所以用 fetch 读流；断线期间
 * 各页照常靠轮询刷新。
 */
export function usePoolSeatStream(
  enabled = true,
  onStatusChange?: (connected: boolean) => void
) {
  const qc = useQueryClient()
  const onStatusChangeRef = useRef(onStatusChange)
  onStatusChangeRef.current = onStatusChange
  useEffect(() => {
    if (!enabled) {
      onStatusChangeRef.current?.(false)
      return
    }
    const listKey = vmsListQueryOptions().queryKey
    const ctrl = new AbortController()
    let retry: ReturnType<typeof setTimeout> | undefined
    let watchdogTimer: ReturnType<typeof setTimeout> | undefined
    let activeAttemptCtrl: AbortController | null = null
    let activeReader: ReadableStreamDefaultReader<Uint8Array> | null = null
    let streamOpen = false
    const clearWatchdog = () => {
      if (watchdogTimer !== undefined) {
        clearTimeout(watchdogTimer)
        watchdogTimer = undefined
      }
    }
    const setStreamOpen = (next: boolean) => {
      if (streamOpen === next) return
      streamOpen = next
      onStatusChangeRef.current?.(next)
    }
    let liveSnap: PoolSeatSnapshot | undefined
    // 推送过的额度和代理状态，带收到的时间。
    const quotaSeen = new Map<string, { at: number; delta: QuotaDelta }>()
    let proxySeen: { at: number; snap: PoolProxySnapshot } | undefined
    const forget = () => {
      quotaSeen.clear()
      proxySeen = undefined
    }
    // 每个查询最近一次读取的发出时间。
    const readAt = new Map<string, number>()

    /** 给了 `target` 就只改这一个查询。 */
    const apply = (
      {
        seats,
        quota,
        proxy,
      }: {
        seats?: PoolSeatSnapshot
        quota?: Record<string, QuotaDelta>
        proxy?: PoolProxySnapshot
      },
      target?: Query
    ) => {
      const predicate = (query: Query) => !target || query === target
      const patch = (vm: Vm) => {
        let next = vm
        if (quota) next = mergeQuotaVm(next, quota)
        if (proxy) next = mergeProxyVm(next, proxy)
        if (seats) next = mergeSeatVm(next, seats)
        return next
      }
      patchCache<VmList>(
        qc,
        { queryKey: listKey, exact: true, predicate },
        (prev) => patchVmList(prev, patch, seats)
      )
      patchCache<Dashboard>(
        qc,
        { queryKey: ['panel', 'dashboard'], predicate },
        (prev) => patchDashboardVms(prev, patch)
      )
      // 详情页 `['panel','vm',id]`；子查询（seed / credential …）键更长，跳过。
      patchCache<VmDetailPayload>(
        qc,
        {
          queryKey: ['panel', 'vm'],
          predicate: (query) => query.queryKey.length === 3 && predicate(query),
        },
        (prev) => {
          const vm = prev.vm
          if (!vm?.id) return prev
          const next = patch(vm)
          if (next === vm) return prev
          const delta = quota?.[vm.id]
          return {
            ...prev,
            vm: next,
            ...(prev.proxy && next.proxy !== vm.proxy
              ? { proxy: { ...prev.proxy, ...next.proxy } }
              : {}),
            ...(prev.account && delta && !delta.windows
              ? { account: { ...prev.account, ...delta } }
              : {}),
          }
        }
      )
      if (seats?.gemini_seats) {
        updateGeminiSeats(qc, seats)
      }
    }

    // 列表 / 总览 / 详情的 refetch 整份替换缓存，内容却可能比推送旧：请求发出得更早，或者服务端
    // 给的是缓存。连接还在时把推送过的盖回去。改账号或代理会清掉服务端缓存，之后读到的就是
    // 新的，不能再用改之前的推送去盖。
    const unsubscribe = qc.getQueryCache().subscribe((event) => {
      if (event.type !== 'updated') return
      const { query, action } = event
      if (!isLiveSeatQueryKey(query.queryKey)) return
      if (action.type === 'fetch') readAt.set(query.queryHash, Date.now())
      if (action.type === 'invalidate') forget()
      if (!streamOpen || action.type !== 'success' || action.manual) return
      // 没记到发出时间的读取早于这次订阅，推送过的都比它新。
      const oldest = (readAt.get(query.queryHash) ?? 0) - SNAPSHOT_MAX_AGE_MS
      const quota: Record<string, QuotaDelta> = {}
      for (const [id, { at, delta }] of quotaSeen) {
        if (at > oldest) quota[id] = delta
      }
      const proxy =
        proxySeen && proxySeen.at > oldest ? proxySeen.snap : undefined
      apply({ seats: liveSnap, quota, proxy }, query)
    })

    const connect = async () => {
      if (!hasSession() || ctrl.signal.aborted) return
      let fatal = false
      const attemptCtrl = new AbortController()
      activeAttemptCtrl = attemptCtrl
      let localReader: ReadableStreamDefaultReader<Uint8Array> | null = null
      const resetWatchdog = () => {
        clearWatchdog()
        watchdogTimer = setTimeout(() => {
          watchdogTimer = undefined
          attemptCtrl.abort()
          if (localReader) {
            void localReader.cancel().catch(() => {})
          }
        }, POOL_STREAM_WATCHDOG_MS)
      }
      try {
        resetWatchdog()
        const res = await panelFetch('/api/panel/pool/stream', {
          signal: attemptCtrl.signal,
          headers: { Accept: 'text/event-stream' },
        })
        if (ctrl.signal.aborted) return
        // 鉴权失败不重连：等下次挂载（重新登录后）再订阅。
        if (res.status === 401 || res.status === 403) fatal = true
        if (!res.ok || !res.body) return
        const reader = res.body.getReader()
        localReader = reader
        activeReader = reader
        resetWatchdog()
        const decoder = new TextDecoder()
        let buffer = ''
        for (;;) {
          const { value, done } = await reader.read()
          if (done || ctrl.signal.aborted) break
          if (!value || value.byteLength === 0) continue
          resetWatchdog()
          setStreamOpen(true)
          const parsed = parseSseFrames(
            buffer + decoder.decode(value, { stream: true })
          )
          buffer = parsed.rest
          for (const frame of parsed.frames) {
            try {
              const at = Date.now()
              if (frame.event === 'seats') {
                liveSnap = JSON.parse(frame.data) as PoolSeatSnapshot
                apply({ seats: liveSnap })
              } else if (frame.event === 'quota') {
                const quota = JSON.parse(frame.data) as Record<
                  string,
                  QuotaDelta
                >
                for (const [id, delta] of Object.entries(quota)) {
                  quotaSeen.set(id, { at, delta })
                }
                apply({ quota })
              } else if (frame.event === 'proxy') {
                const snap = JSON.parse(frame.data) as PoolProxySnapshot
                proxySeen = { at, snap }
                apply({ proxy: snap })
              }
            } catch {
              // 单帧损坏只丢这一帧，下一次变化会再推完整快照。
            }
          }
        }
      } catch {
        // 网络中断或 abort：abort 由 finally 判定，不重连。
      } finally {
        clearWatchdog()
        if (activeAttemptCtrl === attemptCtrl) activeAttemptCtrl = null
        if (activeReader === localReader) activeReader = null
        if (localReader) {
          void localReader.cancel().catch(() => {})
        }
        forget()
        liveSnap = undefined
        setStreamOpen(false)
        if (!ctrl.signal.aborted && !fatal) {
          retry = setTimeout(() => void connect(), RETRY_MS)
        }
      }
    }

    void connect()
    return () => {
      unsubscribe()
      clearWatchdog()
      setStreamOpen(false)
      ctrl.abort()
      activeAttemptCtrl?.abort()
      if (activeReader) {
        void activeReader.cancel().catch(() => {})
      }
      if (retry !== undefined) clearTimeout(retry)
    }
  }, [qc, enabled])
}
