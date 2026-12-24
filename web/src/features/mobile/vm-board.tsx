import { memo, useEffect, useMemo } from 'react'
import type { Vm } from '@/types/panel-vm'
import { Check, ChevronDown, GripVertical } from 'lucide-react'
import { fmtUsd } from '@/lib/format'
import { cn } from '@/lib/utils'
import { slotCodeOf, slotListName } from '@/lib/vm-kind'
import { vmTodayStats } from '@/lib/vm-usage'
import { useNow } from '@/hooks/use-now'
import { useTreeDrag } from '@/features/vm/use-tree-drag'
import { PlatformMark } from '@/features/vm/vm-account-identity'
import type { VmBatchSelection } from '@/features/vm/vm-batch-selection'
import {
  average,
  fleetSummary,
  usageLevel,
  windowLeft,
} from '@/features/vm/vm-brief-model'
import { StateMark } from '@/features/vm/vm-brief-parts'
import { VM_STATES, vmListState } from '@/features/vm/vm-rack-model'
import {
  groupKey,
  type TreeBranch,
  type TreeMove,
} from '@/features/vm/vm-tree-model'
import type { BoardMetric } from './mobile-prefs'

/** 上有顶栏、下有导航和工具条，拖到这么近就开始滚动。 */
const DRAG_EDGE = 150

/** 方格里放得下的编号：`vm-a-08` 写成 `a08`。 */
const shortCode = (code: string) => code.replace(/^vm-/, '').replace('-', '')

/** 费用只留放得进方格的位数。 */
const shortUsd = (cost: number) =>
  cost >= 1000
    ? `$${(cost / 1000).toFixed(1)}k`
    : `$${cost.toFixed(cost > 0 && cost < 10 ? 1 : 0)}`

type TileProps = {
  vm: Vm
  group: string
  metric: BoardMetric
  /** 剩余百分比或今日费用；没有读数时为 null。 */
  value: number | null
  /** 水位高度，0–100。 */
  level: number | null
  showCode: boolean
  /** 不符合当前筛选的留在原位，只是变淡、点不了。 */
  hit: boolean
  open: boolean
  picked?: boolean
  ordering: boolean
  dragging: boolean
  drop?: TreeMove['side']
  onTap: (vm: Vm) => void
}

const Tile = memo(function Tile({
  vm,
  group,
  metric,
  value,
  level,
  showCode,
  hit,
  open,
  picked,
  ordering,
  dragging,
  drop,
  onTap,
}: TileProps) {
  const state = vmListState(vm)
  const code = slotCodeOf(vm)
  const text =
    metric === 'state'
      ? VM_STATES[state].label
      : value == null
        ? '没有读数'
        : metric === 'cost'
          ? `今日 ${fmtUsd(value, 2)}`
          : `${metric.toUpperCase()} 剩余 ${Math.round(value)}%`
  return (
    <button
      type='button'
      className='m-tile'
      data-vm-open={vm.id}
      data-state={state}
      data-metric={metric}
      data-dim={hit ? undefined : ''}
      data-open={open ? '' : undefined}
      data-dragging={dragging ? '' : undefined}
      data-drop={drop}
      data-drag-kind='tile'
      data-drag-id={vm.id}
      data-drag-group={group}
      // 只有选中的那格能拖，其余地方留给滚动。
      data-drag-grip={ordering && picked ? '' : undefined}
      disabled={!hit}
      aria-pressed={picked ?? open}
      aria-label={`${code || slotListName(vm)}，${VM_STATES[state].label}${metric === 'state' ? '' : `，${text}`}`}
      onClick={() => onTap(vm)}
    >
      {level == null ? null : (
        <i
          className='lv'
          data-use={metric === 'cost' ? undefined : usageLevel(level)}
          style={{ height: `${Math.max(level, 3)}%` }}
        />
      )}
      <span className='id'>
        <StateMark state={state} />
        {showCode && code ? shortCode(code) : slotListName(vm)}
      </span>
      {picked && !ordering ? (
        <Check aria-hidden className='size-4' />
      ) : metric === 'state' ? (
        <PlatformMark vm={vm} />
      ) : (
        <b>
          {value == null
            ? '—'
            : metric === 'cost'
              ? shortUsd(value)
              : `${Math.round(value)}%`}
        </b>
      )}
    </button>
  )
})

