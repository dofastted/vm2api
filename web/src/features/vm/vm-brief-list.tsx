import {
  lazy,
  memo,
  Suspense,
  useRef,
  type MouseEvent,
  type ReactNode,
} from 'react'
import type { Vm } from '@/types/panel-vm'
import { fmtNum, fmtUsd } from '@/lib/format'
import { resolveSubscriptionExpiry } from '@/lib/subscription-expiry'
import { cn } from '@/lib/utils'
import { fmtHealthPct, healthSummary } from '@/lib/vm-health'
import {
  slotCodeOf,
  slotDisplayTitle,
  slotListName,
  slotListTip,
} from '@/lib/vm-kind'
import { seatTitle, vmManuallyOff, vmSessionOccupancy } from '@/lib/vm-status'
import { vmTodayStats } from '@/lib/vm-usage'
import { useIsMobile } from '@/hooks/use-mobile'
import { useNow } from '@/hooks/use-now'
import {
  LIST_VIRTUALIZE_THRESHOLD,
  useIsomorphicLayoutEffect,
} from '@/hooks/virtual-layout'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import { GeminiMockBadge, SupplierBadge } from '@/features/afo/supplier-badge'
import { ActiveVmBadge } from './active-vm-badge'
import { OpenAiDegradationBadge } from './openai-degradation-badge'
import { degradationKey } from './openai-degradation-state'
import { SchedulableSwitch, vmSchedulableProps } from './schedulable-switch'
import { SubscriptionExpiryBadge } from './subscription-expiry-badge'
import { PlatformMark, SlotCodeBadge } from './vm-account-identity'
import { VmActionMenu } from './vm-action-menu'
import { useVmActions } from './vm-actions-context'
import type { VmBatchSelection } from './vm-batch-selection'
import {
  allowedAction,
  degradationSaysItAll,
  slotReason,
  type SlotGroup,
} from './vm-brief-model'
import {
  CodexCreditSummary,
  HealthPulse,
  KernelTag,
  QuotaSummary,
  RATE_FG,
  SlotActionButton,
  StateMark,
  TierBadge,
  type OpenSlot,
} from './vm-brief-parts'
import { VmRentedMark } from './vm-owner-line'
import { useVmPerms } from './vm-perms'
import { VM_STATES, vmListState } from './vm-rack-model'

// 大列表才需要虚拟化库；只有个别槽位才有自动停调标记。
const VirtualRows = lazy(() =>
  import('./vm-brief-virtual').then((m) => ({ default: m.VirtualRows }))
)
const AutoStopBadge = lazy(() =>
  import('./auto-stop-badge').then((m) => ({ default: m.AutoStopBadge }))
)

/** 虚拟化代码下载期间先画这么多行，其余用等高的空白占位。 */
const FALLBACK_ROWS = 12

type RowProps = {
  vm: Vm
  now: number
  showSlotCode: boolean
  open: boolean
  selected: boolean
  onOpen: OpenSlot
  /** 传了就是批量勾选状态，点整行也是勾选。 */
  onToggle?: VmBatchSelection['onToggle']
  /** 组内第几行，从 0 起。 */
  index: number
  total: number
  measure?: (el: Element | null) => void
  extra?: SlotExtraRender
}

/** 手机上的详细运维：卡片下面接着画的其余字段。引用要稳定，否则每行都会重画。 */
export type SlotExtraRender = (vm: Vm, now: number) => ReactNode

