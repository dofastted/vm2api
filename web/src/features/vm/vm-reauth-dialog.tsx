import { useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { toast } from 'sonner'
import { isCodexVm } from '@/lib/vm-kind'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { SlotIdentity } from '@/components/platform-chip'
import { CodexCredentialPanel } from '@/features/vm/codex-credential-panel'
import { CredentialPanel } from '@/features/vm/credential-panel'
import { vmQueryOptions, vmsListQueryOptions } from '@/features/vm/queries'

/** 重新授权：按平台复用导入凭证面板（Claude 授权流程 / Codex OAuth 导入）。 */
export function VmReauthDialog({
  vm,
  onOpenChange,
}: {
  vm: Vm | null
  onOpenChange: (open: boolean) => void
}) {
  const qc = useQueryClient()
  const handleCommitted = async (
    _data: unknown,
    vmId: string,
    what: string
  ) => {
    toast.success(what)
    onOpenChange(false)
    await Promise.all([
      qc.invalidateQueries({
        queryKey: vmQueryOptions(vmId).queryKey,
      }),
      qc.invalidateQueries({
        queryKey: vmsListQueryOptions().queryKey,
      }),
    ])
  }
  return (
    <Dialog open={vm != null} onOpenChange={onOpenChange}>
      <DialogContent className='flex max-h-[88vh] flex-col gap-3 sm:max-w-xl'>
        <DialogHeader>
          <DialogTitle className='flex items-center gap-2 text-base'>
            重新授权
            {vm ? <SlotIdentity vm={vm} compact /> : null}
          </DialogTitle>
          <DialogDescription>
            生成授权链接或导入凭证，写入后覆盖当前槽位的令牌。
          </DialogDescription>
        </DialogHeader>
        <div className='-me-3 min-h-0 flex-1 overflow-y-auto pe-3'>
          {vm ? (
            isCodexVm(vm) ? (
              <CodexCredentialPanel
                key={vm.id}
                vm={vm}
                onCommitted={handleCommitted}
              />
            ) : (
              <CredentialPanel
                key={vm.id}
                vm={vm}
                showConvert={false}
                onCommitted={handleCommitted}
              />
            )
          ) : null}
        </div>
      </DialogContent>
    </Dialog>
  )
}
