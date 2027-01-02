import { memo, useMemo, useRef, useState, type KeyboardEvent } from 'react'
import type { Vm } from '@/types/panel-vm'
import { ChevronRight, GripVertical, Layers, Server } from 'lucide-react'
import { fmtNum, fmtUsd } from '@/lib/format'
import { cn } from '@/lib/utils'
import { fmtHealthPct, healthSummary } from '@/lib/vm-health'
import { slotCodeOf, slotDisplayTitle, slotListTip } from '@/lib/vm-kind'
import { seatTitle, vmManuallyOff, vmSessionOccupancy } from '@/lib/vm-status'
import { vmTodayStats } from '@/lib/vm-usage'
import { useNow } from '@/hooks/use-now'
import { Checkbox } from '@/components/ui/checkbox'
import { ActiveVmBadge } from './active-vm-badge'
import { OpenAiDegradationBadge } from './openai-degradation-badge'
import { degradationReason } from './openai-degradation-tooltip'
import { PoolMembershipSummary } from './pool-membership-summary'
import { SchedulableSwitch, vmSchedulableProps } from './schedulable-switch'
import { SlotListLabel } from './slot-number'
import { useTreeDrag } from './use-tree-drag'
import { PlatformMark } from './vm-account-identity'
import { VmActionMenu } from './vm-action-menu'
import { useVmActions } from './vm-actions-context'
import type { VmBatchSelection } from './vm-batch-selection'
import {
  allowedAction,
  average,
  degradationOnly,
  fleetSummary,
  quotaLevel,
  quotaTip,
  shortWait,
  slotQuota,
  slotReason,
  weekTimeLeft,
  windowLeft,
} from './vm-brief-model'
import {
  CodexCreditSummary,
  HealthPulse,
  KernelTag,
  LeftTrack,
  RATE_FG,
  SlotActionButton,
  StateMark,
  TierBadge,
  UsageLegend,
  type OpenSlot,
} from './vm-brief-parts'
import { useVmPerms } from './vm-perms'
import {
  openAiDegradedState,
  VM_STATES,
  vmListState,
  type VmListState,
} from './vm-rack-model'
import {
  groupKey,
  poolMembershipStats,
  rememberTreeTrigger,
  type TreeBranch,
  type TreeGroupBy,
  type TreeMove,
} from './vm-tree-model'
import './vm-tree.css'

const STATES = Object.keys(VM_STATES) as VmListState[]

function TileQuota({
  vm,
  now,
  detail,
}: {
  vm: Vm
  now: number
  detail: boolean
}) {
  const quota = slotQuota(vm, now)
  if (quota.kind === 'text') {
    return (
      <p className='none ve-ell' title={`${quota.title}：${quota.detail}`}>
        {quota.title}
      </p>
    )
  }
  return (
    <div className='meters'>
      {quota.items
        .filter((item) => detail || item.key !== 'fable')
        .map((item) => {
          const week = item.key === '7d'
          return (
            <div key={item.key} className='meter' title={quotaTip(item, now)}>
              <span className='ve-ell'>
                {item.label}
                <span className='sr-only'> 剩余</span>
              </span>
              <LeftTrack
                left={item.left}
                week={week}
                timeLeft={week ? weekTimeLeft(item.reset, now) : null}
              />
              {item.left == null ? (
                <span>{item.note}</span>
              ) : (
                <b data-level={quotaLevel(item.left)}>
                  {Math.round(item.left)}%
                </b>
              )}
              {detail ? (
                <span>
                  {item.left == null ? '' : shortWait(item.reset, now)}
                </span>
              ) : null}
            </div>
          )
        })}
    </div>
  )
}

function TileDetail({ vm, onOpen }: { vm: Vm; onOpen: OpenSlot }) {
  const actions = useVmActions()
  const perms = useVmPerms(actions.perms)
  const readOnly = actions.readOnly === true
  const action = allowedAction(vm, perms, readOnly)
  const health = healthSummary(vm.health_24h)
  const today = vmTodayStats(vm)
  const occ = vmSessionOccupancy(vm)
  return (
    <>
      <div className='pulse' title='近 24 小时请求健康'>
        <HealthPulse raw={vm.health_24h} height={16} />
        <b className={RATE_FG[health.tone]}>{fmtHealthPct(health.pct)}</b>
      </div>
      <div className='facts'>
        <span title='今日请求和花费 · 北京时间'>
          今日 <b>{fmtNum(today.req)}</b> 次 · <b>{fmtUsd(today.today, 2)}</b>
        </span>
        {occ ? (
          <span title={seatTitle(vm)}>
            {occ.kind === 'gemini' ? '在途' : occ.label}{' '}
            <b className={cn(occ.isFull && 'text-[color:var(--status-warn)]')}>
              {occ.used ?? '—'}/{occ.max ?? '不限'}
            </b>
          </span>
        ) : null}
      </div>
      <div className='ops'>
        {action.kind === 'switch' ? (
          <SchedulableSwitch {...vmSchedulableProps(vm)} readOnly={readOnly} />
        ) : (
          <SlotActionButton vm={vm} action={action} onOpen={onOpen} />
        )}
        <VmActionMenu vm={vm} />
      </div>
    </>
  )
}

