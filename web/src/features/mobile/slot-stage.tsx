import { lazy, useMemo, type ReactNode } from 'react'
import type { useVmSlots } from '@/features/vm/use-vm-slots'
import {
  OnceOpened,
  VmActionsProvider,
} from '@/features/vm/vm-actions-provider'
import type { VmBatch } from '@/features/vm/vm-batch'
import {
  renderVmListDialogs,
  type useVmListDialogs,
} from '@/features/vm/vm-list-dialogs'
import { vmPermsFor } from '@/features/vm/vm-perms'
import { VmWriteGuard } from '@/features/vm/vm-write-guard'
import type { OpenedSlot } from './vm-sheet'

const VmSheet = lazy(() =>
  import('./vm-sheet').then((m) => ({ default: m.VmSheet }))
)

/** 待办页和虚拟机页共用：槽位操作、确认弹窗和单台详情。 */
export function SlotStage({
  data,
  dialogs,
  batch,
  showSlotCode = true,
  order,
  peek = false,
  opened,
  onOpen,
  children,
}: {
  data: ReturnType<typeof useVmSlots>
  dialogs: ReturnType<typeof useVmListDialogs>
  batch?: VmBatch
  showSlotCode?: boolean
  order: readonly string[]
  peek?: boolean
  opened: OpenedSlot | null
  onOpen: (next: OpenedSlot | null) => void
  children: ReactNode
}) {
  const { me, slots, vms, readOnly } = data
  const perms = useMemo(() => vmPermsFor(me.data?.role), [me.data?.role])
  return (
    <>
      {readOnly ? null : <VmWriteGuard />}
      <VmActionsProvider
        slots={slots}
        onReset={perms.admin ? dialogs.openReset : undefined}
        onDelete={perms.remove ? dialogs.openDelete : undefined}
      >
        {children}
        <OnceOpened open={opened != null}>
          <VmSheet
            vm={slots.find((vm) => vm.id === opened?.id) ?? null}
            section={opened?.section}
            order={order}
            peek={peek}
            onOpen={onOpen}
            onClose={() => onOpen(null)}
          />
        </OnceOpened>
      </VmActionsProvider>
      {readOnly
        ? null
        : renderVmListDialogs({ dialogs, batch, vms, showSlotCode })}
    </>
  )
}
