import type { Vm } from '@/types/panel-vm'
import { credTypeOf } from '@/lib/cred-type'
import {
  expiresAtToMs,
  fmtResetClock,
  resetCountdown,
} from '@/lib/fable-status'
import { fmtAgo } from '@/lib/format'
import {
  geminiAccountStatus,
  geminiBusinessEvidenceValid,
  geminiGoogleAccountBadge,
  isGeminiQuotaUnprobeable,
} from '@/lib/gemini-account-status'
import { summarizeGeminiQuotaFamilies } from '@/lib/gemini-quota-groups'
import { healthBuckets, type HealthBucket } from '@/lib/vm-health'
import {
  isRestrictedSchedule,
  poolStatus,
  restrictionBadgeText,
  restrictionUntilOf,
  vmCredDead,
  vmManuallyOff,
  vmRequestingCount,
  vmSessionOccupancy,
  warmupPhaseLabel,
} from '@/lib/vm-status'
import { restrictionTitle } from './clear-restriction'
import type { VmPerms } from './vm-perms'
import {
  codexWindowMode,
  leftPct,
  needsAttention,
  openAiDegradedState,
  vmListState,
  vmWindows,
  type VmListState,
  type WindowReadout,
} from './vm-rack-model'
import { windowTiming } from './window-timing'

/** 不可调度里需要换票的原因（其余走「恢复服务」）。 */
const CREDENTIAL_DEATH =
  /^(oauth_|no_credential$|credential_|organization_disabled$|account_missing$|account_disabled$)/

/** 换票解决不了的不可用原因。 */
const SERVICE_FAULTS: ReadonlySet<string> = new Set([
  'offline',
  'proxy_not_ready',
  'license_invalid',
  'hard_fault_cooldown',
])

/**
 * 不可用，但凭证没坏：代理、启动、许可、待确认等，去「恢复服务」诊断。
 * Gemini 环境没有恢复服务，修复都在环境弹窗和重新授权里。
 */
export function needsServiceFix(vm: Vm): boolean {
  if (vm.gemini) return false
  if (vm.schedule_state === 'unschedulable') {
    return !CREDENTIAL_DEATH.test(String(vm.unschedulable_reason || ''))
  }
  const reasons = vm.unavailable_reasons ?? []
  return (
    reasons.some((reason) => SERVICE_FAULTS.has(reason)) &&
    !reasons.some(
      (reason) => reason === 'auth_dead' || reason === 'permanent_ban'
    )
  )
}

// ---------- 剩余额度 ----------

export type QuotaReading = {
  key: string
  label: string
  /** 剩余百分比；没有可信读数时为 null，界面写 `note`，不画进度条。 */
  left: number | null
  note: string | null
  reset: unknown
}

export type SlotQuota =
  | { kind: 'readings'; items: QuotaReading[]; weeklyOnly: boolean }
  | {
      kind: 'text'
      reason: 'dead' | 'vacant' | 'metered' | 'unknown'
      title: string
      detail: string
    }

/** 后端给的是已用，界面统一写剩余；换算只在这里做一次。 */
export function quotaReading(w: WindowReadout): QuotaReading {
  const left = w.note == null && w.pct != null ? leftPct(w.pct) : null
  return {
    key: w.key,
    label: w.label,
    left,
    note: w.note ?? (left == null ? '未探测' : null),
    reset: w.reset,
  }
}

export function slotQuota(vm: Vm, now: number): SlotQuota {
  const env = vm.gemini
  if (vm.siwc) {
    return {
      kind: 'text',
      reason: 'vacant',
      title: '不读取额度',
      detail: 'SIWC 账号不参与调度',
    }
  }
  if (vmCredDead(vm) && !needsServiceFix(vm)) {
    return {
      kind: 'text',
      reason: 'dead',
      title: '额度不可读',
      detail: '凭证失效，恢复授权后重新探测',
    }
  }
  if (!vm.has_token) {
    return {
      kind: 'text',
      reason: 'vacant',
      title: '还没有凭证',
      detail: '导入后自动探测额度',
    }
  }
  if (env ? env.auth_method === 'api_key' : credTypeOf(vm) === 'apikey') {
    return {
      kind: 'text',
      reason: 'metered',
      title: '按量计费',
      detail: 'API Key 没有订阅额度窗口',
    }
  }
  if (env) {
    if (
      isGeminiQuotaUnprobeable(env) ||
      env.quota_status?.snapshot_state === 'stale'
    ) {
      const at = geminiBusinessEvidenceValid(env)
        ? env.last_business_success?.finished_at
        : null
      return {
        kind: 'text',
        reason: 'unknown',
        title: '额度未知 · 以实际请求为准',
        detail: at ? `${fmtAgo(at) || at}业务请求成功` : '暂无成功的业务请求',
      }
    }
    const families = summarizeGeminiQuotaFamilies(env, now).filter(
      (family) => family.remainingPct != null
    )
    if (families.length) {
      return {
        kind: 'readings',
        weeklyOnly: false,
        items: families.map((family) => ({
          key: family.key,
          label: family.label,
          left: family.remainingPct,
          note: null,
          reset: family.resetAt,
        })),
      }
    }
  }
  return {
    kind: 'readings',
    weeklyOnly: codexWindowMode(vm) === 'weekly_only',
    items: vmWindows(vm, now).map(quotaReading),
  }
}

