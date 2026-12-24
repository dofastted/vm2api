import { lazy, Suspense, useCallback, useRef, useState } from 'react'
import type { Vm } from '@/types/panel-vm'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { OnceOpened } from './vm-actions-provider'
import type { VmBatch } from './vm-batch'
import { useCloseGuard } from './vm-write-guard'

const VmBatchDialog = lazy(() =>
  import('./vm-batch-dialog').then((m) => ({ default: m.VmBatchDialog }))
)
const VmResetDialog = lazy(() =>
  import('./vm-slot-dialogs').then((m) => ({ default: m.VmResetDialog }))
)
const VmDeleteDialog = lazy(() =>
  import('./vm-slot-dialogs').then((m) => ({ default: m.VmDeleteDialog }))
)
const LazyCreateVmBody = lazy(() =>
  import('./create-vm-dialog').then((m) => ({ default: m.CreateVmBody }))
)

/** 列表页的创建、重置和删除弹窗：开着哪个，关掉后焦点还给谁。 */
export function useVmListDialogs() {
  const [resetTarget, setResetTarget] = useState<Vm | null>(null)
  const [deleteTarget, setDeleteTarget] = useState<Vm | null>(null)
  const [createOpen, setCreateOpen] = useState(false)
  const closeCreate = useCloseGuard(setCreateOpen)
  const createTriggerRef = useRef<HTMLElement | null>(null)
  const actionReturnRef = useRef<HTMLElement | null>(null)
  const openCreate = (e?: { currentTarget?: EventTarget | null }) => {
    if (createOpen) return
    const active =
      typeof document !== 'undefined' ? document.activeElement : null
    const target = e?.currentTarget ?? active
    createTriggerRef.current = target instanceof HTMLElement ? target : null
    setCreateOpen(true)
  }
  const openReset = useCallback((vm: Vm, trigger?: HTMLElement | null) => {
    actionReturnRef.current = trigger ?? null
    setResetTarget(vm)
  }, [])
  const openDelete = useCallback((vm: Vm, trigger?: HTMLElement | null) => {
    actionReturnRef.current = trigger ?? null
    setDeleteTarget(vm)
  }, [])
  return {
    openCreate,
    openReset,
    openDelete,
    createOpen,
    setCreateOpen,
    closeCreate,
    createTriggerRef,
    resetTarget,
    setResetTarget,
    deleteTarget,
    setDeleteTarget,
    actionReturnRef,
  }
}

/** 直接画在调用它的页面里，不单独成组件。 */
export function renderVmListDialogs({
  dialogs,
  batch,
  vms,
  showSlotCode,
}: {
  dialogs: ReturnType<typeof useVmListDialogs>
  /** 没有批量操作的页面不传。 */
  batch?: VmBatch
  /** 不含 Gemini 环境的槽位。 */
  vms: Vm[]
  showSlotCode: boolean
}) {
  const {
    createOpen,
    setCreateOpen,
    closeCreate,
    createTriggerRef,
    resetTarget,
    setResetTarget,
    deleteTarget,
    setDeleteTarget,
    actionReturnRef,
  } = dialogs
  return (
    <>
      <OnceOpened open={!!resetTarget}>
        <VmResetDialog
          target={resetTarget}
          showSlotCode={showSlotCode}
          returnFocusRef={actionReturnRef}
          onClose={() => setResetTarget(null)}
        />
      </OnceOpened>
      <OnceOpened open={!!deleteTarget}>
        <VmDeleteDialog
          target={deleteTarget}
          vms={vms}
          showSlotCode={showSlotCode}
          returnFocusRef={actionReturnRef}
          onClose={() => setDeleteTarget(null)}
        />
      </OnceOpened>
      {batch?.action ? (
        <Suspense fallback={null}>
          <VmBatchDialog
            action={batch.action}
            selectedVms={batch.selectedVms}
            allNormalVms={vms}
            onOpenChange={(open) => {
              if (!open) batch.setAction(null)
            }}
            onFinished={batch.drop}
          />
        </Suspense>
      ) : null}
      <Dialog open={createOpen} onOpenChange={closeCreate}>
        <DialogContent
          className='max-h-[90vh] overflow-y-auto sm:max-w-2xl'
          onCloseAutoFocus={(e) => {
            if (!createTriggerRef.current) return
            e.preventDefault()
            createTriggerRef.current.focus()
          }}
        >
          <DialogHeader>
            <DialogTitle>创建槽位</DialogTitle>
            <DialogDescription>
              只建槽。完整导入请用「导入」页。
            </DialogDescription>
          </DialogHeader>
          {createOpen ? (
            <Suspense
              fallback={
                <p
                  role='status'
                  className='py-6 text-center text-sm text-muted-foreground'
                >
                  加载中…
                </p>
              }
            >
              <LazyCreateVmBody onDone={() => setCreateOpen(false)} />
            </Suspense>
          ) : null}
        </DialogContent>
      </Dialog>
    </>
  )
}
