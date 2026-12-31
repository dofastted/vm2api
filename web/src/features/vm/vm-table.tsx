import type { UsageAccountRow } from '@/types/panel-usage'
import type { Vm } from '@/types/panel-vm'
import { credTypeLabel, credTypeOf } from '@/lib/cred-type'
import { subscriptionSortKey } from '@/lib/subscription-expiry'
import {
  compareSlotOrder,
  isCodexVm,
  platformLabel,
  slotCodeOf,
  slotDisplayTitle,
  slotRawEmail,
} from '@/lib/vm-kind'
import {
  availabilityStateOf,
  claudeTier,
  vmCredDead,
  vmFailedAt,
} from '@/lib/vm-status'
import { vmCacheHitPct, vmTotalCost } from '@/lib/vm-usage'
import {
  leftPct,
  vmWindows,
  matchesZone,
  vmListState,
  type VmZoneFilter,
} from '@/features/vm/vm-rack-model'
import type { VmPlatform } from './vm-platform'

export type VmSortKey =
  'slot' | 'name' | 'expiry' | 'today' | 'cache' | 'remain' | 'status' | 'total'

function statusRank(vm: Vm): number {
  if (availabilityStateOf(vm) === 'unavailable') {
    return vmCredDead(vm) ? 3 : 2
  }
  const restrictedPenalty = vmListState(vm) === 'restricted' ? 1 : 0
  const level = Number(vm.schedule_level)
  const tierOffset =
    Number.isInteger(level) && level >= 1 && level <= 10
      ? (10 - level) / 100
      : 0.05
  return restrictedPenalty + tierOffset
}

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
  const remain = new Map<Vm, number>()
  if (key === 'remain') {
    const now = Date.now()
    for (const vm of vms) {
      const used = vmWindows(vm, now).find((w) => w.key === '5h')?.pct
      if (used != null) remain.set(vm, leftPct(used))
    }
  }
  const val = (vm: Vm): number | string => {
    switch (key) {
      case 'today':
        return Number(vm.today_cost || 0)
      case 'total':
        return vmTotalCost(vm, accounts)
      case 'cache':
        return vmCacheHitPct(vm, accounts) ?? -1
      case 'remain':
        return remain.get(vm) ?? 0
      case 'status':
        return statusRank(vm)
      default:
        return slotDisplayTitle(vm).toLowerCase()
    }
  }
  return vms.slice().sort((a, b) => {
    const uaAvail = availabilityStateOf(a) === 'unavailable'
    const ubAvail = availabilityStateOf(b) === 'unavailable'
    if (uaAvail !== ubAvail) return uaAvail ? 1 : -1
    if (uaAvail && ubAvail) {
      const da = vmCredDead(a)
      const db = vmCredDead(b)
      if (da !== db) return da ? 1 : -1
      if (da && db) return deadCmp(a, b)
    } else {
      const ra = vmListState(a) === 'restricted'
      const rb = vmListState(b) === 'restricted'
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

export type VmKindFilter = 'all' | VmPlatform

export function matchesKind(vm: Vm, kind: VmKindFilter): boolean {
  if (kind === 'all') return true
  if (vm.gemini) return kind === 'gemini'
  return isCodexVm(vm) ? kind === 'gpt' : kind === 'claude'
}

export function filterVms(
  vms: Vm[],
  q: string,
  filter: VmZoneFilter,
  kind: VmKindFilter = 'all'
) {
  const needle = q.trim().toLowerCase()
  return vms.filter((vm) => {
    if (!matchesKind(vm, kind)) return false
    if (!matchesZone(vm, filter)) return false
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
