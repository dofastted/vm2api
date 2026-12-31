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

export type VmZone = PoolAvailabilityState

export const VM_STATES = {
  normal: { label: '正常', tone: 'ok' },
  restricted: { label: '受限', tone: 'warn' },
  unavailable: { label: '不可用', tone: 'bad' },
} as const
export type VmListState = keyof typeof VM_STATES
export type VmZoneFilter = VmZone | VmListState | 'all' | 'focus'

export function zoneOf(vm: Vm): VmZone {
  return availabilityStateOf(vm)
}

export function openAiDegradedState(vm: Vm): 'restricted' | 'degraded' | null {
  if (!isCodexVm(vm)) return null
  const key = degradationKey(vm.openai_degradation ?? null)
  return key === 'restricted' || key === 'degraded' ? key : null
}

export function vmListState(vm: Vm): VmListState {
  if (zoneOf(vm) === 'unavailable') return 'unavailable'
  return isRestrictedSchedule(vm) || openAiDegradedState(vm)
    ? 'restricted'
    : 'normal'
}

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

export type WindowKey = '5h' | '7d' | 'fable' | (string & {})

export type WindowReadout = {
  key: WindowKey
  label: string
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

export function codexWindowMode(vm: Vm): CodexWindowMode {
  if (!isCodexVm(vm)) return 'standard'
  const evidence = codexWindowEvidence(vm)
  return evidence === 'unconfirmed' ? 'standard' : evidence
}

export function leftPct(used: number): number {
  return Math.max(0, Math.min(100, 100 - used))
}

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
