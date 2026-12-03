import type { UsageAccountRow } from '@/types/panel-usage'
import type { Vm } from '@/types/panel-vm'
import { credTypeLabel, credTypeOf } from '@/lib/cred-type'
import { usedPctOf } from '@/lib/format'
import { windowProbed } from '@/lib/pool-quota'
import { subscriptionSortKey } from '@/lib/subscription-expiry'
import {
  compareSlotOrder,
  isCodexVm,
  platformLabel,
  slotCodeOf,
  slotDisplayTitle,
  slotRawEmail,
} from '@/lib/vm-kind'
import { claudeTier, fleetGroup, vmCredDead, vmFailedAt } from '@/lib/vm-status'
import { vmCacheHitPct, vmTotalCost, vmWindowCosts } from '@/lib/vm-usage'
import { Button } from '@/components/ui/button'
import { PlatformChip } from '@/components/platform-chip'
import { zoneOf, type VmZoneFilter } from '@/features/vm/vm-rack-model'

export { VmOpsSummaryStrip, VmTable } from './vm-list-table'

export type VmSortKey =
  | 'slot'
  | 'name'
  | 'expiry'
  | 'today'
  | 'cache'
  | 'remain'
  | 'status'
  | 'cost7'
  | 'total'

/**
 * 状态优先级：在池 → 受限 → 关闭调用 → 未使用 → 无效凭证 → revoke。
 * cool / quota 是受限，不与在池同级。
 * Gemini 的推理证据单独排列，不参与在池或坏凭证的排序口径。
 */
function statusRank(vm: Vm): number {
  return (
    {
      pool: 0,
      host_verified: 0.25,
      quota_exhausted: 1.25,
      pending: 0.5,
      restricted: 1,
      host_failed: 1.5,
      off: 2,
      none: 3,
      unschedulable: 4,
      bad: 4,
      revoke: 5,
    }[fleetGroup(vm)] ?? 6
  )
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
  const val = (vm: Vm): number | string => {
    switch (key) {
      case 'today':
        return Number(vm.today_cost || 0)
      case 'cost7':
        return vmWindowCosts(vm, accounts).d7
      case 'total':
        return vmTotalCost(vm, accounts)
      // null (no prompt tokens) sorts below a real 0% hit rate
      case 'cache':
        return vmCacheHitPct(vm, accounts) ?? -1
      case 'remain':
        return 100 - usedPctOf(vm, '5h')
      case 'status':
        return statusRank(vm)
      default:
        return slotDisplayTitle(vm).toLowerCase()
    }
  }
  return vms.slice().sort((a, b) => {
    // 无效凭证恒后置，不受排序键与方向影响。按「今日花费 · 北京时间」倒序时一台已吊销
    // 的高消耗槽本来会窜到第一行 —— 它已经不能用了，占着头部只会误导。
    // 组内按失效时间排（最近坏的在前），同样不看排序键。
    const da = vmCredDead(a)
    const db = vmCredDead(b)
    if (da !== db) return da ? 1 : -1
    if (da && db) return deadCmp(a, b)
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
      const ua = Boolean(a.gemini && !windowProbed(a, '5h'))
      const ub = Boolean(b.gemini && !windowProbed(b, '5h'))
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

/**
 * 按状态分区筛选 + 全文搜索。
 * 等级与凭证类型仍参与全文搜索（可以直接搜 "Max" / "OAuth"）。
 * `kind` 切 Claude / GPT 凭证面，默认全部。
 */
export type VmKindFilter = 'all' | 'claude' | 'gpt' | 'gemini'

export function matchesKind(vm: Vm, kind: VmKindFilter): boolean {
  if (kind === 'all') return true
  if (vm.gemini) return kind === 'gemini'
  return isCodexVm(vm) ? kind === 'gpt' : kind === 'claude'
}

export function KindFilterChips({
  vms,
  kind,
  onChange,
  showGemini = false,
}: {
  vms: Vm[]
  kind: VmKindFilter
  onChange: (kind: VmKindFilter) => void
  showGemini?: boolean
}) {
  let claude = 0
  let openai = 0
  let gemini = 0
  for (const vm of vms) {
    if (vm.gemini) gemini += 1
    else if (isCodexVm(vm)) openai += 1
    else claude += 1
  }
  const chips = [
    ['claude', 'claude', claude, '筛选 Claude'],
    ['gpt', 'codex', openai, '筛选 OpenAI'],
    ['gemini', 'gemini', gemini, '筛选 Gemini'],
  ] as const
  return (
    <>
      {chips
        .filter(([key]) => key !== 'gemini' || showGemini)
        .map(([key, chipKind, n, label]) => (
          <Button
            key={key}
            size='sm'
            variant={kind === key ? 'default' : 'outline'}
            aria-pressed={kind === key}
            aria-label={label}
            title={label}
            className='cursor-pointer gap-1.5 transition-colors duration-200'
            onClick={() => onChange(kind === key ? 'all' : key)}
          >
            <PlatformChip kind={chipKind} />
            <span className='tabular-nums'>{n}</span>
          </Button>
        ))}
    </>
  )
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
    if (filter !== 'all' && zoneOf(vm) !== filter) return false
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
