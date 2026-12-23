import type { PoolAvailabilityState } from '@/types/panel-pools'
import type { Vm } from '@/types/panel-vm'
import { expiresAtToMs } from '@/lib/fable-status'
import { pct } from '@/lib/format'
import { isCodexVm } from '@/lib/vm-kind'
import {
  availabilityStateOf,
  isRestrictedSchedule,
  vmManuallyOff,
} from '@/lib/vm-status'
import { fableRow } from '@/features/vm/usage-meter'
import { degradationKey } from './openai-degradation-state'

/**
 * 顶层二态分区（可用 / 不可用）：
 * 受限（会话占位已满 / 429 / 额度触线 / 冷却 / 熔断 / 休息时段）保留在「可用」内自动沉底，不拆独立区。
 */
export type VmZone = PoolAvailabilityState

/** 看板按三态计数：「可用」再分出受限。 */
export const VM_STATES = {
  normal: { label: '正常', tone: 'ok' },
  restricted: { label: '受限', tone: 'warn' },
  unavailable: { label: '不可用', tone: 'bad' },
} as const
export type VmListState = keyof typeof VM_STATES
/** `focus` = 需关注，跨「受限」和「不可用」两档，见 `needsAttention`。 */
export type VmZoneFilter = VmZone | VmListState | 'all' | 'focus'

export function zoneOf(vm: Vm): VmZone {
  return availabilityStateOf(vm)
}

/**
 * Codex 账号被 openai-degraded 插件判为降智（未到阈值仍在接单）或受限（解除前即使探测已正常也算）。
 * 只影响列表分档，不改 `isRestrictedSchedule`：未受限的降智账号实际仍可调度。
 */
export function openAiDegradedState(vm: Vm): 'restricted' | 'degraded' | null {
  if (!isCodexVm(vm)) return null
  const key = degradationKey(vm.openai_degradation ?? null)
  return key === 'restricted' || key === 'degraded' ? key : null
}

/** 「正常」只给没降智、完全可用的账号；不可用优先于降智。 */
export function vmListState(vm: Vm): VmListState {
  if (zoneOf(vm) === 'unavailable') return 'unavailable'
  return isRestrictedSchedule(vm) || openAiDegradedState(vm)
    ? 'restricted'
    : 'normal'
}

/** 需关注：受限，或者不可用且要人处理。运维自己关掉的不算。 */
export function needsAttention(vm: Vm): boolean {
  const state = vmListState(vm)
  return (
    state === 'restricted' || (state === 'unavailable' && !vmManuallyOff(vm))
  )
}

export function matchesZone(vm: Vm, filter: VmZoneFilter): boolean {
  if (filter === 'all') return true
  if (filter === 'focus') return needsAttention(vm)
  return zoneOf(vm) === filter || vmListState(vm) === filter
}

// ---------- 单台额度窗口 ----------

export type WindowKey = '5h' | '7d' | 'fable' | (string & {})

/** 只描述额度占用；费用与 token 走 `vmCostLedger`，两处不重复。 */
export type WindowReadout = {
  key: WindowKey
  label: string
  /** null = 未探测（或无凭证）；note 非空时也为 null（Fable 拒 / 满）。 */
  pct: number | null
  note: string | null
  reset: unknown
  windowMinutes?: number | null
}

function clampCodexPercent(value: unknown): number | null {
  if (value == null || value === '') return null
  const n = Number(value)
  if (!Number.isFinite(n)) return null
  return Math.max(0, Math.min(100, n))
}

function hasFiniteNumber(value: unknown): boolean {
  if (value == null || value === '') return false
  return Number.isFinite(Number(value))
}

function hasResetValue(value: unknown): boolean {
  if (value == null) return false
  if (typeof value === 'string') return value.trim().length > 0
  if (typeof value === 'number') return Number.isFinite(value) && value > 0
  return Boolean(value)
}

function hasCodexStandardWindowData(vm: Vm, key: '5h' | '7d'): boolean {
  const rows = vm.codex_usage?.windows
  const row = Array.isArray(rows) ? rows.find((w) => w?.id === key) : undefined
  const ratio =
    vm.codex_usage?.quota?.[`utilization_${key}`] ?? vm[`utilization_${key}`]
  const reset =
    row?.reset_at ??
    vm.codex_usage?.quota?.[`reset_${key}`] ??
    vm[`reset_${key}`]
  return (
    clampCodexPercent(row?.used_percent) != null ||
    hasFiniteNumber(ratio) ||
    hasResetValue(reset) ||
    hasFiniteNumber(row?.reset_after_seconds)
  )
}

export type CodexWindowMode = 'custom' | 'weekly_only' | 'standard'

