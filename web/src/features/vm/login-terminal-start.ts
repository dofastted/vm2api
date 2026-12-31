import type { Vm } from '@/types/panel-vm'
import { api } from '@/lib/api'

export async function prepareLoginTerminal(vm: Vm): Promise<void> {
  const hasExit = vm.can_import_credential ?? !!(vm.proxy?.host || vm.proxy_id)
  if (!hasExit) throw new Error('请先为槽位绑定出口，再打开官方登录终端')

  if (vm.status?.toLowerCase() === 'running') return

  await api(`/api/panel/vms/${encodeURIComponent(vm.id)}/start`, {
    method: 'POST',
  })
}
