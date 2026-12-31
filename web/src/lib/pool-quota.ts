import type { Vm } from '@/types/panel-vm'
import { expiresAtToMs, fableUsedOf, fableWeeklyFull } from '@/lib/fable-status'
import { pct, usedPctOf } from '@/lib/format'
import { isCodexVm } from '@/lib/vm-kind'
import { accountUsable, claudeTier, fablePlanDenied } from '@/lib/vm-status'
import { vmTotalCost } from '@/lib/vm-usage'

export type PoolQuotaSeg = {
  id: string
  name: string
  lifetimeCost: number
  usedPct: number
  probed: boolean
  resetAt: number
}

export type PoolWindow = {
  key: '5h' | '7d' | 'fable'
  label: string
  segs: PoolQuotaSeg[]
  capacity: number
  usedAccounts: number
  remainAccounts: number
  remainPct: number
}

function clampPct(v: unknown): number {
  return Math.max(0, Math.min(100, pct(v)))
}

function buildWindow(
  key: PoolWindow['key'],
  label: string,
  segs: PoolQuotaSeg[]
): PoolWindow {
  segs.sort((a, b) => b.usedPct - a.usedPct)
  const usedAccounts = segs.reduce((s, x) => s + x.usedPct / 100, 0)
  const capacity = segs.length
  const remainAccounts = capacity - usedAccounts
  return {
    key,
    label,
    segs,
    capacity,
    usedAccounts,
    remainAccounts,
    remainPct: capacity ? (remainAccounts / capacity) * 100 : 0,
  }
}

export function poolEligible(vm: Vm): boolean {
  return accountUsable(vm)
}

export function windowProbed(vm: Vm, window: '5h' | '7d'): boolean {
  return Boolean(
    (window === '5h' ? vm.utilization_5h : vm.utilization_7d) != null ||
    vm.codex_usage?.windows?.some(
      (w) => w.id === window && w.used_percent != null
    )
  )
}

export function poolQuota(vms: Vm[]): {
  windows: [PoolWindow, PoolWindow, PoolWindow]
  eligible: number
  withToken: number
} {
  const usable = vms.filter(poolEligible)
  const w5: PoolQuotaSeg[] = []
  const w7: PoolQuotaSeg[] = []
  const wf: PoolQuotaSeg[] = []
  for (const vm of usable) {
    const identity = {
      id: vm.id,
      name: String(vm.name || vm.id),
      lifetimeCost: vmTotalCost(vm),
    }
    w5.push({
      ...identity,
      usedPct: usedPctOf(vm, '5h'),
      probed: windowProbed(vm, '5h'),
      resetAt: expiresAtToMs(vm.reset_5h),
    })
    w7.push({
      ...identity,
      usedPct: usedPctOf(vm, '7d'),
      probed: windowProbed(vm, '7d'),
      resetAt: expiresAtToMs(vm.reset_7d),
    })
    const fb = vm.fable || {}
    const tier = claudeTier(vm)
    if (isCodexVm(vm) || fablePlanDenied(fb) || fb.banned) continue
    const used = fableUsedOf(vm)
    const weeklyFull = fableWeeklyFull(vm)
    const hasWindow =
      used != null || weeklyFull || Boolean(fb.ok) || Boolean(vm.reset_7d_oi)
    if (tier.key !== 'max' && !hasWindow) continue
    wf.push({
      ...identity,
      usedPct: weeklyFull ? 100 : used == null ? 0 : clampPct(used),
      probed: used != null || weeklyFull,
      resetAt: expiresAtToMs(vm.reset_7d_oi),
    })
  }
  return {
    windows: [
      buildWindow('5h', '5h 窗口', w5),
      buildWindow('7d', '7d 窗口', w7),
      buildWindow('fable', 'Fable 7d', wf),
    ],
    eligible: usable.length,
    withToken: vms.filter((v) => v.has_token).length,
  }
}
