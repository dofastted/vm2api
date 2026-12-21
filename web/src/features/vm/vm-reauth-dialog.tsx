import {
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type RefObject,
} from 'react'
import { useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { toast } from 'sonner'
import { isCodexVm } from '@/lib/vm-kind'
import { Button } from '@/components/ui/button'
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
import { restoreDialogFocus } from './dialog-focus'
import { useSessionPanel } from './use-session-panel'

/** 重新授权：按平台复用导入凭证面板（Claude 授权流程 / Codex OAuth 导入）。 */
export function VmReauthDialog({
  vm,
  onOpenChange,
  open = vm != null,
  onNeedProxy,
  onOpenDesktop,
  returnFocusRef,
}: {
  vm: Vm | null
  open?: boolean
  onNeedProxy?: () => void
  onOpenDesktop?: () => void
  returnFocusRef?: RefObject<HTMLElement | null>
  onOpenChange: (open: boolean) => void
}) {
  const qc = useQueryClient()
  const [revision, setRevision] = useState(0)
  const blocked = vm?.can_import_credential === false
  const vmId = vm?.id
  const owner = useMemo(
    () => (vmId && !blocked ? { vmId, revision } : null),
    [vmId, blocked, revision]
  )
  const current = useRef<{ owner: typeof owner; open: boolean } | null>(null)
  useLayoutEffect(() => {
    current.current = { owner, open }
    return () => {
      current.current = null
    }
  }, [owner, open])

  const handleCommitted = async (
    _data: unknown,
    committedId: string,
    what: string
  ) => {
    toast.success(what)
    // 保活面板可在切换弹窗后完成。只重置提交时的会话，刷新始终归原槽位。
    if (owner?.vmId === committedId && current.current?.owner === owner) {
      setRevision(revision + 1)
      if (current.current.open) onOpenChange(false)
    }
    await Promise.all([
      qc.invalidateQueries({
        queryKey: vmQueryOptions(committedId).queryKey,
      }),
      qc.invalidateQueries({
        queryKey: vmsListQueryOptions().queryKey,
      }),
    ])
  }
  const session = useSessionPanel(
    vm && !blocked ? (
      <div key={`${vm.id}-${revision}`}>
        {isCodexVm(vm) ? (
          <CodexCredentialPanel vm={vm} onCommitted={handleCommitted} />
        ) : (
          <CredentialPanel
            vm={vm}
            desktopSupported={Boolean(onOpenDesktop)}
            showConvert={false}
            onCommitted={handleCommitted}
          />
        )}
      </div>
    ) : null
  )
  return (
    <>
      <Dialog open={open} onOpenChange={onOpenChange}>
        <DialogContent
          className='flex max-h-[88vh] flex-col gap-3 sm:max-w-xl'
          onCloseAutoFocus={restoreDialogFocus(returnFocusRef)}
        >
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
            {blocked ? (
              <div className='space-y-3'>
                <p className='text-sm text-muted-foreground'>
                  该槽需要已绑定且健康的 SOCKS5 才能换票。
                </p>
                {onNeedProxy ? (
                  <Button size='sm' onClick={onNeedProxy}>
                    去绑定代理
                  </Button>
                ) : null}
              </div>
            ) : (
              <>
                {onOpenDesktop ? (
                  <Button
                    type='button'
                    size='sm'
                    className='mb-3'
                    variant='outline'
                    onClick={onOpenDesktop}
                  >
                    打开浏览器桌面
                  </Button>
                ) : null}
                {session.outlet}
              </>
            )}
          </div>
        </DialogContent>
      </Dialog>
      {session.panel}
    </>
  )
}
