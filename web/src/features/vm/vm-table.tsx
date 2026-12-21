import type { UsageAccountRow } from '@/types/panel-usage'
import type { Vm } from '@/types/panel-vm'
import { credTypeLabel, credTypeOf } from '@/lib/cred-type'
import { subscriptionSortKey } from '@/lib/subscription-expiry'
import { healthSummary } from '@/lib/vm-health'
import {
  compareSlotOrder,
  slotSeqOf,
  platformLabel,
  slotCodeOf,
  slotDisplayTitle,
  slotRawEmail,
} from '@/lib/vm-kind'
import {
  availabilityStateOf,
  claudeTier,
  isRestrictedSchedule,
  mainPoolOf,
  vmCredDead,
  vmFailedAt,
} from '@/lib/vm-status'
import { vmCacheHitPct, vmTotalCost } from '@/lib/vm-usage'
import { vmWindows } from './vm-windows'

export const VM_STATES = {
  normal: { label: '正常', tone: 'ok' },
  restricted: { label: '受限', tone: 'warn' },
  unavailable: { label: '不可用', tone: 'bad' },
} as const
export type VmListState = keyof typeof VM_STATES
export type VmZoneFilter = VmListState | 'all' | 'available'
export function vmListState(vm: Vm): VmListState {
  if (availabilityStateOf(vm) === 'unavailable') return 'unavailable'
  return isRestrictedSchedule(vm) ? 'restricted' : 'normal'
}

export type VmSortKey =
  | 'slot'
  | 'name'
  | 'expiry'
  | 'today'
  | 'cache'
  | 'remain'
  | 'status'
  | 'total'
  | 'default'
  | 'requests'
  | 'rate'

/**
 * 二态状态排序：可用（未受限优先，受限自动沉底）→ 不可用（按失效与关闭归底）。
 * 同子组内按调度优先级（高优先在前）排列。
 */
function statusRank(vm: Vm): number {
  if (availabilityStateOf(vm) === 'unavailable') {
    return vmCredDead(vm) ? 3 : 2
  }
  const restrictedPenalty = isRestrictedSchedule(vm) ? 1 : 0
  const level = Number(vm.schedule_level)
  const tierOffset =
    Number.isInteger(level) && level >= 1 && level <= 10
      ? (10 - level) / 100
      : 0.05
  return restrictedPenalty + tierOffset
}

/**
 * 无效凭证组内的次序：最近坏掉的排最前。
 *
 * 这一组不按 vm-01/vm-02 的命名排 —— 名字顺序对「哪台刚出事」毫无信息量，
 * 运维盯着这组就是要先处理刚坏的那台。`vmFailedAt` 大的在前。
 */
function deadCmp(a: Vm, b: Vm): number {
  const d = vmFailedAt(b) - vmFailedAt(a)
  if (d) return d
  return compareSlotOrder(a, b)
}