/** 仅有 5H 或尚无读数时，列表保留两格，但分区摘要不能据此确认双窗口。 */
export function codexWindowEvidence(vm: Vm): CodexWindowMode | 'unconfirmed' {
  const rows = vm.codex_usage?.windows
  if (
    Array.isArray(rows) &&
    rows.some((w) => w?.id && w.id !== '5h' && w.id !== '7d')
  ) {
    return 'custom'
  }
  if (!hasCodexStandardWindowData(vm, '7d')) return 'unconfirmed'
  return hasCodexStandardWindowData(vm, '5h') ? 'standard' : 'weekly_only'
}

/**
 * 判定 Codex 槽位的窗口展示形态（各列表、详情、额度面板共用）：
 * - `'custom'`：含非 5h/7d 的自定义周期（如 24h），按实际窗口展示；
 * - `'weekly_only'`：仅探测到 7d 有数据、5h 无数据（如 pro/prolite 单周号），只展示 7d；
 * - `'standard'`：双窗口（5h + 7d）、仅 5h 有数据，或 5h/7d 均未探测的新账号，保持 5h + 7d 两格。
 */
export function codexWindowMode(vm: Vm): CodexWindowMode {
  if (!isCodexVm(vm)) return 'standard'
  const evidence = codexWindowEvidence(vm)
  return evidence === 'unconfirmed' ? 'standard' : evidence
}

/** 已用换算成剩余。上游会给超过 100% 的已用，剩余最少是 0。 */
export function leftPct(used: number): number {
  return Math.max(0, Math.min(100, 100 - used))
}

/** 5H → 7D → Fable；Codex 若为自定义周期（如 24h）或仅探测到 7d 的单周号则只按实际窗口展示；Gemini API Key 无订阅窗口。 */
export function vmWindows(vm: Vm, now = 0): WindowReadout[] {
  if (vm.gemini?.auth_method === 'api_key') return []
  const codex = isCodexVm(vm) ? vm.codex_usage : undefined
  const mode = codexWindowMode(vm)
  const read = (w: WindowReadout): WindowReadout => {
    const reset = expiresAtToMs(w.reset)
    if (w.pct != null && reset > 0 && reset <= now) {
      return { ...w, pct: null, reset: null, note: '待刷新' }
    }
    return w
  }
  if (mode === 'custom') {
    const rows = codex?.windows ?? []
    const distinct = new Map(rows.map((row) => [row.id || row.label, row]))
    return Array.from(distinct.values(), (w) => {
      const id = String(w.id || w.label || 'window')
      return read({
        key: id,
        label: String(w.label || id).toUpperCase(),
        pct: vm.has_token ? clampCodexPercent(w.used_percent) : null,
        note: null,
        reset:
          w.reset_at ??
          (id === '5h' ? vm.reset_5h : id === '7d' ? vm.reset_7d : null),
        windowMinutes: w.window_minutes ?? null,
      })
    })
  }
  const standardKeys: readonly ('5h' | '7d')[] =
    mode === 'weekly_only' ? ['7d'] : ['5h', '7d']
  const windows = standardKeys.map((key) => {
    const row = codex?.windows?.find((w) => w.id === key)
    const ratio =
      codex?.quota?.[`utilization_${key}`] ?? vm[`utilization_${key}`]
    const percent =
      clampCodexPercent(row?.used_percent) ??
      (ratio != null && Number.isFinite(ratio) ? pct(ratio) : null)
    return read({
      key,
      label: key.toUpperCase(),
      pct: vm.has_token ? percent : null,
      note: null,
      reset:
        row?.reset_at ?? codex?.quota?.[`reset_${key}`] ?? vm[`reset_${key}`],
      windowMinutes: row?.window_minutes ?? null,
    })
  })
  if (vm.gemini || codex) return windows
  const fable = fableRow(vm)
  if (fable) {
    windows.push(
      read({
        key: 'fable',
        label: 'Fable',
        pct: fable.kind === 'bar' ? fable.pct : null,
        note: fable.kind === 'note' ? fable.text : null,
        reset: vm.reset_7d_oi,
      })
    )
  }
  return windows
}

/** GPT 的会话窗口会在请求结束后保留，不能用 session_active 代替在途请求。 */
export function rackCapacity(vm: Vm) {
  if (!vm.gemini && isCodexVm(vm)) {
    const max = vm.max_concurrency
    if (max == null || !Number.isSafeInteger(max) || max <= 0) return null
    const n = vm.inflight
    const used = n != null && Number.isSafeInteger(n) && n >= 0 ? n : null
    return { kind: 'codex' as const, used, max }
  }
  if (vm.seats_max == null) return null
  return {
    kind: vm.gemini ? ('gemini' as const) : ('claude' as const),
    used:
      vm.gemini && vm.seats_used == null ? null : Number(vm.seats_used) || 0,
    max: vm.seats_max,
  }
}
