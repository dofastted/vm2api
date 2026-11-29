import type { UsageAccountRow } from '@/types/panel-usage'
import type { Vm } from '@/types/panel-vm'
import { usedPctOf } from '@/lib/format'
import { windowProbed } from '@/lib/pool-quota'
import { isCodexVm } from '@/lib/vm-kind'
import { fleetGroup, type FleetGroup } from '@/lib/vm-status'
import { vmCostLedger, type VmLedgerRow } from '@/lib/vm-usage'
import { fableRow } from '@/features/vm/usage-meter'

/**
 * 状态分区。机架内按它分段，顶部构成条用它筛选。
 * `bad`、`revoke` 与其余「不可调度」合成一区：都要人工处理后再调度开，
 * 分开只会让运维多扫一段。
 */
export type VmZone =
  | 'pool'
  | 'quota_exhausted'
  | 'host_verified'
  | 'pending'
  | 'host_failed'
  | 'restricted'
  | 'off'
  | 'none'
  | 'dead'
export type VmZoneFilter = VmZone | 'all'

export type ZoneDef = {
  key: VmZone
  label: string
  hint: string
  /** StatusMark 的形状档。 */
  tone: 'ok' | 'warn' | 'off' | 'none' | 'bad'
  color: string
}

export const GEMINI_EVIDENCE_ZONES = [
  {
    key: 'quota_exhausted',
    label: '额度耗尽',
    hint: '当前启用模型均被额度准入阻挡，等待额度恢复；不改变人工调度开关',
    tone: 'warn',
    color: 'var(--status-warn-solid)',
  },
  {
    key: 'host_verified',
    label: '近期推理完成',
    hint: '已有业务完成或宿主测试证据，不代表全模型或任务质量保证',
    tone: 'ok',
    color: 'var(--status-ok-solid)',
  },
  {
    key: 'pending',
    label: '待验证',
    hint: '授权中，或候选条件已满足但没有有效推理完成证据',
    tone: 'none',
    color: 'var(--status-none)',
  },
  {
    key: 'host_failed',
    label: '宿主推理失败',
    hint: '最近一次宿主推理失败，不代表已配置凭证失效',
    tone: 'warn',
    color: 'var(--status-warn-solid)',
  },
] as const satisfies readonly ZoneDef[]

export const ZONES: readonly ZoneDef[] = [
  {
    key: 'pool',
    label: '在池',
    hint: '正在接单',
    tone: 'ok',
    color: 'var(--status-ok-solid)',
  },
  ...GEMINI_EVIDENCE_ZONES,
  {
    key: 'restricted',
    label: '受限',
    hint: '冷却、熔断或窗口将满，自动出池',
    tone: 'warn',
    color: 'var(--status-warn-solid)',
  },
  {
    key: 'off',
    label: '关闭调用',
    hint: '人工关掉了调度',
    tone: 'off',
    color: 'var(--status-none)',
  },
  {
    key: 'none',
    label: '未使用',
    hint: '无凭证',
    tone: 'none',
    color: 'color-mix(in oklch, var(--status-none) 55%, transparent)',
  },
  {
    key: 'dead',
    label: '不可调度',
    hint: '凭证失效、组织禁用或配置错误，需人工处理；最近坏的在前',
    tone: 'bad',
    color: 'var(--status-bad-solid)',
  },
]

export function zoneOfGroup(group: FleetGroup): VmZone {
  return group === 'bad' || group === 'revoke' || group === 'unschedulable'
    ? 'dead'
    : group
}

export function zoneOf(vm: Vm): VmZone {
  return zoneOfGroup(fleetGroup(vm))
}

