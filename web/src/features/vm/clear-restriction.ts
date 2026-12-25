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

/** 单台「解除受限 / 清冷却」确认框与成功提示的文案；降智受限时讲清解除后果。 */
export function recoverCopy(vm: Vm): {
  title: string
  desc: string
  confirmText: string
  done: string
} {
  if (vm.gemini) {
    return {
      title: '立即复测模型',
      desc: '使用当前账号测试模型，测试通过后恢复调度。',
      confirmText: '立即复测',
      done: '模型复测完成',
    }
  }
  if (vm.openai_degradation?.restricted === true) {
    const also = vmCooldown(vm) || vmCircuit(vm)
    return {
      title: '解除受限',
      desc: `${vm.id} 因降智受限，现在只接测试和图片请求。解除后会重新接普通请求；如果仍然降智，之后检测到会再次受限。${also ? '冷却 / 熔断也会一并清除。' : ''}`,
      confirmText: '解除受限',
      done: also ? '已解除受限，并清除冷却 / 熔断' : '已解除受限',
    }
  }
  return {
    title: '清除冷却 / 熔断',
    desc: `清除 ${vm.id} 冷却或熔断限制并恢复调度。`,
    confirmText: '确认清除',
    done: '已清除冷却 / 熔断并刷新状态',
  }
}
