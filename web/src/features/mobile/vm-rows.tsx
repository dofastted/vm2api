import { memo } from 'react'
import type { Vm } from '@/types/panel-vm'
import { Check } from 'lucide-react'
import { slotCodeOf, slotListName } from '@/lib/vm-kind'
import { useNow } from '@/hooks/use-now'
import { degradationReason } from '@/features/vm/openai-degradation-tooltip'
import { PlatformMark } from '@/features/vm/vm-account-identity'
import type { VmBatchSelection } from '@/features/vm/vm-batch-selection'
import {
  degradationOnly,
  quotaLevel,
  slotQuota,
  slotReason,
  weekTimeLeft,
} from '@/features/vm/vm-brief-model'
import {
  CodexCreditSummary,
  KernelTag,
  LeftTrack,
  StateMark,
  TierBadge,
} from '@/features/vm/vm-brief-parts'
import { VirtualRows } from '@/features/vm/vm-brief-virtual'
import { VM_STATES, vmListState } from '@/features/vm/vm-rack-model'

/** 状态原因。OpenAI 的降级只写「模型降级」和检测依据。 */
function rowReason(vm: Vm, now: number): string | null {
  const reason = slotReason(vm, now)
  if (degradationOnly(vm) && !vm.warmup) {
    return ['模型降级', degradationReason(vm.openai_degradation)]
      .filter(Boolean)
      .join(' · ')
  }
  return reason === '正常' ? null : reason
}

function RowQuota({ vm, now }: { vm: Vm; now: number }) {
  const quota = slotQuota(vm, now)
  if (quota.kind === 'text') return <span className='none'>{quota.title}</span>
  const items = quota.items.filter((item) => item.key !== 'fable').slice(0, 2)
  if (items.every((item) => item.left == null)) {
    return <span className='none'>额度{items[0]?.note ?? '未探测'}</span>
  }
  return (
    <span className='m-pair'>
      {items.map(({ key, label, left, note, reset }) => (
        <span key={key} className='m-q'>
          <span className='ve-ell'>
            {label}
            {left != null ? ' 剩余' : ''}
          </span>
          {left == null ? (
            <span className='ve-ell'>{note}</span>
          ) : (
            <>
              <LeftTrack
                left={left}
                week={key === '7d'}
                timeLeft={key === '7d' ? weekTimeLeft(reset, now) : null}
              />
              <b data-level={quotaLevel(left)}>{Math.round(left)}%</b>
            </>
          )}
        </span>
      ))}
    </span>
  )
}

type RowProps = {
  vm: Vm
  now: number
  index: number
  total: number
  showCode: boolean
  open: boolean
  selected: boolean
  onOpen: (vm: Vm) => void
  /** 传了就是批量勾选状态，点一行是勾选。 */
  onToggle?: VmBatchSelection['onToggle']
  measure: (el: Element | null) => void
}

const Row = memo(function Row({
  vm,
  now,
  index,
  total,
  showCode,
  open,
  selected,
  onOpen,
  onToggle,
  measure,
}: RowProps) {
  const state = vmListState(vm)
  const code = showCode ? slotCodeOf(vm) : ''
  const name = slotListName(vm)
  const reason = rowReason(vm, now)
  return (
    <div
      ref={measure}
      role='listitem'
      aria-setsize={total}
      aria-posinset={index + 1}
      data-index={index}
    >
      <button
        type='button'
        className='m-row'
        data-vm-open={vm.id}
        data-open={open ? '' : undefined}
        role={onToggle ? 'checkbox' : undefined}
        aria-checked={onToggle ? selected : undefined}
        onClick={() => (onToggle ? onToggle(vm.id) : onOpen(vm))}
      >
        <span className='l1'>
          {onToggle ? (
            <span aria-hidden className='m-check'>
              {selected ? <Check /> : null}
            </span>
          ) : null}
          <StateMark state={state} />
          <b className='ve-ell'>{code || name}</b>
          <PlatformMark vm={vm} />
          <span className='st' data-state={state}>
            {VM_STATES[state].label}
          </span>
          <KernelTag vm={vm} />
        </span>
        <RowQuota vm={vm} now={now} />
        <CodexCreditSummary vm={vm} now={now} />
        <span className='l2'>
          {reason ? (
            <span className='why' data-state={state}>
              {reason}
            </span>
          ) : null}
          <span className='who'>
            {code ? <span className='ve-ell'>{name}</span> : null}
            <TierBadge vm={vm} />
          </span>
        </span>
      </button>
    </div>
  )
})

/** 手机上的虚拟机列表，一行一台：先是哪台、什么状态、还剩多少额度，原因和账号在下面。 */
export function MobileVmRows({
  vms,
  showCode,
  openId,
  selection,
  onOpen,
}: {
  vms: Vm[]
  showCode: boolean
  openId: string | null
  selection?: VmBatchSelection
  onOpen: (vm: Vm) => void
}) {
  const now = useNow()
  return (
    <div className='m-rows'>
      <VirtualRows
        ids={vms.map((vm) => vm.id)}
        rowHeight={106}
        render={(index, measure) => {
          const vm = vms[index]
          return vm ? (
            <Row
              key={vm.id}
              vm={vm}
              now={now}
              index={index}
              total={vms.length}
              showCode={showCode}
              open={openId === vm.id}
              selected={selection?.selectedIds.has(vm.id) ?? false}
              onOpen={onOpen}
              onToggle={selection?.onToggle}
              measure={measure}
            />
          ) : null
        }}
      />
    </div>
  )
}
