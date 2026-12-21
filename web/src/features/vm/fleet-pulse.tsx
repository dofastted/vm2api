import { useMemo } from 'react'
import type { UsageAccountRow } from '@/types/panel-usage'
import type { ViewerUsage, Vm } from '@/types/panel-vm'
import { fmtNum, fmtUsd } from '@/lib/format'
import { cn } from '@/lib/utils'
import { isRestrictedSchedule } from '@/lib/vm-status'
import { sumVmLifetimeUsage, vmTodayStats, vmWeekOutcome } from '@/lib/vm-usage'
import { useNow } from '@/hooks/use-now'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import {
  ZONES,
  emptyZoneCounts,
  vmWindows,
  zoneOf,
  type VmZone,
  type VmZoneFilter,
} from '@/features/vm/vm-rack-model'

/** 7d 余量直方图的档位。越靠左越危险，和用量条的风险轴同向。 */
const HEADROOM_BUCKETS: { label: string; color: string }[] = [
  { label: '0', color: 'var(--status-bad-solid)' },
  { label: '20', color: 'var(--status-warn-solid)' },
  { label: '40', color: 'var(--status-caution-solid)' },
  { label: '60', color: 'var(--status-ok-solid)' },
  { label: '80', color: 'var(--status-ok-solid)' },
]

type Pulse = {
  total: number
  counts: Record<VmZone, number>
  restricted: number
  /** 有票槽位的 7d 余量，按 20% 一档分桶。 */
  headroom: number[]
  headroomMedian: number | null
  todayCost: number
  todayReq: number
  todayTok: number
  lifetimeCost: number
  /** 今日花得最多的槽位，null 表示全队今天都没花钱。 */
  topBurner: { name: string; cost: number } | null
  weekKnown: boolean
  weekSuccess: number
  weekFail: number
}

function computePulse(
  vms: Vm[],
  now: number,
  accounts?: UsageAccountRow[]
): Pulse {
  const counts = emptyZoneCounts()
  let restricted = 0
  const headroom = [0, 0, 0, 0, 0]
  const remains: number[] = []
  let todayCost = 0
  let todayReq = 0
  let todayTok = 0
  let weekSuccess = 0
  let weekFail = 0
  let weekKnown = false
  let topBurner: { name: string; cost: number } | null = null

  for (const vm of vms) {
    counts[zoneOf(vm)] += 1
    if (isRestrictedSchedule(vm)) restricted += 1
    const used = vmWindows(vm, now).find((w) => w.key === '7d')?.pct
    if (used != null) {
      const remain = Math.max(0, 100 - used)
      remains.push(remain)
      headroom[Math.min(4, Math.floor(remain / 20))] += 1
    }
    const today = vmTodayStats(vm, accounts)
    todayCost += today.today
    todayReq += today.req
    todayTok += today.tok
    if (today.today > 0 && today.today > (topBurner?.cost ?? 0)) {
      topBurner = { name: vm.name || vm.id, cost: today.today }
    }
    const week = vmWeekOutcome(vm, accounts)
    if (week.known) {
      weekKnown = true
      weekSuccess += week.success
      weekFail += week.fail
    }
  }

  remains.sort((a, b) => a - b)
  const mid = remains.length >> 1
  const headroomMedian = !remains.length
    ? null
    : remains.length % 2
      ? remains[mid]
      : (remains[mid - 1] + remains[mid]) / 2

  return {
    total: vms.length,
    counts,
    restricted,
    headroom,
    headroomMedian,
    todayCost,
    todayReq,
    todayTok,
    lifetimeCost: sumVmLifetimeUsage(vms, accounts).cost,
    topBurner,
    weekKnown,
    weekSuccess,
    weekFail,
  }
}

function Cell({
  title,
  meta,
  className,
  children,
}: {
  title: string
  meta?: React.ReactNode
  className?: string
  children: React.ReactNode
}) {
  return (
    <div
      className={cn(
        'flex min-w-0 flex-col gap-1.5 bg-card p-2.5 sm:gap-2.5 sm:p-3.5',
        className
      )}
    >
      <div className='flex flex-wrap items-baseline justify-between gap-x-2 gap-y-0.5'>
        <h3 className='text-[11.5px] font-medium tracking-wide text-muted-foreground'>
          {title}
        </h3>
        {meta}
      </div>
      {children}
    </div>
  )
}

/**
 * 舰队脉搏。列表上方的总览，回答运维打开这一页时的四个问题：
 * 现在有多少能打（分区）· 还剩多少余量（余量分布）· 今天烧了多少（消耗）
 * · 打出去的成了没有（成败）。
 *
 * 分区段同时是筛选入口：宽度给「多不多」，数字给「多少」，点击给「只看这区」。
 * 分区与机架内的分段同一套定义（`ZONES`），吊销并入无效凭证。
 */