/** 距离某个时刻还有多久；满一天就不写分钟。 */
export function shortWait(at: unknown, now: number): string | null {
  return resetCountdown(at, now)?.replace(/^(\d+d)(\d+h)\d+m$/, '$1$2') ?? null
}

/** 剩余额度的色档：平时中性，≤20% 提醒，≤5% 告急。 */
export function quotaLevel(left: number): 'out' | 'low' | undefined {
  return left <= 5 ? 'out' : left <= 20 ? 'low' : undefined
}

/** 额度条的色档，按实际用量分四段；后两段和数字的提醒色同一条线。 */
export type UsageLevel = 'rich' | 'fair' | 'low' | 'out'
export const USAGE_LEVELS: readonly [UsageLevel, string][] = [
  ['rich', '已用不到 40%'],
  ['fair', '40%–80%'],
  ['low', '80%–95%'],
  ['out', '95% 以上'],
]

export function usageLevel(left: number): UsageLevel {
  return quotaLevel(left) ?? (left > 60 ? 'rich' : 'fair')
}

/** 7 天窗口还剩多少时间（百分比）；没有可信的重置时间时为 null。 */
export function weekTimeLeft(reset: unknown, now: number): number | null {
  const { elapsedPct } = windowTiming(
    { key: '7d', label: '7D', pct: null, note: null, reset },
    now
  )
  return elapsedPct == null ? null : 100 - elapsedPct
}

/** 额度条的悬停说明：剩余、已用、重置，7D 再说明用得比时间快还是慢。没有读数时不写。 */
export function quotaTip(item: QuotaReading, now: number): string | undefined {
  const { key, label, left, reset } = item
  if (left == null) return undefined
  const until = expiresAtToMs(reset)
  const time = key === '7d' ? weekTimeLeft(reset, now) : null
  return [
    `${label} 剩余 ${Math.round(left)}%，已用 ${Math.round(100 - left)}%`,
    until > now
      ? `${fmtResetClock(reset)} 重置（还有 ${shortWait(reset, now)}）`
      : null,
    time == null
      ? null
      : `竖线是窗口剩余时间 ${Math.round(time)}%，${left < time ? '用得比时间快' : '用得比时间慢'}`,
  ]
    .filter(Boolean)
    .join('\n')
}

// ---------- 状态原因 ----------

/** 占位、在途或会话满了：释放后自动恢复，清冷却没有用。 */
const OCCUPIED: ReadonlySet<string> = new Set([
  'seats',
  'concurrency',
  'kernel_busy',
  'sessions',
  'seats_full',
  'concurrency_full',
  'sessions_full',
])
/** 排班或限额：到点自动恢复。 */
const WAITING: ReadonlySet<string> = new Set([
  'rest',
  'rpm',
  'daily_session',
  'drain',
])

function isOccupied(vm: Vm): boolean {
  if (OCCUPIED.has(poolStatus(vm).key)) return true
  // Gemini 的状态不区分「在途已满」和冷却，要看后端给的原因。
  const reasons = vm.gemini ? (vm.restrict_reasons ?? []) : []
  return reasons.length > 0 && reasons.every((reason) => OCCUPIED.has(reason))
}

/** 受限只因为模型降智：调度侧没有别的限制原因。 */
export function degradationOnly(vm: Vm): boolean {
  if (!openAiDegradedState(vm)) return false
  if (!isRestrictedSchedule(vm)) return true
  const reasons = vm.restrict_reasons ?? []
  return (
    reasons.length > 0 &&
    reasons.every((reason) => reason === 'openai_degraded')
  )
}

/**
 * 现在的状态只由降智受限造成：受限徽章已经说清楚，不用再写一遍原因。
 * 降智未受限仍要写「仍在接单」，不能藏。
 */
export function degradationSaysItAll(vm: Vm): boolean {
  return (
    !vm.warmup &&
    openAiDegradedState(vm) === 'restricted' &&
    degradationOnly(vm)
  )
}

