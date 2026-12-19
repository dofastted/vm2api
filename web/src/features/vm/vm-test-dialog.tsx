import type { ReactNode, RefObject } from 'react'
import type { Vm } from '@/types/panel-vm'
import { credTypeOf } from '@/lib/cred-type'
import { isCodexVm } from '@/lib/vm-kind'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { SlotIdentity } from '@/components/platform-chip'
import { VmTestPanel } from '@/features/vm/detail-test-tab'
import { useVmTestChat } from '@/features/vm/use-vm-test-chat'
import { VmTestSchedule } from '@/features/vm/vm-test-schedule'

type TestChat = ReturnType<typeof useVmTestChat>

function ListTestBody({ vm }: { vm: Vm }) {
  const chat = useVmTestChat(vm)
  return <TestBody vm={vm} chat={chat} />
}

function TestBody({
  vm,
  chat,
  schedule,
}: {
  vm: Vm
  chat: TestChat
  schedule?: ReactNode
}) {
  return (
    <VmTestPanel
      {...chat}
      vm={vm}
      credType={credTypeOf(vm)}
      isCodex={isCodexVm(vm)}
      dataplane={vm.resolved_dataplane}
      cragKernelVersion={vm.resolved_crag_kernel_version}
      schedule={
        schedule ?? <VmTestSchedule key={vm.id} vm={vm} models={chat.models} />
      }
    />
  )
}

/** 连通性测试：向当前实例发一条真实测试对话，验证凭证、代理与内核整条链路。 */
export function VmTestDialog({
  vm,
  onOpenChange,
  chat,
  schedule,
  returnFocusRef,
}: {
  vm: Vm | null
  onOpenChange: (open: boolean) => void
  chat?: TestChat
  schedule?: ReactNode
  returnFocusRef?: RefObject<HTMLElement | null>
}) {
  return (
    <Dialog open={vm != null} onOpenChange={onOpenChange}>
      <DialogContent
        className='flex max-h-[88vh] flex-col gap-3 sm:max-w-xl'
        onCloseAutoFocus={(e) => {
          const target = returnFocusRef?.current
          if (target?.isConnected) {
            e.preventDefault()
            target.focus({ preventScroll: true })
          }
        }}
      >
        <DialogHeader>
          <DialogTitle className='flex items-center gap-2 text-base'>
            测试连接
            {vm ? <SlotIdentity vm={vm} compact /> : null}
          </DialogTitle>
          <DialogDescription>
            发送一条真实测试对话，将消耗少量上游额度；确认提交后才会发出请求。
          </DialogDescription>
        </DialogHeader>
        <div className='-me-3 min-h-0 flex-1 overflow-y-auto pe-3'>
          <div className='space-y-3 pb-1'>
            {vm &&
              (chat ? (
                <TestBody vm={vm} chat={chat} schedule={schedule} />
              ) : (
                <ListTestBody key={vm.id} vm={vm} />
              ))}
          </div>
        </div>
      </DialogContent>
    </Dialog>
  )
}
