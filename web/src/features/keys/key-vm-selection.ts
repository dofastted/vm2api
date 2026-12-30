import type { Vm } from '@/types/panel-vm'
import { isCodexVm, platformLabel, slotListTip } from '@/lib/vm-kind'

export type VmPin = { id: string; group: 'anthropic' | 'openai' }

/** 普通用户的列表由服务端按归属过滤。管理员还要限定到表单选中的归属。 */
export function keyVmOptions(
  vms: Vm[],
  isAdmin: boolean,
  ownerId: string | null
) {
  return vms
    .filter(
      (vm) =>
        vm.id.trim() &&
        !vm.gemini &&
        vm.platform !== 'google' &&
        vm.platform !== 'gemini' &&
        !vm.siwc &&
        vm.credential_mode !== 'siwc' &&
        (!isAdmin || (vm.owner_user_id?.trim() || null) === ownerId)
    )
    .map((vm) => {
      const codex = isCodexVm(vm)
      const pin: VmPin = { id: vm.id, group: codex ? 'openai' : 'anthropic' }
      return {
        pin,
        label: `${platformLabel(vm)} · ${slotListTip(vm)}`,
      }
    })
}
