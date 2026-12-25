import { useState, type ReactNode } from 'react'
import type { Vm } from '@/types/panel-vm'
import { ChevronLeft, ChevronRight } from 'lucide-react'
import { slotCodeOf, slotListName } from '@/lib/vm-kind'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import {
  SchedulableSwitch,
  vmSchedulableProps,
} from '@/features/vm/schedulable-switch'
import { PlatformMark } from '@/features/vm/vm-account-identity'
import { slotMenuGroups } from '@/features/vm/vm-action-menu'
import { useVmActions } from '@/features/vm/vm-actions-context'
import { allowedAction, slotReason } from '@/features/vm/vm-brief-model'
import {
  SlotActionButton,
  StateMark,
  type SlotSection,
} from '@/features/vm/vm-brief-parts'
import { VmDrawerBody, VmDrawerHead } from '@/features/vm/vm-drawer'
import { useVmPerms } from '@/features/vm/vm-perms'
import { VM_STATES, vmListState } from '@/features/vm/vm-rack-model'
import { useCloseGuard, useWriteBusy } from '@/features/vm/vm-write-guard'
import { BottomSheet } from './bottom-sheet'

export type OpenedSlot = { id: string; section?: SlotSection }

/** 固定在底部的主要操作：眼下该做的那一步，没有就放连通性测试。 */
function MainAction({
  vm,
  now,
  onOpen,
}: {
  vm: Vm
  now: number
  onOpen: (vm: Vm, section?: SlotSection) => void
}) {
  const actions = useVmActions()
  const perms = useVmPerms(actions.perms)
  const action = allowedAction(vm, perms, actions.readOnly === true)
  if (action.kind !== 'switch') {
    return <SlotActionButton vm={vm} action={action} onOpen={onOpen} />
  }
  const test = slotMenuGroups(vm, actions, perms)
    .flat()
    .find((item) => item.key === 'test')
  if (actions.readOnly === true || !test) {
    return <p className='idle'>{slotReason(vm, now)}</p>
  }
  return (
    <Button type='button' onClick={(e) => test.run(e.currentTarget)}>
      <test.icon aria-hidden />
      {test.label}
    </Button>
  )
}

/** 单台详情。内容和电脑版抽屉是同一份，只换了外框和操作的位置。 */
export function VmSheet({
  vm,
  section,
  order,
  onOpen,
  onClose,
}: {
  vm: Vm | null
  section?: SlotSection
  /** 屏幕上从上到下的顺序，用来翻上一台、下一台。 */
  order: readonly string[]
  onOpen: (next: OpenedSlot) => void
  onClose: () => void
}) {
  const now = useNow()
  // 关闭动画期间还要画着最后那台。
  const [last, setLast] = useState(vm)
  if (vm && vm !== last) setLast(vm)
  const shown = vm ?? last
  const readOnly = useVmActions().readOnly === true
  const guard = useCloseGuard((open) => {
    if (!open) onClose()
  })
  const busy = useWriteBusy()
  if (!shown) return null
  const at = order.indexOf(shown.id)
  const code = slotCodeOf(shown)
  const state = vmListState(shown)
  const step = (label: string, to: number, icon: ReactNode) => (
    <button
      type='button'
      className='m-x'
      aria-label={label}
      disabled={at < 0 || order[to] == null}
      onClick={() => {
        const id = order[to]
        if (id != null && !busy('切换')) onOpen({ id })
      }}
    >
      {icon}
    </button>
  )
  const steps = order.length > 1 && (
    <>
      {step('上一台', at - 1, <ChevronLeft aria-hidden />)}
      {step('下一台', at + 1, <ChevronRight aria-hidden />)}
    </>
  )
  const openSection = (next: Vm, to?: SlotSection) =>
    onOpen({ id: next.id, section: to })
  return (
    <BottomSheet
      open={vm != null}
      onOpenChange={guard}
      className='m-vm'
      title={
        <span className='flex items-center gap-2'>
          <PlatformMark vm={shown} />
          <span className='ve-ell'>{code || slotListName(shown)}</span>
        </span>
      }
      description={
        <span className='ve-ell block'>
          <StateMark state={state} /> {VM_STATES[state].label}
          {code ? `，${slotListName(shown)}` : ''}
        </span>
      }
      onCloseAutoFocus={(e) => {
        e.preventDefault()
        document
          .querySelector<HTMLElement>(
            `[data-vm-open="${CSS.escape(shown.id)}"]`
          )
          ?.focus({ preventScroll: true })
      }}
      footer={
        <>
          {steps}
          <MainAction
            key={shown.id}
            vm={shown}
            now={now}
            onOpen={openSection}
          />
        </>
      }
    >
      <VmDrawerBody
        key={shown.id}
        vm={shown}
        now={now}
        section={section}
        lead={
          <div className='lead'>
            <VmDrawerHead
              vm={shown}
              now={now}
              actionInFoot
              onOpen={openSection}
            />
            {readOnly ? null : (
              <div className='m-line'>
                <span>
                  {state === 'unavailable' ? '未参与调度' : '参与调度'}
                </span>
                <SchedulableSwitch {...vmSchedulableProps(shown)} />
              </div>
            )}
          </div>
        }
      />
    </BottomSheet>
  )
}
