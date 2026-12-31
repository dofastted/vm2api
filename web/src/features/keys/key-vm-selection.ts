import type { Vm } from '@/types/panel-vm'
import { isCodexVm, platformLabel, slotListTip } from '@/lib/vm-kind'
import { vmListState } from '@/features/vm/vm-rack-model'

export type VmPin = { id: string; group: 'anthropic' | 'openai' }

export type KeyVmStatus = 'normal' | 'restricted' | 'unavailable' | 'empty'

const STATUS_RANK: Record<KeyVmStatus, number> = {
  normal: 0,
  restricted: 1,
  unavailable: 2,
  empty: 3,
}

const STATUS_TEXT: Record<KeyVmStatus, string | null> = {
  normal: null,
  restricted: '受限',
  unavailable: '不可用',
  empty: '未导入凭证',
}

function resolveVmStatus(vm: Vm): KeyVmStatus {
  if (vm.has_token === false) return 'empty'
  const state = vmListState(vm)
  if (state === 'restricted') return 'restricted'
  if (state === 'unavailable') return 'unavailable'
  return 'normal'
}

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
    .map((vm, index) => {
      const codex = isCodexVm(vm)
      const pin: VmPin = { id: vm.id, group: codex ? 'openai' : 'anthropic' }
      const status = resolveVmStatus(vm)
      return {
        pin,
        label: `${platformLabel(vm)} · ${slotListTip(vm)}`,
        status,
        statusText: STATUS_TEXT[status],
        index,
      }
    })
    .sort(
      (a, b) =>
        STATUS_RANK[a.status] - STATUS_RANK[b.status] || a.index - b.index
    )
    .map(({ pin, label, status, statusText }) => ({
      pin,
      label,
      status,
      statusText,
    }))
}
