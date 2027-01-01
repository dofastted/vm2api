import { type RefObject, useEffect, useRef } from 'react'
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

export function CreateVmDialog({
  open,
  onOpenChange,
  nodeId,
  returnFocusRef,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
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

export function CreateVmBody({
  nodeId,
  onDone,
}: {
  nodeId?: string
  onDone: () => void
}) {
  const draft = useCreateVmDraft({ onCreated: onDone, nodeId })
  const form = useRef<HTMLDivElement>(null)
  const lastExit = useRef(draft.exit.value)
  useEffect(() => {
    if (lastExit.current === draft.exit.value) return
    lastExit.current = draft.exit.value
    const body = form.current?.parentElement
    if (body) body.scrollTop = body.scrollHeight
  }, [draft.exit.value])
  return (
    <div ref={form} className='contents'>
      {draft.create.isPending ? <BlockLeave /> : null}
      <CreateVmForm draft={draft} variant='dialog' onCancel={onDone} />
    </div>
  )
}
