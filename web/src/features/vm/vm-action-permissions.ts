import type { PanelRole } from '@/types/panel-auth'
import type { Vm } from '@/types/panel-vm'
import { isHostRuntimeVm } from '@/lib/vm-kind'

export function supportsVmTerminal(vm: Vm) {
  return vm.node_platform !== 'darwin' && !isHostRuntimeVm(vm)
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