type TileProps = {
  vm: Vm
  now: number
  detail: boolean
  showSlotCode: boolean
  open: boolean
  selected: boolean
  onOpen: OpenSlot
  onToggle?: VmBatchSelection['onToggle']
  group: string
  poolNames?: readonly string[]
  dragging: boolean
  drop?: TreeMove['side']
}

const Tile = memo(function Tile({
  vm,
  now,
  detail,
  showSlotCode,
  open,
  selected,
  onOpen,
  onToggle,
  group,
  poolNames,
  dragging,
  drop,
}: TileProps) {
  const poolView = poolNames !== undefined
  const state = vmListState(vm)
  const code = slotCodeOf(vm)
  const degraded = openAiDegradedState(vm)
  const reason = [
    degraded && degradationOnly(vm) && !vm.warmup
      ? '模型降级'
      : slotReason(vm, now),
    degraded ? degradationReason(vm.openai_degradation) : null,
  ]
    .filter(Boolean)
    .join(' · ')
  const today = vmTodayStats(vm)
  return (
    <div
      role='listitem'
      data-vm-row={vm.id}
      data-drag-kind={poolView ? undefined : 'tile'}
      data-drag-id={poolView ? undefined : vm.id}
      data-drag-group={group}
      data-state={state}
      data-manual={vmManuallyOff(vm) ? '' : undefined}
      data-open={open ? '' : undefined}
      data-selected={selected ? '' : undefined}
      data-dragging={dragging ? '' : undefined}
      data-drop={drop}
      className='ve-tile'
      onClickCapture={
        poolView
          ? (e) => {
              if (e.currentTarget.contains(e.target as Node))
                rememberTreeTrigger(
                  e.currentTarget.querySelector<HTMLElement>('[data-vm-open]')
                )
            }
          : undefined
      }
      onClick={(e) => {
        const target = e.target as Element
        if (!e.currentTarget.contains(target)) return
        if (target.closest('button, a, input, label, [role="button"]')) return
        if (onToggle) onToggle(vm.id, !poolView && e.shiftKey)
        else onOpen(vm)
      }}
    >
      <div className='top'>
        <StateMark state={state} />
        {showSlotCode && code ? (
          <span data-slot-code={code} className='code'>
            {code}
          </span>
        ) : null}
        {detail ? <TierBadge vm={vm} /> : null}
        {detail ? <ActiveVmBadge vm={vm} /> : null}
        <span className='end'>
          <PlatformMark vm={vm} />
          {onToggle ? (
            <Checkbox
              checked={selected}
              aria-label={`选择 ${slotDisplayTitle(vm)}`}
              onClick={(e) => onToggle(vm.id, !poolView && e.shiftKey)}
            />
          ) : poolView ? null : (
            <span data-drag-grip aria-hidden className='grip'>
              <GripVertical />
            </span>
          )}
        </span>
      </div>
      <div className='flex min-w-0 items-center gap-1'>
        <button
          type='button'
          data-vm-open={vm.id}
          className='name ve-ell'
          title={slotListTip(vm)}
          aria-keyshortcuts={
            poolView ? undefined : 'Alt+ArrowLeft Alt+ArrowRight'
          }
          onClick={() => onOpen(vm)}
        >
          <SlotListLabel vm={vm} />
        </button>
        {poolNames && poolNames.length > 1 ? (
          <span
            className='shrink-0 rounded border bg-muted px-1 text-[11px] font-medium text-foreground tabular-nums'
            title={`所属池：${poolNames.join('、')}`}
            aria-label={`同时属于 ${poolNames.length} 个池：${poolNames.join('、')}`}
          >
            {poolNames.length} 池
          </span>
        ) : null}
      </div>
      <div className='state'>
        <strong>{VM_STATES[state].label}</strong>
        <KernelTag vm={vm} />
        {detail && degraded ? <OpenAiDegradationBadge vm={vm} compact /> : null}
      </div>
      {state !== 'normal' || reason !== '正常' ? (
        <p className='why ve-ell' title={reason}>
          {reason}
        </p>
      ) : detail ? null : (
        <p className='why ve-ell' title='今日请求和花费 · 北京时间'>
          今日 {fmtNum(today.req)} 次 · {fmtUsd(today.today, 2)}
        </p>
      )}
      <TileQuota vm={vm} now={now} detail={detail} />
      <CodexCreditSummary vm={vm} now={now} />
      {detail ? <TileDetail vm={vm} onOpen={onOpen} /> : null}
    </div>
  )
})

