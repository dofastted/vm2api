import type { Vm } from '@/types/panel-vm'
import {
  accountUsable,
  availabilityStateOf,
  isRestrictedSchedule,
} from '@/lib/vm-status'

export function isActiveVmPointer(vm: Vm | undefined): boolean {
  return vm?.active === true
}

function slotProcessUp(vm: Vm): boolean {
  const s = String(vm.status || '').toLowerCase()
  if (s === 'stopped' || s === 'dead' || s === 'disabled') return false
  if (!vm.has_token) return false
  return s === 'running' || s === 'ok' || !s
}

export function activeVmReplacementCandidates(
  vms: Vm[],
  excludeId: string
): Vm[] {
  return vms.filter(
    (v) => v.id !== excludeId && v.schedulable !== false && accountUsable(v)
  )
}

export function pickActiveVmReplacement(
  vms: Vm[],
  excludeId: string
): Vm | null {
  const candidates = activeVmReplacementCandidates(vms, excludeId)
  if (!candidates.length) return null
  return candidates.slice().sort((a, b) => {
    const score = (vm: Vm) => {
      let s = 0
      if (slotProcessUp(vm)) s += 4
      if (
        availabilityStateOf(vm) === 'available' &&
        !isRestrictedSchedule(vm)
      ) {
        s += 2
      }
      return s
    }
    const d = score(b) - score(a)
    if (d) return d
    return String(a.id).localeCompare(String(b.id))
  })[0]
}

export type DeleteActiveVmPlan =
  | { kind: 'normal' }
  | { kind: 'sole_active' }
  | { kind: 'switch'; replacement: Vm }
  | { kind: 'blocked' }

export function planDeleteActiveVm(target: Vm, vms: Vm[]): DeleteActiveVmPlan {
  if (!isActiveVmPointer(target)) return { kind: 'normal' }
  const others = vms.filter((v) => v.id !== target.id)
  if (!others.length) return { kind: 'sole_active' }
  const replacement = pickActiveVmReplacement(vms, target.id)
  if (replacement) return { kind: 'switch', replacement }
  return { kind: 'blocked' }
}