/** 全景图：一台一格，按机器或厂牌分支；格子的水位就是当前选的指标。 */
export function VmBoard({
  tree,
  hits,
  metric,
  showCode,
  collapsed,
  openId,
  selection,
  ordering,
  orderingId,
  onTap,
  onCollapse,
  onMove,
}: {
  tree: TreeBranch[]
  hits: ReadonlySet<string>
  metric: BoardMetric
  showCode: boolean
  collapsed: readonly string[]
  openId: string | null
  selection?: VmBatchSelection
  /** 正在调整顺序：点一下选中，选中的那格可以拖。 */
  ordering: boolean
  orderingId: string | null
  onTap: (vm: Vm) => void
  onCollapse: (key: string) => void
  onMove: (move: TreeMove) => void
}) {
  const now = useNow()
  const { drag, onPointerDown } = useTreeDrag(onMove, DRAG_EDGE)
  const values = useMemo(() => {
    const out = new Map<string, number | null>()
    for (const { vms } of tree)
      for (const vm of vms)
        out.set(
          vm.id,
          metric === 'state'
            ? null
            : metric === 'cost'
              ? vmTodayStats(vm).today
              : windowLeft(vm, metric, now)
        )
    return out
  }, [tree, metric, now])
  const maxCost = useMemo(
    () => Math.max(0.01, ...[...values.values()].map((value) => value ?? 0)),
    [values]
  )
  // 详情面板占着下半屏，选中的那格要滚到它上面；边距写在样式里。
  useEffect(() => {
    if (!openId) return
    const calm = window.matchMedia('(prefers-reduced-motion: reduce)').matches
    document
      .querySelector(`.m-tile[data-vm-open="${CSS.escape(openId)}"]`)
      ?.scrollIntoView({ block: 'nearest', behavior: calm ? 'auto' : 'smooth' })
  }, [openId])
  return (
    <div
      className='m-board'
      data-ordering={ordering ? '' : undefined}
      data-peek={openId ? '' : undefined}
      onPointerDown={ordering ? onPointerDown : undefined}
    >
      {tree.map((branch) => {
        const shut = collapsed.includes(branch.key)
        const left =
          metric === '5h' || metric === '7d'
            ? average(branch.vms.map((vm) => values.get(vm.id) ?? null))
            : null
        const cost = metric === 'cost' ? fleetSummary(branch.vms).cost : null
        const over =
          drag?.kind === 'branch' && drag.drop?.to === branch.key
            ? drag.drop.side
            : undefined
        return (
          <section
            key={branch.key}
            aria-label={branch.label}
            data-drag-kind='branch'
            data-drag-id={branch.key}
            data-drag-group='branches'
            data-dragging={
              drag?.kind === 'branch' && drag.from === branch.key
                ? ''
                : undefined
            }
            data-drop={over}
          >
            <header>
              <h2>
                <button
                  type='button'
                  aria-expanded={!shut}
                  onClick={() => onCollapse(branch.key)}
                >
                  <ChevronDown
                    aria-hidden
                    className={cn(shut && '-rotate-90')}
                  />
                  <span className='ve-ell'>{branch.label}</span>
                  <small>
                    {branch.vms.length} 台
                    {left == null ? '' : `，平均剩余 ${Math.round(left)}%`}
                    {cost == null ? '' : `，${fmtUsd(cost, 2)}`}
                  </small>
                </button>
              </h2>
              {ordering ? (
                <span data-drag-grip aria-hidden className='grip'>
                  <GripVertical />
                </span>
              ) : null}
            </header>
            {shut ? null : (
              <div className='tiles'>
                {branch.groups.map((group) => {
                  const key = groupKey(branch, group)
                  // 电脑版可以单独收起一个状态组；这里照着收起，点一下展开。
                  if (collapsed.includes(key)) {
                    return (
                      <button
                        key={key}
                        type='button'
                        className='shut'
                        onClick={() => onCollapse(key)}
                      >
                        <StateMark state={group.state} />
                        {VM_STATES[group.state].label} {group.vms.length}{' '}
                        台已收起，点此展开
                      </button>
                    )
                  }
                  return group.vms.map((vm) => {
                    const value = values.get(vm.id) ?? null
                    const picked = ordering
                      ? orderingId === vm.id
                      : selection?.selectedIds.has(vm.id)
                    return (
                      <Tile
                        key={vm.id}
                        vm={vm}
                        group={key}
                        metric={metric}
                        value={value}
                        level={
                          value == null || metric !== 'cost'
                            ? value
                            : (value / maxCost) * 100
                        }
                        showCode={showCode}
                        hit={ordering || hits.has(vm.id)}
                        open={openId === vm.id}
                        picked={picked}
                        ordering={ordering}
                        dragging={drag?.kind === 'tile' && drag.from === vm.id}
                        drop={
                          drag?.kind === 'tile' && drag.drop?.to === vm.id
                            ? drag.drop.side
                            : undefined
                        }
                        onTap={onTap}
                      />
                    )
                  })
                })}
              </div>
            )}
          </section>
        )
      })}
    </div>
  )
}