function BranchHead({
  branch,
  now,
  groupBy,
  collapsed,
  onCollapse,
}: {
  branch: TreeBranch
  now: number
  groupBy: TreeGroupBy
  collapsed: boolean
  onCollapse: () => void
}) {
  const { vms, label, hint } = branch
  const sum = useMemo(() => fleetSummary(vms), [vms])
  const week = average(vms.map((vm) => windowLeft(vm, '7d', now)))
  const { seats } = sum
  return (
    <header className='head'>
      <span data-drag-grip aria-hidden className='grip'>
        <GripVertical />
      </span>
      <h2>
        <button
          type='button'
          data-branch={branch.key}
          aria-expanded={!collapsed}
          aria-keyshortcuts='Alt+ArrowUp Alt+ArrowDown'
          onClick={onCollapse}
        >
          <ChevronRight aria-hidden className='chev' />
          {groupBy === 'node' ? (
            <Server aria-hidden />
          ) : groupBy === 'pool' ? (
            <Layers aria-hidden />
          ) : (
            <PlatformMark vm={vms[0]} />
          )}
          <span className='ve-ell' title={label}>
            {label}
          </span>
          {hint ? <small className='ve-ell'>{hint}</small> : null}
          <small>{vms.length} 台</small>
        </button>
      </h2>
      <div className='mix'>
        <div aria-hidden className='ve-prop'>
          {STATES.map((state) =>
            sum.counts[state] ? (
              <i
                key={state}
                className={`ve-fill ${state}`}
                style={{ flex: sum.counts[state] }}
              />
            ) : null
          )}
        </div>
        <span>
          {STATES.filter((state) => sum.counts[state])
            .map((state) => `${VM_STATES[state].label} ${sum.counts[state]}`)
            .join(' · ')}
        </span>
      </div>
      <dl>
        <div>
          <dt>7D 平均剩余</dt>
          <dd>
            {week == null ? '—' : `${Math.round(week)}%`}
            <LeftTrack left={week} week />
          </dd>
        </div>
        <div>
          <dt>占位</dt>
          <dd>
            {seats.unknown ? '—' : seats.used}/
            {seats.unlimited ? '不限' : seats.max}
          </dd>
        </div>
        <div>
          <dt>今日</dt>
          <dd>{sum.cost == null ? '—' : fmtUsd(sum.cost, 2)}</dd>
        </div>
      </dl>
    </header>
  )
}