const BriefRow = memo(function BriefRow({
  vm,
  now,
  showSlotCode,
  open,
  selected,
  onOpen,
  onToggle,
  index,
  total,
  measure,
  extra,
}: RowProps) {
  const actions = useVmActions()
  const perms = useVmPerms(actions.perms)
  const state = vmListState(vm)
  const code = slotCodeOf(vm)
  const reason = slotReason(vm, now)
  const readOnly = actions.readOnly === true
  const action = allowedAction(vm, perms, readOnly)
  const health = healthSummary(vm.health_24h)
  const today = vmTodayStats(vm)
  const occ = vmSessionOccupancy(vm)
  const queued = Number(vm.queue_depth) || 0
  const expiry = resolveSubscriptionExpiry(vm, now)
  const deg = degradationKey(vm.openai_degradation ?? null)
  const autoStop =
    vm.auto_stop?.state === 'pending' || vm.auto_stop?.state === 'completed'
      ? vm.auto_stop
      : null
  const onRow = (e: MouseEvent<HTMLElement>) => {
    const target = e.target as Element
    // 菜单挂在 body 上，但 React 事件仍会冒泡到这一行。
    if (!e.currentTarget.contains(target)) return
    if (target.closest('button, a, input, label, [role="button"]')) return
    if (window.getSelection()?.toString()) return
    if (onToggle) onToggle(vm.id, e.shiftKey)
    else onOpen(vm)
  }
  return (
    <div
      ref={measure}
      role='listitem'
      aria-setsize={total}
      aria-posinset={index + 1}
      data-index={index}
      data-vm-row={vm.id}
      data-last={index === total - 1 ? '' : undefined}
      data-open={open ? '' : undefined}
      data-selected={selected ? '' : undefined}
      className='ve-row ve-grid'
      onClick={onRow}
    >
      {onToggle ? (
        <span className='pick flex'>
          <Checkbox
            checked={selected}
            aria-label={`选择 ${slotDisplayTitle(vm)}`}
            onClick={(e) => onToggle(vm.id, e.shiftKey)}
          />
        </span>
      ) : null}
      <span className='mark flex'>
        <StateMark state={state} />
        <span className='sr-only'>{VM_STATES[state].label}</span>
      </span>
      <div className='ve-who'>
        <PlatformMark vm={vm} />
        <div className='l1'>
          <button
            type='button'
            data-vm-open={vm.id}
            className='em ve-ell'
            title={slotListTip(vm)}
            onClick={() => onOpen(vm)}
          >
            {slotListName(vm)}
          </button>
          <TierBadge vm={vm} />
          <KernelTag vm={vm} />
          <ActiveVmBadge vm={vm} />
        </div>
        <div className='l2'>
          {showSlotCode && code ? <SlotCodeBadge code={code} /> : null}
          {degradationSaysItAll(vm) ? null : (
            <span
              className='ve-reason ve-ell'
              data-state={state}
              data-manual={vmManuallyOff(vm) ? '' : undefined}
              title={reason}
            >
              {reason}
            </span>
          )}
          {deg === 'restricted' || deg === 'degraded' ? (
            <OpenAiDegradationBadge vm={vm} compact />
          ) : null}
          <span className='ve-rest'>
            {readOnly ? null : (
              <>
                <GeminiMockBadge vm={vm} compact />
                {/* 快到期才提醒，平时在抽屉和详细表里看。 */}
                {expiry && expiry.tone !== 'muted' ? (
                  <SubscriptionExpiryBadge vm={vm} now={now} compact />
                ) : null}
                <SupplierBadge
                  vm={vm}
                  compact
                  showUntagged={actions.isAfoMode}
                  onClick={
                    actions.openSupplierTag
                      ? () => actions.openSupplierTag?.(vm)
                      : undefined
                  }
                />
              </>
            )}
            <VmRentedMark vm={vm} />
          </span>
        </div>
        {/* 倒计时较长，单独一行，不挤掉停用原因。 */}
        {autoStop ? (
          <div className='l3'>
            <Suspense fallback={null}>
              <AutoStopBadge
                vmId={vm.id}
                isGemini={Boolean(vm.gemini)}
                autoStop={autoStop}
                canCancel={!readOnly && (perms.power || perms.admin)}
                compact
              />
            </Suspense>
          </div>
        ) : null}
      </div>
      <div className='quota'>
        <QuotaSummary vm={vm} now={now} />
        <CodexCreditSummary vm={vm} now={now} />
      </div>
      <div className='ve-health'>
        <HealthPulse raw={vm.health_24h} />
        <div className='ve-two mt-1'>
          <span>{health.req ? `${fmtNum(health.req)} 次` : '无请求'}</span>
          <b className={RATE_FG[health.tone]}>{fmtHealthPct(health.pct)}</b>
        </div>
      </div>
      <div>
        <div className='ve-two'>
          <b title='今日请求 · 北京时间'>{fmtNum(today.req)} 次</b>
          <b title='今日花费 · 北京时间'>{fmtUsd(today.today, 2)}</b>
        </div>
        <div className='ve-two mt-1'>
          {occ ? (
            <span title={seatTitle(vm)}>
              {occ.kind === 'gemini' ? '在途' : occ.label}{' '}
              <span
                className={cn(occ.isFull && 'text-[color:var(--status-warn)]')}
              >
                {occ.used ?? '—'}/{occ.max ?? '不限'}
              </span>
            </span>
          ) : (
            <span>—</span>
          )}
          {queued ? (
            <span className='text-[color:var(--status-warn)]'>
              排队 {queued}
            </span>
          ) : null}
        </div>
      </div>
      <div className='ve-ops'>
        {action.kind === 'switch' ? (
          <span className='flex items-center gap-2 text-xs text-muted-foreground'>
            <SchedulableSwitch
              {...vmSchedulableProps(vm)}
              readOnly={readOnly}
            />
            {state === 'unavailable' ? '未调度' : '调度中'}
          </span>
        ) : (
          <SlotActionButton vm={vm} action={action} onOpen={onOpen} />
        )}
        <Button
          type='button'
          size='sm'
          variant='ghost'
          aria-label={`${slotDisplayTitle(vm)} 详情`}
          onClick={() => onOpen(vm)}
        >
          详情
        </Button>
        <VmActionMenu vm={vm} />
      </div>
      {extra?.(vm, now)}
    </div>
  )
})

