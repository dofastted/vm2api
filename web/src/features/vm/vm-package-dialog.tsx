import { lazy, useState, useRef, type RefObject } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { Button } from '@/components/ui/button'
import { meQueryOptions } from '@/features/auth/queries'
import { useSlotDrafts, type JsonDrafts } from './slot-drafts'
import { VmDialog } from './vm-dialog'

const VmPackageEditor = lazy(() => import('./vm-package-editor'))
export function VmPackageButton({
  vmId,
  vm,
  className,
}: {
  vmId: string
  vm?: Vm
  className?: string
}) {
  const me = useQuery(meQueryOptions())
  const [open, setOpen] = useState(false)
  const trigger = useRef<HTMLButtonElement>(null)
  if (me.data?.role !== 'admin') return null
  return (
    <>
      <Button
        ref={trigger}
        size='sm'
        variant='outline'
        className={className}
        onClick={() => setOpen(true)}
      >
        完整虚拟机信息
      </Button>
      <VmPackageDialog
        returnFocusRef={trigger}
        vmId={vmId}
        vm={vm}
        open={open}
        onOpenChange={setOpen}
      />
    </>
  )
}

export function VmPackageDialog({
  vmId,
  kind = 'vm',
  open,
  onOpenChange,
  returnFocusRef,
  vm,
  drafts,
}: {
  vmId: string
  kind?: 'vm' | 'gemini'
  open: boolean
  onOpenChange: (v: boolean) => void
  vm?: Vm
  drafts?: JsonDrafts
  returnFocusRef?: RefObject<HTMLElement | null>
}) {
  const { account, drafts: localDrafts } = useSlotDrafts(
    vm ?? { id: vmId },
    drafts
  )
  return (
    <VmDialog
      title={kind === 'gemini' ? '导出 Gemini 完整环境包' : '完整虚拟机信息'}
      vm={vm ?? { id: vmId }}
      open={open}
      returnFocusRef={returnFocusRef}
      wide
      onOpenChange={onOpenChange}
    >
      <VmPackageEditor
        key={account.key}
        account={account}
        vmId={vmId}
        vm={vm}
        kind={kind}
        open={open}
        onOpenChange={onOpenChange}
        drafts={localDrafts}
      />
    </VmDialog>
  )
}
