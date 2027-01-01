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
      desc: `${vm.id} 因降智受限，已暂停${vm.openai_degradation.image_key_available === false ? '文本和生图' : '文本'}请求。解除后会按预热设置重新接普通请求。如果仍然降智，之后检测到会再次受限。${also ? '冷却 / 熔断也会一并清除。' : ''}`,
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