export function sortVms(
  vms: Vm[],
  key: VmSortKey,
  dir: 'asc' | 'desc',
  accounts?: UsageAccountRow[]
): Vm[] {
  const sign = dir === 'asc' ? 1 : -1
  if (key === 'status')
    return vms
      .slice()
      .sort(
        (a, b) =>
          sign * (statusRank(a) - statusRank(b)) || compareSlotOrder(a, b)
      )
  if (key === 'requests' || key === 'rate') {
    const values = new Map(
      vms.map((vm) => [
        vm,
        key === 'rate' ? healthSummary(vm.health_24h).pct : vm.today_requests,
      ])
    )
    return vms.slice().sort((a, b) => {
      const av = values.get(a),
        bv = values.get(b)
      if (av == null || bv == null)
        return Number(av == null) - Number(bv == null)
      return sign * (av - bv) || compareSlotOrder(a, b)
    })
  }
  const remain = new Map<Vm, number>()
  if (key === 'remain') {
    const now = Date.now()
    for (const vm of vms) {
      const used = vmWindows(vm, now).find((w) => w.key === '5h')?.pct
      if (used != null) remain.set(vm, 100 - used)
    }
  }
  const val = (vm: Vm): number | string => {
    switch (key) {
      case 'today':
        return Number(vm.today_cost || 0)
      case 'total':
        return vmTotalCost(vm, accounts)
      // null (no prompt tokens) sorts below a real 0% hit rate
      case 'cache':
        return vmCacheHitPct(vm, accounts) ?? -1
      case 'remain':
        return remain.get(vm) ?? 0
      default:
        return slotDisplayTitle(vm).toLowerCase()
    }
  }
  return vms.slice().sort((a, b) => {
    // 二态强顺序不变量：
    // 1. 「可用」永远排在「不可用」之前（不可用中失效凭证按最近失效优先便于排障）。
    // 2. 「可用」内未受限永远在前，受限槽位自动沉到可用底部（不受排序键干扰）。
    const uaAvail = availabilityStateOf(a) === 'unavailable'
    const ubAvail = availabilityStateOf(b) === 'unavailable'
    if (uaAvail !== ubAvail) return uaAvail ? 1 : -1
    if (uaAvail && ubAvail) {
      const da = vmCredDead(a)
      const db = vmCredDead(b)
      if (da !== db) return da ? 1 : -1
      if (da && db) return deadCmp(a, b)
    } else {
      const ra = isRestrictedSchedule(a)
      const rb = isRestrictedSchedule(b)
      if (ra !== rb) return ra ? 1 : -1
    }
    if (key === 'expiry') {
      const ea = subscriptionSortKey(a)
      const eb = subscriptionSortKey(b)
      if ((ea == null) !== (eb == null)) return ea == null ? 1 : -1
      if (ea == null && eb == null) return deadCmp(a, b)
      if (ea !== eb) return sign * ((ea ?? 0) - (eb ?? 0))
      return deadCmp(a, b)
    }
    if (key === 'default') {
      // 各厂牌独立编号，同序号并排，便于跨平台查看。
      return (
        (slotSeqOf(a) ?? Infinity) - (slotSeqOf(b) ?? Infinity) ||
        compareSlotOrder(a, b)
      )
    }
    if (key === 'slot') {
      return sign * compareSlotOrder(a, b)
    }
    if (key === 'remain') {
      const ua = !remain.has(a)
      const ub = !remain.has(b)
      if (ua !== ub) return ua ? 1 : -1
      if (ua && ub) return deadCmp(a, b)
    }
    const av = val(a)
    const bv = val(b)
    if (typeof av === 'string' || typeof bv === 'string') {
      const cmp = String(av).localeCompare(String(bv), undefined, {
        numeric: true,
      })
      return cmp ? sign * cmp : compareSlotOrder(a, b)
    }
    const diff = av - bv
    return diff ? sign * diff : compareSlotOrder(a, b)
  })
}

export const VM_KINDS = {
  anthropic: 'claude',
  openai: 'gpt',
  google: 'gemini',
} as const
export type VmKindFilter = 'all' | (typeof VM_KINDS)[keyof typeof VM_KINDS]

export function filterVms(
  vms: Vm[],
  q: string,
  filter: VmZoneFilter,
  kind: VmKindFilter = 'all'
) {
  const needle = q.trim().toLowerCase()
  return vms.filter((vm) => {
    if (kind !== 'all' && VM_KINDS[mainPoolOf(vm)] !== kind) return false
    if (filter === 'available' && availabilityStateOf(vm) !== 'available')
      return false
    if (
      filter !== 'all' &&
      filter !== 'available' &&
      vmListState(vm) !== filter
    )
      return false
    if (!needle) return true
    const hay = [
      slotCodeOf(vm),
      slotRawEmail(vm),
      vm.name,
      vm.id,
      vm.email,
      vm.region,
      vm.zone,
      vm.kernel,
      vm.proxy_id,
      vm.supplier_id,
      vm.supplier_name,
      vm.supplier?.supplier_email,
      vm.supplier?.supplier_tier,
      vm.subscription_expires_at,
      vm.chatgpt_subscription_active_until,
      claudeTier(vm).label,
      vm.gemini ? 'Gemini Google CRAGGemini craganti' : platformLabel(vm),
      credTypeLabel(credTypeOf(vm)),
    ]
      .map((x) => String(x || '').toLowerCase())
      .join(' ')
    return hay.includes(needle)
  })
}
