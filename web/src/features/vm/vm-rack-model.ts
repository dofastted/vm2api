import type { PoolAvailabilityState } from '@/types/panel-pools'
import type { UsageAccountRow } from '@/types/panel-usage'
import type { Vm } from '@/types/panel-vm'
import { expiresAtToMs } from '@/lib/fable-status'
import { pct } from '@/lib/format'
import { windowProbed } from '@/lib/pool-quota'
import { isCodexVm } from '@/lib/vm-kind'
import {
  availabilityStateOf,
  fleetGroup,
  isRestrictedSchedule,
  vmCredDead,
  type FleetGroup,
} from '@/lib/vm-status'
import {
  sumVmLifetimeUsage,
  vmCostLedger,
  type VmLedgerRow,
} from '@/lib/vm-usage'
import { fableRow } from '@/features/vm/usage-meter'

/**
 * 顶层二态分区（可用 / 不可用）：
 * 受限（会话占位已满 / 429 / 额度触线 / 冷却 / 熔断 / 休息时段）保留在「可用」内自动沉底，不拆独立区。
 */
export type VmZone = PoolAvailabilityState
export type VmZoneFilter = VmZone | 'all'

type ZoneDef = {
  key: VmZone
  label: string
  hint: string
  /** StatusMark 的形状档。 */
  tone: 'ok' | 'warn' | 'off' | 'none' | 'bad'
  color: string
}

export const ZONES: readonly ZoneDef[] = [
  {
    key: 'available',
    label: '可用',
    hint: '可参与调度；受限槽位保留在可用底部并标注原因',
    tone: 'ok',
    color: 'var(--status-ok-solid)',
  },
  {
    key: 'unavailable',
    label: '不可用',
    hint: '调度关、无凭证或失效，需人工处理',
    tone: 'bad',
    color: 'var(--status-bad-solid)',
  },
]

export function zoneOf(vm: Vm): VmZone {
  return availabilityStateOf(vm)
}

export function emptyZoneCounts(): Record<VmZone, number> {
  return {
    available: 0,
    unavailable: 0,
  }
}

