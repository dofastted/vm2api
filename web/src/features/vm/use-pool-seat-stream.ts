import { useEffect } from 'react'
import { useQueryClient, type QueryClient } from '@tanstack/react-query'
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
  if (!windows) return { ...vm, ...quota }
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

export function patchGeminiInventorySeats(
  prev: GeminiInventory | undefined,
  queue: PoolSeatSnapshot
) {
  // setQueryData 返回原对象仍会重置轮询计时器。跳过无效写入，避免席位推送一直推迟宿主超时后的重读。
  if (!prev?.available || !Array.isArray(prev.environments)) return undefined
  let changed = false
  const environments = prev.environments.map((env) => {
    const next = mergeGeminiEnvironmentSeat(env, queue)
    if (next !== env) changed = true
    return next
  })
  return changed ? { ...prev, environments } : undefined
}

export function updateGeminiSeats(
  client: QueryClient,
  queue: PoolSeatSnapshot
) {
  // 席位帧只更新实时字段，不能把整份账号清单标为刚刚加载。
  const updatedAt = client.getQueryState(GEMINI_INVENTORY_KEY)?.dataUpdatedAt
  client.setQueryData<GeminiInventory>(
    GEMINI_INVENTORY_KEY,
    (prev) => patchGeminiInventorySeats(prev, queue),
    { updatedAt }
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
    const nextAutoLevel =
      vm.schedule_level_mode !== 'manual' &&
      typeof live?.weight_tier === 'number' &&
      Number.isInteger(live.weight_tier) &&
      live.weight_tier >= 1 &&
      live.weight_tier <= 7
        ? live.weight_tier
        : vm.schedule_level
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
    latency_ms: live.latency_ms,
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
  prev: VmList | undefined,
  patch: (vm: Vm) => Vm,
  queue?: PoolSeatSnapshot
): VmList | undefined {
  if (!prev) return prev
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
  prev: Dashboard | undefined,
  patch: (vm: Vm) => Vm
): Dashboard | undefined {
  if (!prev?.vms) return prev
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
export function usePoolSeatStream(enabled = true) {
  const qc = useQueryClient()
  useEffect(() => {
    if (!enabled) return
    const listKey = vmsListQueryOptions().queryKey
    const ctrl = new AbortController()
    let retry: number | undefined
    let liveSnap: PoolSeatSnapshot | null = null
    const pending = new Map<string, Record<string, QuotaDelta>>()
    let streamOpen = false
    let applying = false

    const patchVms = (patch: (vm: Vm) => Vm, queue?: PoolSeatSnapshot) => {
      qc.setQueryData<VmList>(listKey, (prev) =>
        patchVmList(prev, patch, queue)
      )
      qc.setQueriesData<Dashboard>(
        { queryKey: ['panel', 'dashboard'] },
        (prev) => patchDashboardVms(prev, patch)
      )
      // 详情页 `['panel','vm',id]`；子查询（seed / credential …）键更长，跳过。
      qc.setQueriesData<VmDetailPayload>(
        {
          queryKey: ['panel', 'vm'],
          predicate: (query) => query.queryKey.length === 3,
        },
        (prev) => {
          const vm = prev?.vm as Vm | undefined
          if (!prev || !vm?.id) return prev
          const next = patch(vm)
          if (next === vm) return prev
          return {
            ...prev,
            vm: next,
            ...(prev.proxy && next.proxy !== vm.proxy
              ? { proxy: { ...prev.proxy, ...next.proxy } }
              : {}),
          }
        }
      )
      if (queue?.gemini_seats) {
        updateGeminiSeats(qc, queue)
      }
    }

    // Save deltas for in-flight polls only. Later polls may have newer data.
    const applyQuota = (
      changes: Record<string, QuotaDelta>,
      target?: string
    ) => {
      applying = true
      try {
        for (const query of qc.getQueryCache().getAll()) {
          const key = query.queryKey
          if (
            !isLiveSeatQueryKey(key) ||
            key[1] === 'gemini-environments' ||
            (target && query.queryHash !== target)
          )
            continue
          if (!target && query.state.fetchStatus === 'fetching') {
            pending.set(query.queryHash, {
              ...pending.get(query.queryHash),
              ...changes,
            })
          }
          const merge = (vm: Vm) => mergeQuotaVm(vm, changes)
          if (key[1] === 'vm') {
            qc.setQueryData<VmDetailPayload>(key, (old) => {
              if (!old?.vm) return old
              const vm = merge(old.vm)
              if (vm === old.vm) return old
              const delta = changes[vm.id]
              return {
                ...old,
                vm,
                ...(old.account && !delta.windows
                  ? { account: { ...old.account, ...delta } }
                  : {}),
              }
            })
          } else if (key[1] === 'dashboard') {
            qc.setQueryData<Dashboard>(key, (old) =>
              patchDashboardVms(old, merge)
            )
          } else if (key[1] === 'vms') {
            qc.setQueryData<VmList>(key, (old) => patchVmList(old, merge))
          }
        }
      } finally {
        applying = false
      }
    }

    const applyLiveSnap = () => {
      if (!liveSnap || applying) return
      applying = true
      try {
        const snap = liveSnap
        patchVms((vm) => mergeSeatVm(vm, snap), snap)
      } finally {
        applying = false
      }
    }

    // 列表 / 总览 / 详情的 refetch 整份替换缓存。连接还在时，用最近一帧会话占位盖回去，
    // 否则请求进行中会被发出更早的轮询清成 0。setQueryData 自身的通知在 applying 里跳过。
    const unsubscribe = qc.getQueryCache().subscribe((event) => {
      if (applying || !streamOpen) return
      if (event.type !== 'updated' && event.type !== 'removed') return
      if (!isLiveSeatQueryKey(event.query.queryKey)) return
      const key = event.query.queryHash
      if (
        event.type === 'removed' ||
        event.action.type === 'error' ||
        event.action.type === 'fetch'
      ) {
        pending.delete(key)
        return
      }
      if (event.action.type !== 'success' || event.action.manual) return
      const changes = pending.get(key)
      pending.delete(key)
      if (changes) applyQuota(changes, key)
      applyLiveSnap()
    })

    const connect = async () => {
      if (!hasSession()) return
      let fatal = false
      try {
        const res = await panelFetch('/api/panel/pool/stream', {
          signal: ctrl.signal,
          headers: { Accept: 'text/event-stream' },
        })
        // 鉴权失败不重连：等下次挂载（重新登录后）再订阅。
        if (res.status === 401 || res.status === 403) fatal = true
        if (!res.ok || !res.body) return
        streamOpen = true
        const reader = res.body.pipeThrough(new TextDecoderStream()).getReader()
        let buffer = ''
        for (;;) {
          const { value, done } = await reader.read()
          if (done) break
          const parsed = parseSseFrames(buffer + value)
          buffer = parsed.rest
          for (const frame of parsed.frames) {
            try {
              if (frame.event === 'seats') {
                const snap = JSON.parse(frame.data) as PoolSeatSnapshot
                liveSnap = snap
                applyLiveSnap()
              } else if (frame.event === 'quota') {
                const changes = JSON.parse(frame.data) as Record<
                  string,
                  QuotaDelta
                >
                applyQuota(changes)
              } else if (frame.event === 'proxy') {
                const snap = JSON.parse(frame.data) as PoolProxySnapshot
                patchVms((vm) => mergeProxyVm(vm, snap))
              }
            } catch {
              // 单帧损坏只丢这一帧，下一次变化会再推完整快照。
            }
          }
        }
      } catch {
        // 网络中断或 abort：abort 由 finally 判定，不重连。
      } finally {
        pending.clear()
        streamOpen = false
        if (!ctrl.signal.aborted && !fatal) {
          retry = window.setTimeout(() => void connect(), RETRY_MS)
        }
      }
    }

    void connect()
    return () => {
      unsubscribe()
      streamOpen = false
      liveSnap = null
      ctrl.abort()
      clearTimeout(retry)
    }
  }, [qc, enabled])
}