function groupNote({ state, attention }: SlotGroup, readOnly: boolean): string {
  if (state === 'normal') return '正在参与调度'
  if (state === 'restricted') {
    return readOnly ? '多数会自动恢复' : '多数会自动恢复，也可手动解除'
  }
  return attention ? `${attention} 台需人工处理` : '已手动暂停'
}

function GroupHead({
  group,
  selection,
}: {
  group: SlotGroup
  selection?: VmBatchSelection
}) {
  const readOnly = useVmActions().readOnly === true
  const { state, vms } = group
  const label = VM_STATES[state].label
  const picked = selection
    ? vms.filter((vm) => selection.selectedIds.has(vm.id)).length
    : 0
  const all = picked === vms.length
  return (
    <div className='ve-gh ve-grid'>
      {selection ? (
        <span className='flex'>
          <Checkbox
            checked={all ? true : picked ? 'indeterminate' : false}
            aria-label={`选择${label}组`}
            onCheckedChange={() =>
              selection.onToggleMany?.(
                vms.map((vm) => vm.id),
                !all
              )
            }
          />
        </span>
      ) : null}
      <span className='flex'>
        <StateMark state={state} />
      </span>
      <h2>
        {label} {vms.length}
        <small className='ve-ell'>{groupNote(group, readOnly)}</small>
      </h2>
      <span className='col'>剩余额度</span>
      <span className='col ve-health'>24h 健康</span>
      <span className='col'>今日与占用</span>
      <span className='col' />
    </div>
  )
}

/** 平板宽度下应用顶栏会换行变高，组头按它的实际高度吸顶，才不会被盖住。 */
function useStickyTop() {
  const ref = useRef<HTMLDivElement>(null)
  useIsomorphicLayoutEffect(() => {
    const list = ref.current
    const header = document.querySelector<HTMLElement>('.header-fixed')
    if (!list || !header || typeof ResizeObserver === 'undefined') return
    const observer = new ResizeObserver(() =>
      list.style.setProperty('--ve-top', `${header.offsetHeight}px`)
    )
    observer.observe(header)
    return () => observer.disconnect()
  }, [])
  return ref
}

/** 简明巡检：按状态分组的宽行列表，组头吸顶；窄屏每台一张卡。 */
export function VmBriefList({
  groups,
  showSlotCode,
  openId,
  selection,
  onOpen,
  extra,
}: {
  groups: SlotGroup[]
  showSlotCode: boolean
  /** 抽屉里正开着的那台。 */
  openId: string | null
  selection?: VmBatchSelection
  onOpen: OpenSlot
  extra?: SlotExtraRender
}) {
  const now = useNow()
  const ref = useStickyTop()
  const rowHeight = useIsMobile() ? (extra ? 480 : 210) : 75
  const count = groups.reduce((sum, group) => sum + group.vms.length, 0)
  return (
    <div
      ref={ref}
      className='ve-list'
      data-picking={selection ? '' : undefined}
    >
      {groups.map((group) => {
        const { state, vms } = group
        const render = (
          index: number,
          measure?: (el: Element | null) => void
        ) => {
          const vm = vms[index]
          return vm ? (
            <BriefRow
              key={vm.id}
              vm={vm}
              now={now}
              showSlotCode={showSlotCode}
              open={openId === vm.id}
              selected={selection?.selectedIds.has(vm.id) ?? false}
              onOpen={onOpen}
              onToggle={selection?.onToggle}
              index={index}
              total={vms.length}
              measure={measure}
              extra={extra}
            />
          ) : null
        }
        return (
          <section key={state} aria-label={VM_STATES[state].label}>
            <GroupHead group={group} selection={selection} />
            {count > LIST_VIRTUALIZE_THRESHOLD ? (
              <Suspense
                fallback={
                  <div role='list'>
                    {vms
                      .slice(0, FALLBACK_ROWS)
                      .map((_, index) => render(index))}
                    <div
                      aria-hidden
                      style={{
                        height:
                          Math.max(0, vms.length - FALLBACK_ROWS) * rowHeight,
                      }}
                    />
                  </div>
                }
              >
                <VirtualRows
                  ids={vms.map((vm) => vm.id)}
                  rowHeight={rowHeight}
                  render={render}
                />
              </Suspense>
            ) : (
              <div role='list'>{vms.map((_, index) => render(index))}</div>
            )}
          </section>
        )
      })}
    </div>
  )
}