/** 一句中文说明这台槽为什么是现在的状态。预热期间不管什么状态都带上预热进度。 */
export function slotReason(vm: Vm, now: number): string {
  const reason = stateReason(vm, now)
  const warmup = vm.warmup ? warmupPhaseLabel[vm.warmup.phase] : null
  if (!warmup) return reason
  return vmListState(vm) === 'normal' ? warmup : `${reason} · ${warmup}`
}

function stateReason(vm: Vm, now: number): string {
  const state = vmListState(vm)
  if (state === 'restricted') {
    if (degradationOnly(vm)) {
      return openAiDegradedState(vm) === 'restricted'
        ? '模型降级'
        : '降级，仍在接单'
    }
    const text = restrictionBadgeText(vm) ?? '受限'
    if (isOccupied(vm)) {
      const occ = vmSessionOccupancy(vm)
      const queued = Number(vm.queue_depth) || 0
      return [
        occ?.isFull ? `${text} ${occ.used}/${occ.max}` : text,
        queued ? `排队 ${queued}` : null,
      ]
        .filter(Boolean)
        .join(' · ')
    }
    const until = expiresAtToMs(restrictionUntilOf(vm))
    const left = until > now ? shortWait(until, now) : null
    return left ? `${text} · ${left}后${vm.gemini ? '复测' : '恢复'}` : text
  }
  if (state === 'unavailable') {
    if (vm.gemini) {
      if (
        vm.gemini.auth_state === 'disabled' &&
        vm.gemini.auth_method !== 'api_key'
      )
        return '已停用'
      if (vmManuallyOff(vm)) return '已手动暂停调度'
      const status = geminiAccountStatus(vm.gemini, vm.unschedulable_text)
      const health = vm.gemini.account_health
      if (status.runtimeFault) return status.runtimeFault
      if (
        health?.status === 'initializing' &&
        vm.gemini.models_discovered !== true
      )
        return '尚未拉取模型，不能调度'
      const reason =
        geminiGoogleAccountBadge(vm.gemini)?.label ?? status.blocker
      const probe = vm.gemini.account_health?.next_probe_at_ms
      if (probe && reason) {
        return `${reason} · ${probe > now ? `${shortWait(probe, now)}后复测` : '待复测'}`
      }
      return reason ?? status.authorization.text
    }
    if (vm.siwc) return poolStatus(vm).text
    if (!vm.has_token) return '无凭证，等待导入'
    if (vmManuallyOff(vm)) return '已手动暂停调度'
    return vm.unschedulable_text || poolStatus(vm).text || '不可用'
  }
  const quota = slotQuota(vm, now)
  if (
    quota.kind === 'readings' &&
    quota.items.every((item) => item.note === '未探测')
  ) {
    return '等待首次额度探测'
  }
  return '正常'
}

// ---------- 主按钮 ----------

export type SlotAction =
  | { kind: 'switch' }
  | { kind: 'link'; label: string; url: string }
  | {
      kind: 'occupancy' | 'recover' | 'service' | 'reauth' | 'detail' | 'enable'
      label: string
    }

/** 这台槽眼下最该做的一步；没有就放调度开关。权限由界面判断。 */
export function slotAction(vm: Vm): SlotAction {
  const state = vmListState(vm)
  if (state === 'normal') return { kind: 'switch' }
  if (state === 'restricted') {
    if (isOccupied(vm)) return { kind: 'occupancy', label: '查看占位' }
    if (WAITING.has(poolStatus(vm).key) || !restrictionTitle(vm)) {
      return { kind: 'switch' }
    }
    return { kind: 'recover', label: vm.gemini ? '立即复测' : '解除受限' }
  }
  const env = vm.gemini
  if (env) {
    if (env.auth_method === 'api_key') {
      return { kind: 'detail', label: '管理环境' }
    }
    if (env.auth_state === 'disabled') return { kind: 'enable', label: '启用' }
    if (env.account_health?.status === 'reauth_required') {
      return { kind: 'reauth', label: '重新授权' }
    }
    if (vmManuallyOff(vm)) return { kind: 'switch' }
    const badge = geminiGoogleAccountBadge(env)
    if (badge?.url && badge.urlLabel) {
      return { kind: 'link', label: badge.urlLabel, url: badge.url }
    }
    if (env.account_health?.status === 'restricted')
      return { kind: 'recover', label: '立即复测' }
    if (!vm.has_token) return { kind: 'reauth', label: '去授权' }
    return {
      kind: 'detail',
      label:
        env.models_discovered !== true || !env.models.length
          ? '去拉取模型'
          : '管理环境',
    }
  }
  if (vm.siwc) {
    return vm.siwc.refresh_error === 'reauth_required'
      ? { kind: 'reauth', label: '重新授权' }
      : { kind: 'detail', label: '查看账号' }
  }
  if (!vm.has_token) return { kind: 'reauth', label: '绑定凭证' }
  if (needsServiceFix(vm)) return { kind: 'service', label: '恢复服务' }
  if (vmCredDead(vm)) return { kind: 'reauth', label: '重新授权' }
  return { kind: 'switch' }
}