export function emptyZoneCounts(): Record<VmZone, number> {
  return {
    pool: 0,
    restricted: 0,
    off: 0,
    none: 0,
    dead: 0,
    host_verified: 0,
    quota_exhausted: 0,
    pending: 0,
    host_failed: 0,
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

function clampCodexPercent(value: unknown): number | null {
  if (value == null || value === '') return null
  const n = Number(value)
  if (!Number.isFinite(n)) return null
  return Math.max(0, Math.min(100, n))
}

function hasCustomCodexWindows(vm: Vm): boolean {
  const rows = vm.codex_usage?.windows
  return Boolean(
    isCodexVm(vm) &&
    Array.isArray(rows) &&
    rows.length > 0 &&
    rows.some((w) => w?.id && w.id !== '5h' && w.id !== '7d')
  )
}

/** 5H → 7D → Fable；Codex 若含非 5h/7d 实际周期（如 24h）则按实际窗口展示；Gemini API Key 无订阅窗口。 */
export function vmWindows(vm: Vm): WindowReadout[] {
  if (vm.gemini) {
    if (vm.gemini.auth_method === 'api_key') return []
    const probed = (w: '5h' | '7d') =>
      vm.has_token && windowProbed(vm, w) ? usedPctOf(vm, w) : null
    return [
      {
        key: '5h',
        label: '5H',
        pct: probed('5h'),
        note: null,
        reset: vm.reset_5h,
      },
      {
        key: '7d',
        label: '7D',
        pct: probed('7d'),
        note: null,
        reset: vm.reset_7d,
      },
    ]
  }
  if (hasCustomCodexWindows(vm)) {
    return (vm.codex_usage?.windows || []).map((w) => {
      const id = String(w.id || w.label || 'window')
      const pct = vm.has_token ? clampCodexPercent(w.used_percent) : null
      return {
        key: id,
        label: String(w.label || id).toUpperCase(),
        pct,
        note: null,
        reset:
          w.reset_at ??
          (id === '5h' ? vm.reset_5h : id === '7d' ? vm.reset_7d : null),
        windowMinutes: w.window_minutes ?? null,
      }
    })
  }
  const probed = (w: '5h' | '7d') =>
    vm.has_token && windowProbed(vm, w) ? usedPctOf(vm, w) : null
  const windows: WindowReadout[] = [
    {
      key: '5h',
      label: '5H',
      pct: probed('5h'),
      note: null,
      reset: vm.reset_5h,
    },
    {
      key: '7d',
      label: '7D',
      pct: probed('7d'),
      note: null,
      reset: vm.reset_7d,
    },
  ]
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
  const zone = zoneOf(vm)
  if (zone === 'dead') return 'dead'
  if (zone === 'none' || !vm.has_token) return 'vacant'
  if (vm.gemini) {
    if (vm.gemini.auth_method === 'api_key') return 'live'
    return windowProbed(vm, '5h') || windowProbed(vm, '7d')
      ? 'live'
      : 'unprobed'
  }
  const anyCodex = Boolean(
    vm.codex_usage?.windows?.some(
      (w) => clampCodexPercent(w.used_percent) != null
    )
  )
  if (!windowProbed(vm, '5h') && !windowProbed(vm, '7d') && !anyCodex)
    return 'unprobed'
  return 'live'
}

// ---------- 机架 ----------

export type RackZone = { zone: ZoneDef; vms: Vm[] }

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
      zones: ZONES.map((zone) => ({
        zone,
        vms: list.filter((vm) => zoneOf(vm) === zone.key),
      })).filter((z) => z.vms.length),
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

export type RackTotals = {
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
      pool: 0,
      restricted: 0,
      off: 0,
      none: 0,
      bad: 0,
      revoke: 0,
      unschedulable: 0,
      host_verified: 0,
      quota_exhausted: 0,
      pending: 0,
      host_failed: 0,
    },
    seatsUsed: 0,
    seatsMax: 0,
    seatsUnknown: 0,
    ledger: [],
  }
  const seenAccounts = new Set<string>()
  for (const vm of vms) {
    t.groups[fleetGroup(vm)] += 1
    if (vm.seats_max != null) {
      if (vm.gemini && vm.seats_used == null) t.seatsUnknown++
      t.seatsUsed += Number(vm.seats_used) || 0
      t.seatsMax += Number(vm.seats_max) || 0
    }
    const rows = vmCostLedger(vm, accounts)
    const accountKey = isCodexVm(vm)
      ? `openai:${vm.org_uuid || vm.id}`
      : vm.account_uuid || vm.id
    const countTotal = !vm.lifetime_usage || !seenAccounts.has(accountKey)
    if (vm.lifetime_usage) seenAccounts.add(accountKey)
    const mixed = rows.map(({ note: _note, ...r }) =>
      r.key === 'total' ? { ...r, label: '总费用' } : r
    )
    t.ledger = t.ledger.length
      ? t.ledger.map((r, i) => ({
          ...r,
          cost: r.cost + (r.key === 'total' && !countTotal ? 0 : mixed[i].cost),
          tokens:
            r.tokens + (r.key === 'total' && !countTotal ? 0 : mixed[i].tokens),
        }))
      : mixed
  }
  return t
}