export function zoneCounts(vms: Vm[]): Record<VmZone, number> {
  const c = emptyZoneCounts()
  for (const vm of vms) c[zoneOf(vm)] += 1
  return c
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

export function codexWindowMeterLabel(
  id: string,
  windowMinutes?: number | null
): string {
  const m = id.match(/^(\d+)([mhd])$/)
  if (m) {
    const unit = m[2] === 'd' ? '天' : m[2] === 'h' ? '小时' : '分钟'
    return `${m[1]} ${unit}已用`
  }
  if (windowMinutes != null && windowMinutes > 0) {
    if (windowMinutes > 1440 && windowMinutes % 1440 === 0) {
      return `${windowMinutes / 1440} 天已用`
    }
    if (windowMinutes % 60 === 0) {
      return `${windowMinutes / 60} 小时已用`
    }
    return `${windowMinutes} 分钟已用`
  }
  return `${id} 已用`
}

/** 快看与详情按服务端实际周期取前两个窗口；单周号与自定义窗口只展示实际存在的窗口，不补空位。 */
export function summaryWindows(vm: Vm, now: number) {
  const windows = vmWindows(vm, now).filter((w) => w.key !== 'fable')
  if (codexWindowMode(vm) !== 'standard' && windows.length > 0) {
    return windows.slice(0, 2).map((window) => ({
      key: window.key,
      label: codexWindowMeterLabel(window.key, window.windowMinutes),
      window,
    }))
  }
  return [0, 1].map((index) => {
    const window = windows[index]
    return {
      key: window?.key ?? `missing-${index}`,
      label: window
        ? codexWindowMeterLabel(window.key, window.windowMinutes)
        : '次窗口',
      window,
    }
  })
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

/**
 * 判定 Codex 槽位的窗口展示形态（各列表、详情、额度面板共用）：
 * - `'custom'`：含非 5h/7d 的自定义周期（如 24h），按实际窗口展示；
 * - `'weekly_only'`：仅探测到 7d 有数据、5h 无数据（如 pro/prolite 单周号），只展示 7d；
 * - `'standard'`：双窗口（5h + 7d）、仅 5h 有数据，或 5h/7d 均未探测的新账号，保持 5h + 7d 两格。
 */
export function codexWindowMode(vm: Vm): CodexWindowMode {
  if (!isCodexVm(vm)) return 'standard'
  const rows = vm.codex_usage?.windows
  if (
    Array.isArray(rows) &&
    rows.length > 0 &&
    rows.some((w) => w?.id && w.id !== '5h' && w.id !== '7d')
  ) {
    return 'custom'
  }
  if (
    hasCodexStandardWindowData(vm, '7d') &&
    !hasCodexStandardWindowData(vm, '5h')
  ) {
    return 'weekly_only'
  }
  return 'standard'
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
    windows.push({
      key: 'fable',
      label: 'Fable',
      pct: fable.kind === 'bar' ? fable.pct : null,
      note: fable.kind === 'note' ? fable.text : null,
      reset: vm.reset_7d_oi,
    })
  }
  return windows
}

/**
 * 刀片主体画什么：读数表，或一句说明加一步动作。
 * `unprobed` = 有凭证但没有任何窗口实测值——画 0% 会冒充「还很空」。
 */
export type BladeState = 'live' | 'dead' | 'vacant' | 'unprobed'

export function bladeState(vm: Vm): BladeState {
  if (vmCredDead(vm)) return 'dead'
  if (!vm.has_token) return 'vacant'
  if (vm.gemini) {
    if (vm.gemini.auth_method === 'api_key') return 'live'
    return windowProbed(vm, '5h') || windowProbed(vm, '7d')
      ? 'live'
      : 'unprobed'
  }
  const anyCodex = isCodexVm(vm) && vmWindows(vm).some((w) => w.pct != null)
  if (!windowProbed(vm, '5h') && !windowProbed(vm, '7d') && !anyCodex)
    return 'unprobed'
  return 'live'
}

// ---------- 机架 ----------

type RackZone = { zone: ZoneDef; vms: Vm[] }

export type Rack = {
  /** 节点 id；本机为 null。 */
  nodeId: string | null
  label: string
  zones: RackZone[]
  /** 本机架内当前可见的槽位（已应用分区筛选）。 */
  vms: Vm[]
}

/**
 * 按节点分机架，机架内按分区分段。入参应已排好序（`sortVms`），
 * 段内保持原顺序。本机架排第一，其余按标签。空机架不返回。
 */
export function buildRacks(vms: Vm[], filter: VmZoneFilter = 'all'): Rack[] {
  const byNode = new Map<string | null, Vm[]>()
  for (const vm of vms) {
    if (filter !== 'all' && zoneOf(vm) !== filter) continue
    const id = vm.node_id || null
    const list = byNode.get(id)
    if (list) list.push(vm)
    else byNode.set(id, [vm])
  }
  const racks: Rack[] = []
  for (const [nodeId, list] of byNode) {
    racks.push({
      nodeId,
      label: nodeId
        ? list.find((vm) => vm.node_name)?.node_name || nodeId
        : '本机',
      zones: ZONES.map((zone) => {
        const zoneList = list.filter((vm) => zoneOf(vm) === zone.key)
        if (zone.key === 'available') {
          // 强不变量：「可用」区内受限槽位始终自动沉底，不破坏各自相对次序。
          const unrestricted = zoneList.filter(
            (vm) => !isRestrictedSchedule(vm)
          )
          const restricted = zoneList.filter((vm) => isRestrictedSchedule(vm))
          return { zone, vms: [...unrestricted, ...restricted] }
        }
        return { zone, vms: zoneList }
      }).filter((z) => z.vms.length),
      vms: list,
    })
  }
  return racks.sort((a, b) =>
    a.nodeId === null
      ? -1
      : b.nodeId === null
        ? 1
        : a.label.localeCompare(b.label)
  )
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

type RackTotals = {
  groups: Record<FleetGroup, number>
  seatsUsed: number
  seatsMax: number
  seatsUnknown: number
  /** 5H / 7D / 总计，逐行与单台 `vmCostLedger` 同口径相加。 */
  ledger: VmLedgerRow[]
}

export function rackTotals(
  vms: Vm[],
  accounts?: UsageAccountRow[]
): RackTotals {
  const t: RackTotals = {
    groups: {
      available: 0,
      unavailable: 0,
    },
    seatsUsed: 0,
    seatsMax: 0,
    seatsUnknown: 0,
    ledger: [],
  }
  for (const vm of vms) {
    t.groups[fleetGroup(vm)] += 1
    const capacity = rackCapacity(vm)
    if (capacity) {
      if (capacity.used == null) t.seatsUnknown++
      t.seatsUsed += capacity.used ?? 0
      t.seatsMax += capacity.max
    }
    const mixed = vmCostLedger(vm, accounts).slice(0, 2)
    t.ledger = t.ledger.length
      ? t.ledger.map((r, i) => ({
          ...r,
          cost: r.cost + mixed[i].cost,
          tokens: r.tokens + mixed[i].tokens,
        }))
      : mixed
  }
  if (vms.length) {
    t.ledger.push({
      key: 'total',
      label: '总费用',
      ...sumVmLifetimeUsage(vms, accounts),
    })
  }
  return t
}