/**
 * 当前角色做不了的那一步退回调度开关，不给点了没反应的按钮。
 * 只读视图一律退回，开关自己也不会出现。
 */
export function allowedAction(
  vm: Vm,
  perms: Pick<VmPerms, 'credential' | 'power'>,
  readOnly = false
): SlotAction {
  if (readOnly) return { kind: 'switch' }
  const action = slotAction(vm)
  const denied =
    (action.kind === 'reauth' && !perms.credential) ||
    (action.kind === 'service' && !perms.power)
  return denied ? { kind: 'switch' } : action
}

// ---------- 分组 ----------

export type SlotGroup = {
  state: VmListState
  vms: Vm[]
  /** 组里需要人处理的台数。 */
  attention: number
}

/**
 * 按状态分组，组内保持传入的顺序。「需关注置顶」把受限和不可用提到正常前面；
 * 不可用组里，要人处理的排在手动关闭的前面。
 */
export function groupSlots(vms: Vm[], pinAttention: boolean): SlotGroup[] {
  const order: VmListState[] = pinAttention
    ? ['restricted', 'unavailable', 'normal']
    : ['normal', 'restricted', 'unavailable']
  const byState = new Map<VmListState, Vm[]>(order.map((state) => [state, []]))
  for (const vm of vms) byState.get(vmListState(vm))?.push(vm)
  return order.flatMap((state) => {
    const list = byState.get(state) ?? []
    if (!list.length) return []
    const urgent = list.filter(needsAttention)
    return [
      {
        state,
        attention: urgent.length,
        vms:
          state === 'unavailable'
            ? [...urgent, ...list.filter((vm) => !needsAttention(vm))]
            : list,
      },
    ]
  })
}

// ---------- 整队汇总 ----------

/** 某个窗口的剩余百分比；不可读、未探测、待刷新都返回 null，不参与平均。 */
export function windowLeft(
  vm: Vm,
  key: '5h' | '7d' | 'fable',
  now: number
): number | null {
  if (slotQuota(vm, now).kind === 'text') return null
  const window = vmWindows(vm, now).find((w) => w.key === key)
  return window ? quotaReading(window).left : null
}

export function average(values: ReadonlyArray<number | null>): number | null {
  const known = values.filter((value) => value != null)
  return known.length
    ? known.reduce((sum, value) => sum + value, 0) / known.length
    : null
}

export type FleetSummary = {
  total: number
  counts: Record<VmListState, number>
  /** 不可用里要人处理的台数，不含手动关闭。 */
  broken: number
  /** 逐时段相加的请求；一台都没有数据时为 null。 */
  health: HealthBucket[] | null
  /** 今日费用；一台都没有数据时为 null。 */
  cost: number | null
  requesting: number
  queued: number
  seats: { used: number; max: number; unlimited: boolean; unknown: boolean }
}

export function fleetSummary(vms: Vm[]): FleetSummary {
  const out: FleetSummary = {
    total: vms.length,
    counts: { normal: 0, restricted: 0, unavailable: 0 },
    broken: 0,
    health: null,
    cost: null,
    requesting: 0,
    queued: 0,
    seats: { used: 0, max: 0, unlimited: false, unknown: false },
  }
  for (const vm of vms) {
    const state = vmListState(vm)
    out.counts[state] += 1
    if (state === 'unavailable' && needsAttention(vm)) out.broken += 1
    if (vm.today_cost != null) out.cost = (out.cost ?? 0) + vm.today_cost
    if (vm.health_24h?.length) {
      const sum = (out.health ??= healthBuckets(null))
      healthBuckets(vm.health_24h).forEach(([ok, err], i) => {
        sum[i][0] += ok
        sum[i][1] += err
      })
    }
    out.requesting += vmRequestingCount(vm)
    out.queued += Number(vm.queue_depth) || 0
    const occ = vmSessionOccupancy(vm)
    if (!occ) continue
    if (occ.used == null) out.seats.unknown = true
    out.seats.used += occ.used ?? 0
    if (occ.max == null) out.seats.unlimited = true
    out.seats.max += occ.max ?? 0
  }
  return out
}
