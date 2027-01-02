import { useEffect, useMemo, useState, type RefObject } from 'react'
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
import { availabilityStateOf, claudeTier, vmCredDead } from '@/lib/vm-status'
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
    if (key === 'expiry') {
      const ea = subscriptionSortKey(a)
      const eb = subscriptionSortKey(b)
      if ((ea == null) !== (eb == null)) return ea == null ? 1 : -1
      if (ea !== eb) return sign * ((ea ?? 0) - (eb ?? 0))
      return compareSlotOrder(a, b)
    }
    if (key === 'slot') {
      return sign * compareSlotOrder(a, b)
    }
    if (key === 'remain') {
      const ua = !remain.has(a)
      const ub = !remain.has(b)
      if (ua !== ub) return ua ? 1 : -1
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

export function applyVmOrder(vms: Vm[], ids: readonly string[]): Vm[] {
  const byId = new Map(vms.map((vm) => [vm.id, vm]))
  const kept: Vm[] = []
  for (const id of ids) {
    const vm = byId.get(id)
    if (vm) {
      kept.push(vm)
      byId.delete(id)
    }
  }
  if (!byId.size) return kept
  let i = 0
  return vms
    .slice()
    .sort(compareSlotOrder)
    .map((vm) => (byId.has(vm.id) ? vm : kept[i++]))
}

export type VmOrder = { key: string; ids: string[] }

export function useVmOrder(
  vms: Vm[],
  key: string | null,
  sort: () => Vm[],
  savedRef?: RefObject<VmOrder | null>
) {
  const [order, setOrder] = useState(() => savedRef?.current ?? null)
  useEffect(() => {
    if (savedRef) savedRef.current = order
  }, [savedRef, order])
  const ids = order?.key === key ? order.ids : null
  const restored = useMemo(() => ids && applyVmOrder(vms, ids), [vms, ids])
  if (key === null) {
    if (order) setOrder(null)
    return sort()
  }
  const rows = restored ?? sort()
  if (
    !ids ||
    ids.length !== rows.length ||
    rows.some((vm, i) => ids[i] !== vm.id)
  ) {
    setOrder({ key, ids: rows.map((vm) => vm.id) })
  }
  return rows
}

export function useSortedVms(
  vms: Vm[],
  sort: VmSortKey,
  dir: 'asc' | 'desc',
  revision: number | null,
  table = false
) {
  const byNumber = useMemo(
    () =>
      table || sort === 'slot'
        ? sortVms(vms, 'slot', table ? 'asc' : dir)
        : null,
    [vms, sort, dir, table]
  )
  const sorted = useVmOrder(
    vms,
    sort === 'slot' || revision == null ? null : `${sort}:${dir}:${revision}`,
    () => (sort === 'slot' ? vms : sortVms(vms, sort, dir))
  )
  return byNumber ?? sorted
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
      vm.slot_code,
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
