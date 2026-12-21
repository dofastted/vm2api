import { useState, lazy, type ReactNode } from 'react'
import { Clock3, Save, LifeBuoy, CircleAlert } from 'lucide-react'
import { credTypeOf, credTypeLabel } from '@/lib/cred-type'
import { isCodexVm } from '@/lib/vm-kind'
import { useVmTestChat } from './use-vm-test-chat'
import { VmDialog, type VmDialogProps } from './vm-dialog'
import { VmRecoveryDialog } from './vm-recovery-dialog'
import { firstFailingCheck } from './vm-recovery-types'

const VmTestPanel = lazy(() =>
  import('./vm-dialog-panels').then((m) => ({ default: m.VmTestPanel }))
)
const LazySchedule = lazy(() =>
  import('./vm-dialog-panels').then((m) => ({ default: m.VmTestSchedule }))
)

const results = { firstFailingCheck, LifeBuoy, VmRecoveryDialog }
export type TestResultBindings = typeof results
export function VmTestSchedule(
  props: React.ComponentProps<typeof LazySchedule>
) {
  return (
    <LazySchedule
      {...props}
      clockIcon={<Clock3 className='size-4' />}
      saveIcon={<Save />}
    />
  )
}
export function ListTestDialog(props: VmDialogProps) {
  const chat = useVmTestChat(props.vm, props.open)
  const [schedulePending, setSchedulePending] = useState(false)
  return (
    <VmTestDialog
      {...props}
      chat={chat}
      schedulePending={schedulePending}
      keepAlive
      schedule={
        <VmTestSchedule
          vm={props.vm}
          models={chat.models}
          onPendingChange={setSchedulePending}
          active={props.open}
        />
      }
    />
  )
}

export function VmTestDialog({
  chat,
  schedule,
  schedulePending,
  ...props
}: VmDialogProps & {
  chat: ReturnType<typeof useVmTestChat>
  schedule: ReactNode
  schedulePending?: boolean
  keepAlive?: boolean
}) {
  const { vm } = props
  return (
    <VmDialog {...props} title='测试连接'>
      <VmTestPanel
        {...chat}
        resultBindings={results}
        credentialLabel={credTypeLabel(credTypeOf(vm))}
        noticeIcon={<CircleAlert className='size-4 shrink-0' aria-hidden />}
        vm={vm}
        credType={credTypeOf(vm)}
        isCodex={isCodexVm(vm)}
        dataplane={vm.resolved_dataplane}
        cragKernelVersion={vm.resolved_crag_kernel_version}
        schedule={schedule}
        schedulePending={schedulePending}
      />
    </VmDialog>
  )
}