export function VmTree({
  tree,
  groupBy,
  detail,
  showSlotCode,
  collapsed,
  openId,
  selection,
  onOpen,
  onCollapse,
  onMove,
}: {
  tree: TreeBranch[]
  groupBy: TreeGroupBy
  detail: boolean
  showSlotCode: boolean
  collapsed: readonly string[]
  openId: string | null
  selection?: VmBatchSelection
  onOpen: OpenSlot
  onCollapse: (key: string) => void
  onMove: (move: TreeMove) => void
}) {
  const now = useNow()
  const stats = useMemo(
    () => (groupBy === 'pool' ? poolMembershipStats(tree) : null),
    [tree, groupBy]
  )
  const root = useRef<HTMLDivElement>(null)
  const [said, setSaid] = useState('')
  const { drag, onPointerDown } = useTreeDrag(onMove)
  const dropOf = (kind: TreeMove['kind'], id: string) =>
    drag?.kind === kind && drag.drop?.to === id ? drag.drop.side : undefined

  const onKeyDown = (e: KeyboardEvent<HTMLElement>) => {
    const target = e.target as HTMLElement
    const tile = target.hasAttribute('data-vm-open')
    if (!tile && !target.hasAttribute('data-branch')) return
    if (tile && groupBy === 'pool' && e.altKey) return
    const [prev, next] = tile
      ? ['ArrowLeft', 'ArrowRight']
      : ['ArrowUp', 'ArrowDown']
    if (e.key !== prev && e.key !== next) return
    if (!tile && !e.altKey) return
    const step = e.key === next ? 1 : -1
    if (!e.altKey) {
      const all = Array.from(
        root.current?.querySelectorAll<HTMLElement>('[data-vm-open]') ?? []
      )
      const to = all[all.indexOf(target) + step]
      if (!to) return
      e.preventDefault()
      to.focus()
      return
    }
    e.preventDefault()
    const item = target.closest<HTMLElement>('[data-drag-id]')
    const peers = Array.from(
      item?.parentElement?.querySelectorAll<HTMLElement>(
        ':scope > [data-drag-id]'
      ) ?? []
    )
    const at = item ? peers.indexOf(item) : -1
    const to = peers[at + step]
    if (!item || !to) return
    onMove({
      kind: tile ? 'tile' : 'branch',
      from: item.dataset.dragId ?? '',
      to: to.dataset.dragId ?? '',
      side: step > 0 ? 'after' : 'before',
    })
    setSaid(`已移到第 ${at + step + 1} 位，共 ${peers.length} 个`)
    requestAnimationFrame(() => target.focus())
  }

  return (
    <div
      ref={root}
      className='ve-tree'
      data-detail={detail ? '' : undefined}
      data-moving={drag ? '' : undefined}
      onPointerDown={onPointerDown}
      onKeyDown={onKeyDown}
    >
      {stats ? <PoolMembershipSummary stats={stats} /> : null}
      <div className='note'>
        <UsageLegend />
        <span>
          {groupBy === 'pool'
            ? '多池账号在各池分别显示，勾选只计一次。可拖动池名排序，不支持跨行连选'
            : '条是剩余额度，竖线是 7D 剩余时间；拖动方格或分支可调整顺序'}
        </span>
      </div>
      <p aria-live='polite' className='sr-only'>
        {said}
      </p>
      {tree.map((branch) => {
        const closed = collapsed.includes(branch.key)
        return (
          <section
            key={branch.key}
            aria-label={branch.label}
            data-drag-kind='branch'
            data-drag-id={branch.key}
            data-drag-group=''
            data-dragging={
              drag?.kind === 'branch' && drag.from === branch.key
                ? ''
                : undefined
            }
            data-drop={dropOf('branch', branch.key)}
            className='branch'
          >
            <BranchHead
              branch={branch}
              now={now}
              groupBy={groupBy}
              collapsed={closed}
              onCollapse={() => onCollapse(branch.key)}
            />
            {closed
              ? null
              : branch.groups.map((group) => {
                  const key = groupKey(branch, group)
                  const shut = collapsed.includes(key)
                  const label =
                    group.state === 'all'
                      ? '全部'
                      : VM_STATES[group.state].label
                  const picked = selection
                    ? group.vms.filter((vm) => selection.selectedIds.has(vm.id))
                        .length
                    : 0
                  const all = picked === group.vms.length
                  return (
                    <div key={key} className='limb'>
                      <div className='lh'>
                        {selection ? (
                          <Checkbox
                            checked={
                              all ? true : picked ? 'indeterminate' : false
                            }
                            aria-label={
                              group.state === 'all'
                                ? `全选${branch.label}的槽位`
                                : `选择${branch.label}的${label}组`
                            }
                            onCheckedChange={() =>
                              selection.onToggleMany?.(
                                group.vms.map((vm) => vm.id),
                                !all
                              )
                            }
                          />
                        ) : null}
                        <h3>
                          <button
                            type='button'
                            aria-expanded={!shut}
                            onClick={() => onCollapse(key)}
                          >
                            <ChevronRight aria-hidden className='chev' />
                            {group.state !== 'all' && (
                              <StateMark state={group.state} />
                            )}
                            {label} <b>{group.vms.length}</b>
                          </button>
                        </h3>
                      </div>
                      {shut ? null : (
                        <div role='list' className='tiles'>
                          {group.vms.map((vm) => (
                            <Tile
                              key={vm.id}
                              vm={vm}
                              now={now}
                              detail={detail}
                              showSlotCode={showSlotCode}
                              open={openId === vm.id}
                              selected={
                                selection?.selectedIds.has(vm.id) ?? false
                              }
                              onOpen={onOpen}
                              onToggle={selection?.onToggle}
                              group={key}
                              poolNames={stats?.names.get(vm.id)}
                              dragging={
                                drag?.kind === 'tile' && drag.from === vm.id
                              }
                              drop={dropOf('tile', vm.id)}
                            />
                          ))}
                        </div>
                      )}
                    </div>
                  )
                })}
          </section>
        )
      })}
    </div>
  )
}
