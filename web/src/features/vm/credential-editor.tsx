import { lazy, useState, useRef, type RefObject } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { Button } from '@/components/ui/button'
import { meQueryOptions } from '@/features/auth/queries'
import { useSlotDrafts } from './slot-drafts'
import { VmDialog } from './vm-dialog'

const CredentialBody = lazy(() => import('./credential-body'))

/**
 * The one place in the panel that shows credential plaintext.
 * Gated on role==='admin' and only fetched once the dialog is opened —
 * never preloaded with the detail page. See spec/frontend/api-contract.md.
 */
export function CredentialEditorButton({
  vmId,
  vm,
}: {
  vmId: string
  vm?: Vm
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
        onClick={() => setOpen(true)}
      >
        编辑凭证
      </Button>
      <CredentialDialog
        returnFocusRef={trigger}
        vmId={vmId}
        vm={vm}
        open={open}
        onOpenChange={setOpen}
      />
    </>
  )
}

export function CredentialDialog({
  vmId,
  open,
  onOpenChange,
  returnFocusRef,
  vm,
}: {
  vmId: string
  open: boolean
  onOpenChange: (v: boolean) => void
  vm?: Vm
  returnFocusRef?: RefObject<HTMLElement | null>
}) {
  const { drafts, account } = useSlotDrafts(vm ?? { id: vmId })
  return (
    <VmDialog
      title='编辑槽位凭证'
      vm={vm ?? { id: vmId }}
      open={open}
      returnFocusRef={returnFocusRef}
      wide
      onOpenChange={onOpenChange}
    >
      <CredentialBody
        key={account.key}
        vm={vm}
        vmId={vmId}
        account={account}
        drafts={drafts}
        open={open}
        onOpenChange={onOpenChange}
      />
    </VmDialog>
  )
}
