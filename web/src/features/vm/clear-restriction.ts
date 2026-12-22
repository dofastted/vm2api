import type { Vm } from '@/types/panel-vm'
import { api } from '@/lib/api'
import {
  isRestrictedSchedule,
  restrictionBadgeText,
  vmCircuit,
  vmCircuitTitle,
  vmCooldown,
  vmCooldownTitle,
} from '@/lib/vm-status'
import { geminiResource } from '@/features/import/gemini-operations'
import { firstRecoverFailure, type RecoverReport } from './vm-recovery-types'

/**
 * 「清冷却」一个按钮收口：清运行时冷却；熔断未关闭时一并重置熔断。
 * 操作员不需要分辨槽位是在冷却还是在熔断。
 */
export async function clearVmRestriction(
  vm: Vm,
  opts?: { clearBan?: boolean }
): Promise<void> {
  const body = JSON.stringify(opts?.clearBan ? { clear_ban: true } : {})
  if (vm.gemini) {
    await api(`${geminiResource(vm.id)}/recover`, {
      method: 'POST',
      body: JSON.stringify({}),
    })
    return
  }
  const id = encodeURIComponent(vm.id)
  if (vm.restriction_reason === 'kernel_faulted') {
    const report = await api<RecoverReport>(`/api/panel/vms/${id}/recover`, {
      method: 'POST',
      body: JSON.stringify({}),
    })
    if (!report.ok) throw new Error(firstRecoverFailure(report).message)
  }
  await api(`/api/panel/vms/${id}/cooldown/clear`, {
    method: 'POST',
    body,
  })
  if (vmCircuit(vm)) {
    await api(`/api/panel/vms/${id}/circuit/reset`, {
      method: 'POST',
      body: JSON.stringify({}),
    })
  }
}

/** 冷却、熔断或受限状态未关闭时返回原因文案；无可恢复的限制返回 null。 */
export function restrictionTitle(vm: Vm): string | null {
  if (vmCircuit(vm)) return vmCircuitTitle(vm)
  if (vmCooldown(vm)) return vmCooldownTitle(vm)
  if (vm.restriction_reason === 'kernel_faulted') {
    return vm.restriction_text?.trim() || '内核故障：自动恢复预算已耗尽'
  }
  if (isRestrictedSchedule(vm)) {
    return vm.restriction_text?.trim() || restrictionBadgeText(vm)
  }
  if (vm.openai_degradation?.restricted) {
    return '模型降级（受限，可手动恢复）'
  }
  return null
}
