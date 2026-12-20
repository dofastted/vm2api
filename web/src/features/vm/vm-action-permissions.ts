import type { PanelRole } from '@/types/panel-auth'
import type { Vm } from '@/types/panel-vm'
import { isHostRuntimeVm } from '@/lib/vm-kind'

export function supportsVmTerminal(vm: Vm) {
  return vm.node_platform !== 'darwin' && !isHostRuntimeVm(vm)
}

/** 内核故障的清理链还会调用 /recover，仅有调度权限时不能发起。 */
export function canRecoverVm(
  vm: Pick<Vm, 'restriction_reason'>,
  recover: boolean,
  power: boolean
) {
  return recover && (vm.restriction_reason !== 'kernel_faulted' || power)
}

export type VmBatchPermissions = {
  recover: boolean
  schedule: boolean
  reset: boolean
  delete: boolean
}

/** 对齐后端 panel-acl.mjs：admin 全权；super / user 仅可清冷却/熔断与启停调度。 */
export function batchActionPermissions(
  role: PanelRole | string | null | undefined
): VmBatchPermissions {
  if (role === 'admin') {
    return { recover: true, schedule: true, reset: true, delete: true }
  }
  if (role === 'super' || role === 'user') {
    return { recover: true, schedule: true, reset: false, delete: false }
  }
  return { recover: false, schedule: false, reset: false, delete: false }
}
