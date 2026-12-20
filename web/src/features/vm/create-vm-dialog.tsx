import { lazy, useLayoutEffect, useRef, useState, type RefObject } from 'react'
import { VmDialog } from './vm-dialog'

const CreateVmBody = lazy(() =>
  import('./create-vm-form').then((m) => ({ default: m.CreateVmBody }))
)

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
  const [session, setSession] = useState(0)
  const trigger = useRef<HTMLElement | null>(null)
  const lastNode = useRef(nodeId)
  useLayoutEffect(() => {
    if (!open) return
    lastNode.current = nodeId
    if (document.activeElement instanceof HTMLElement)
      trigger.current = document.activeElement
  }, [open, nodeId])
  // 集群入口关窗时会清空预选节点。只在切换节点或创建成功时重置草稿。
  const target = open ? nodeId : lastNode.current
  return (
    <VmDialog
      key={`${target ?? ''}:${session}`}
      open={open}
      onOpenChange={onOpenChange}
      title='创建槽位'
      description='只建槽。完整导入和 Gemini 宿主账号请用「导入」页。'
      returnFocusRef={returnFocusRef ?? trigger}
      keepAlive
      wide
    >
      <CreateVmBody
        nodeId={target}
        onDone={() => {
          onOpenChange(false)
          setSession((value) => value + 1)
        }}
      />
    </VmDialog>
  )
}
