import type { RefObject } from 'react'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { BlockLeave } from '@/components/block-leave'
import { CreateVmForm, useCreateVmDraft } from '@/features/vm/create-vm-form'
import { useCloseGuard } from '@/features/vm/vm-write-guard'

/**
 * 槽位页的快捷创建。完整的「创建 → 出口 → 账号 → 上线」在导入页；
 * 这里只建槽，可选创建后直接开机 / 分配出口。
 */
export function CreateVmDialog({
  open,
  onOpenChange,
  nodeId,
  returnFocusRef,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  /** 预选放在哪台机器（集群页「在这台机器上新建槽」）；空 = 本机。 */
  nodeId?: string
  returnFocusRef?: RefObject<HTMLElement | null>
}) {
  const guardedClose = useCloseGuard(onOpenChange)
  return (
    <Dialog open={open} onOpenChange={guardedClose}>
      <DialogContent
        className='max-h-[90vh] overflow-y-auto sm:max-w-2xl'
        onCloseAutoFocus={(e) => {
          if (!returnFocusRef?.current) return
          e.preventDefault()
          returnFocusRef.current.focus()
        }}
      >
        <DialogHeader>
          <DialogTitle>创建槽位</DialogTitle>
          <DialogDescription>
            只建槽。要一路导入账号到上线，用「导入」页。
          </DialogDescription>
        </DialogHeader>
        {open ? (
          <CreateVmBody nodeId={nodeId} onDone={() => onOpenChange(false)} />
        ) : null}
      </DialogContent>
    </Dialog>
  )
}

// 每次打开都是新草稿：关闭即卸载，不残留上次的选择。
export function CreateVmBody({
  nodeId,
  onDone,
}: {
  nodeId?: string
  onDone: () => void
}) {
  const draft = useCreateVmDraft({ onCreated: onDone, nodeId })
  return (
    <>
      {draft.create.isPending ? <BlockLeave /> : null}
      <CreateVmForm draft={draft} variant='dialog' onCancel={onDone} />
    </>
  )
}