export function FleetPulse({
  vms,
  accounts,
  filter,
  onFilter,
  className,
  viewerUsage,
}: {
  /** 已按凭证面（Claude / GPT）筛过、但未经搜索与分组筛选的全集。 */
  vms: Vm[]
  accounts?: UsageAccountRow[]
  filter: VmZoneFilter
  onFilter: (next: VmZoneFilter) => void
  className?: string
  /** 只读客户：消耗一律取他绑定 Key 的数字，没用过就是 0。 */
  viewerUsage?: ViewerUsage | null
}) {
  const now = useNow()
  const pulse = useMemo(() => {
    const base = computePulse(vms, now, accounts)
    if (viewerUsage === undefined) return base
    const u = viewerUsage
    // 近 7 天（滚动窗口）的成败也取客户 Key 的口径；`viewer_usage` 缺席时按未知处理。
    return {
      ...base,
      todayCost: u?.today_cost ?? 0,
      todayReq: u?.today_requests ?? 0,
      todayTok: u?.today_tokens ?? 0,
      topBurner: null,
      weekKnown: u != null,
      weekSuccess: u?.week_success ?? 0,
      weekFail: u?.week_errors ?? 0,
    }
  }, [vms, now, accounts, viewerUsage])
  // 只读客户且后端没给 `viewer_usage`（pool viewer 恒为 null、用量存储不可用）：
  // 显示「未上报」，不能冒充真实的 $0 / 0 req。
  const usageUnreported = viewerUsage === null
  const segments = ZONES.filter((z) => pulse.counts[z.key] > 0)
  const focused = filter !== 'all'
  const headroomMax = Math.max(...pulse.headroom, 1)
  const weekTotal = pulse.weekSuccess + pulse.weekFail
  const weekRate = weekTotal > 0 ? (pulse.weekSuccess / weekTotal) * 100 : null

  return (
    <div
      className={cn(
        'grid grid-cols-2 gap-px overflow-hidden rounded-xl border bg-border/60 xl:grid-cols-10',
        className
      )}
    >
      <Cell
        title='状态分区'
        className='sm:col-span-2 xl:col-span-4'
        meta={
          <button
            type='button'
            aria-pressed={filter === 'all'}
            onClick={() => onFilter('all')}
            className={cn(
              'rounded-md px-1.5 py-0.5 text-[12px] leading-none transition-colors hover:bg-accent/60',
              focused ? 'text-muted-foreground' : 'font-medium text-foreground'
            )}
          >
            全部 <span className='tabular-nums'>{pulse.total}</span>
          </button>
        }
      >
        <div
          role='group'
          aria-label='按状态分区筛选'
          className='flex min-h-8 flex-wrap gap-[3px]'
        >
          {segments.map((z) => (
            <Tooltip key={z.key}>
              <TooltipTrigger asChild>
                <button
                  type='button'
                  aria-pressed={filter === z.key}
                  onClick={() => onFilter(filter === z.key ? 'all' : z.key)}
                  className={cn(
                    "flex h-8 max-w-full min-w-0 items-center gap-1.5 overflow-hidden rounded-[7px] px-2 text-xs font-semibold whitespace-nowrap transition-opacity duration-200 before:h-3.5 before:w-[3px] before:shrink-0 before:rounded-[2px] before:bg-[color:var(--zc)] before:content-[''] motion-reduce:transition-none sm:min-w-max sm:px-2.5",
                    'bg-[color:color-mix(in_oklch,var(--zc)_20%,var(--card))] shadow-[inset_0_0_0_1px_color-mix(in_oklch,var(--zc)_40%,transparent)]',
                    focused && filter !== z.key && 'opacity-35'
                  )}
                  style={
                    {
                      flexGrow: pulse.counts[z.key],
                      flexBasis: 'auto',
                      '--zc': z.color,
                    } as React.CSSProperties
                  }
                >
                  <span className='tabular-nums'>{pulse.counts[z.key]}</span>
                  <span className='min-w-0 truncate font-medium text-muted-foreground'>
                    {z.label}
                    {z.key === 'available' && pulse.restricted > 0
                      ? `（含受限 ${pulse.restricted}）`
                      : ''}
                  </span>
                </button>
              </TooltipTrigger>
              <TooltipContent>{z.hint}</TooltipContent>
            </Tooltip>
          ))}
        </div>
      </Cell>

      <Cell
        title='7 天窗口余量'
        className='xl:col-span-2'
        meta={
          <span className='text-[13px] leading-none font-[590] tracking-[-0.01em] tabular-nums'>
            {pulse.headroomMedian == null ? (
              <span className='text-muted-foreground'>—</span>
            ) : (
              <>
                {pulse.headroomMedian.toFixed(0)}%
                <span className='text-muted-foreground'> 中位</span>
              </>
            )}
          </span>
        }
      >
        <div
          role='group'
          aria-label='7 天窗口余量分布'
          className='flex h-[46px] items-end gap-1.5'
        >
          {HEADROOM_BUCKETS.map((bucket, i) => (
            <div
              key={bucket.label}
              aria-label={`余量 ${bucket.label}–${Number(bucket.label) + 20}% ${pulse.headroom[i]} 台`}
              title={`余量 ${bucket.label}–${Number(bucket.label) + 20}% · ${pulse.headroom[i]} 台`}
              className='flex h-full flex-1 flex-col justify-end gap-1'
            >
              <span className='text-center text-[10px] leading-none text-muted-foreground tabular-nums'>
                {pulse.headroom[i] || ''}
              </span>
              <span
                className='w-full rounded-[3px]'
                style={{
                  height: pulse.headroom[i]
                    ? `${Math.max(8, (pulse.headroom[i] / headroomMax) * 100)}%`
                    : '2px',
                  backgroundColor: pulse.headroom[i]
                    ? bucket.color
                    : 'var(--track)',
                }}
              />
            </div>
          ))}
        </div>
        <div className='flex justify-between font-mono text-[10px] leading-none text-muted-foreground tabular-nums'>
          {HEADROOM_BUCKETS.map((bucket) => (
            <span key={bucket.label} className='flex-1 text-center'>
              {bucket.label}
            </span>
          ))}
        </div>
      </Cell>

      <Cell
        title={
          viewerUsage === undefined
            ? '今日消耗 · 北京时间'
            : '我的 Key 今日消耗 · 北京时间'
        }
        className='xl:col-span-2'
        meta={
          <span className='text-[11px] text-muted-foreground tabular-nums'>
            {viewerUsage === undefined
              ? `全周期总消耗 ${fmtUsd(pulse.lifetimeCost, 2)}`
              : `近 7 天消耗 ${viewerUsage ? fmtUsd(viewerUsage.week_cost, 2) : '—'}`}
          </span>
        }
      >
        <div className='text-xl leading-none font-[590] tracking-[-0.02em] tabular-nums sm:text-[26px]'>
          {usageUnreported ? '—' : fmtUsd(pulse.todayCost, 2)}
        </div>
        <div className='flex flex-col gap-1'>
          <div className='font-mono text-[11px] text-muted-foreground tabular-nums'>
            {usageUnreported
              ? '网关未上报用量'
              : `${fmtNum(pulse.todayReq)} req · ${fmtNum(pulse.todayTok)} tok`}
          </div>
          {pulse.topBurner ? (
            <div className='truncate text-[11px] text-muted-foreground'>
              最高{' '}
              <span className='text-foreground'>{pulse.topBurner.name}</span>{' '}
              <span className='tabular-nums'>
                {fmtUsd(pulse.topBurner.cost, 2)}
              </span>
            </div>
          ) : null}
        </div>
      </Cell>

      <Cell
        title={
          viewerUsage === undefined ? '7 天窗口成败' : '我的 Key 近 7 天成败'
        }
        className='sm:col-span-2 xl:col-span-2'
        meta={
          <span className='text-[11px] text-muted-foreground tabular-nums'>
            {weekTotal > 0 ? `${fmtNum(weekTotal)} 次` : ''}
          </span>
        }
      >
        <div
          className={cn(
            'text-xl leading-none font-[590] tracking-[-0.02em] tabular-nums sm:text-[26px]',
            weekRate == null
              ? 'text-muted-foreground'
              : weekRate >= 95
                ? 'text-[color:var(--status-ok)]'
                : weekRate >= 80
                  ? 'text-[color:var(--status-caution)]'
                  : 'text-[color:var(--status-bad)]'
          )}
        >
          {weekRate == null ? '—' : `${weekRate.toFixed(1)}%`}
        </div>
        <div className='flex flex-col gap-1.5'>
          <div className='flex h-1.5 w-full gap-px overflow-hidden rounded-full track-recessed'>
            {weekTotal > 0 ? (
              <>
                <span
                  className='h-full'
                  style={{
                    flexGrow: pulse.weekSuccess,
                    flexBasis: 0,
                    backgroundColor: 'var(--status-ok-solid)',
                  }}
                />
                {pulse.weekFail > 0 ? (
                  <span
                    className='h-full min-w-[3px]'
                    style={{
                      flexGrow: pulse.weekFail,
                      flexBasis: 0,
                      backgroundColor: 'var(--status-bad-solid)',
                    }}
                  />
                ) : null}
              </>
            ) : null}
          </div>
          <div className='font-mono text-[11px] text-muted-foreground tabular-nums'>
            {pulse.weekKnown
              ? `${fmtNum(pulse.weekSuccess)} 成 · ${fmtNum(pulse.weekFail)} 败`
              : '网关未上报成败'}
          </div>
        </div>
      </Cell>
    </div>
  )
}
