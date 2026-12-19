import { useMemo, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import type { MainPoolKind, MainPoolLiveSummary } from '@/types/panel-pools'
import type { Vm } from '@/types/panel-vm'
import { Activity, Eye, Radio } from 'lucide-react'
import { cn } from '@/lib/utils'
import {
  MAIN_POOL_LABELS,
  MAIN_POOL_ORDER,
  availabilityStateOf,
  isRestrictedSchedule,
  mainPoolCounts,
  restrictionBadgeText,
  seatTitle,
} from '@/lib/vm-status'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from '@/components/ui/dialog'
import { SeatCells, SeatLegend } from '@/components/scheduler-viz'
import { vmsListQueryOptions } from '@/features/vm/queries'
import { usePoolSeatStream } from '@/features/vm/use-pool-seat-stream'
import { PaneSection } from './scheduler-controls'

type SeatRow = {
  vm: Vm
  used: number
  max: number
  queued: number
  /** Rust 调度器实时 0-based 排序名次（0 = 下一位）；null = 未入池或已排除。 */
  rank: number | null
  why: string | null
}

const RANK_REASON_LABELS: Record<string, string> = {
  not_schedulable: '不可调度',
  unschedulable: '不可调度',
  permanent_unschedulable: '不可调度',
  node_cooldown: '冷却中',
  cooldown: '冷却中',
  concurrency_full: '同时请求数已满',
  sessions_full: '窗口已满',
  busy: '已满',
  proxy_not_ready: '代理未就绪',
  off_hours: '休眠时段',
  outside_active_hours: '休眠时段',
  host_memory_pressure: '内存告急',
  crag_license_blocked: '授权受限',
}

const STRATEGY_LABELS: Record<string, string> = {
  balanced: '平衡',
  fill: '填充',
  cache_first: '缓存优先',
  least_inflight_swrr: '平衡',
  round_robin: '平衡',
  ordered: '顺序',
}

function rankReasonText(
  vm: Vm,
  used: number,
  max: number,
  rank: number | null
): string | null {
  if (availabilityStateOf(vm) === 'unavailable') {
    const raw = vm.schedule_rank_reason
    if (raw && raw !== 'eligible') return RANK_REASON_LABELS[raw] || raw
    return '不可用'
  }
  if (isRestrictedSchedule(vm)) {
    const reason = restrictionBadgeText(vm)
    if (reason) return `受限 · ${reason}`
  }
  const raw = vm.schedule_rank_reason
  if (raw && raw !== 'eligible') {
    return RANK_REASON_LABELS[raw] || raw
  }
  if (rank != null) return null
  if (max > 0 && used >= max) return '受限 · 会话占位已满'
  return null
}

/** 按 Rust `/internal/v1/live` 返回的真实排序构建二态实时视图行（可用含受限沉底，不可用在末尾）。 */
export function liveSeatRows(vms: Vm[]): SeatRow[] {
  const rows: SeatRow[] = vms
    .filter((vm) => vm.seats_max != null)
    .map((vm) => {
      const used = Number(vm.seats_used) || 0
      const max = Number(vm.seats_max) || 0
      const rank =
        typeof vm.schedule_rank === 'number' &&
        Number.isFinite(vm.schedule_rank)
          ? vm.schedule_rank
          : null
      return {
        vm,
        used,
        max,
        queued: Number(vm.queue_depth) || 0,
        rank,
        why: rankReasonText(vm, used, max, rank),
      }
    })
  return rows.sort((a, b) => {
    const ua = availabilityStateOf(a.vm) === 'unavailable'
    const ub = availabilityStateOf(b.vm) === 'unavailable'
    if (ua !== ub) return ua ? 1 : -1
    if (!ua && !ub) {
      const ra = isRestrictedSchedule(a.vm)
      const rb = isRestrictedSchedule(b.vm)
      if (ra !== rb) return ra ? 1 : -1
    }
    if (a.rank != null && b.rank != null)
      return a.rank - b.rank || a.vm.id.localeCompare(b.vm.id)
    if (a.rank != null) return -1
    if (b.rank != null) return 1
    return a.vm.id.localeCompare(b.vm.id)
  })
}

export function formatScheduleRankBadge(rank: number | null): string {
  return rank != null ? String(rank + 1) : '—'
}

export function isNextScheduledSeat(rank: number | null): boolean {
  return rank === 0
}

export function resolvePoolLiveQueueDepth({
  rows,
  mainPools,
  poolQueue,
}: {
  rows: Pick<SeatRow, 'queued'>[]
  mainPools?: Partial<Record<MainPoolKind, Partial<MainPoolLiveSummary>>>
  poolQueue?: {
    global_queue_depth?: number
    claude_queue_depth?: number
  }
}) {
  const defaultPoolDepth = mainPools?.anthropic?.queue_depth ?? 0
  const maxRowQueued = rows.reduce((max, row) => Math.max(max, row.queued), 0)
  const queuedAll =
    poolQueue?.claude_queue_depth ??
    Math.max(defaultPoolDepth, poolQueue?.global_queue_depth ?? 0, maxRowQueued)
  const namedPoolDepth = Math.max(0, queuedAll - defaultPoolDepth)
  return { defaultPoolDepth, namedPoolDepth, queuedAll }
}

function Kpi({
  label,
  value,
  hint,
  tone,
  children,
}: {
  label: string
  value: React.ReactNode
  hint?: React.ReactNode
  tone?: 'warn' | 'bad'
  children?: React.ReactNode
}) {
  return (
    <div className='min-w-0 rounded-lg border bg-background/60 px-3 py-2.5'>
      <div className='text-[11px] text-muted-foreground'>{label}</div>
      <div
        className={cn(
          'mt-0.5 text-xl leading-7 font-semibold tabular-nums',
          tone === 'warn' && 'text-[color:var(--status-warn)]',
          tone === 'bad' && 'text-[color:var(--status-bad)]'
        )}
      >
        {value}
      </div>
      {children}
      {hint ? (
        <div className='mt-1 text-[11px] leading-4 text-muted-foreground'>
          {hint}
        </div>
      ) : null}
    </div>
  )
}

/** 实时态势：会话占位、排队与 Rust 调度器排序落点。数据来自实例列表 + 会话占位 SSE。 */
export function PoolLivePanel({
  strategy,
  queueMax,
}: {
  strategy?: string
  /** 草稿 queue_max；与运行值不同时提示保存后生效。 */
  queueMax: number
}) {
  const list = useQuery(vmsListQueryOptions(5000))
  usePoolSeatStream()
  const items = useMemo(() => list.data?.items || [], [list.data?.items])
  const rows = useMemo(() => liveSeatRows(items), [items])
  const mainPools:
    Partial<Record<MainPoolKind, MainPoolLiveSummary>> | undefined =
    list.data?.main_pools
  const fallbackPoolCounts = useMemo(() => mainPoolCounts(items), [items])
  const poolQueue = list.data?.pool_queue
  const totals = rows.reduce(
    (acc, row) => ({
      used: acc.used + row.used,
      max: acc.max + row.max,
    }),
    { used: 0, max: 0 }
  )
  const availableRows = rows.filter(
    (row) => availabilityStateOf(row.vm) === 'available'
  )
  const restrictedRows = availableRows.filter((row) =>
    isRestrictedSchedule(row.vm)
  )
  const effectiveStrategy = strategy || mainPools?.anthropic?.strategy
  const strategyLabel = effectiveStrategy
    ? STRATEGY_LABELS[effectiveStrategy] || effectiveStrategy
    : null
  const { defaultPoolDepth, namedPoolDepth, queuedAll } =
    resolvePoolLiveQueueDepth({
      rows,
      mainPools,
      poolQueue,
    })
  const runningMax =
    mainPools?.anthropic?.queue_max ?? poolQueue?.queue_max ?? 0
  const queueFill = runningMax
    ? Math.min(100, (queuedAll / runningMax) * 100)
    : 0
  const seatFill = totals.max ? (totals.used / totals.max) * 100 : 0
  const [detailsOpen, setDetailsOpen] = useState(false)

  const mainPoolSummaries = MAIN_POOL_ORDER.map((pool) => {
    const live = mainPools?.[pool]
    const fb = fallbackPoolCounts[pool]
    return {
      pool,
      label: MAIN_POOL_LABELS[pool],
      available: live?.available_count ?? fb.available,
      restricted: live?.restricted_count ?? fb.restricted,
      unavailable: live?.unavailable_count ?? fb.unavailable,
      queueDepth: live?.queue_depth ?? null,
      queueMax: live?.queue_max ?? null,
      strategyLabel: live?.strategy
        ? STRATEGY_LABELS[live.strategy] || live.strategy
        : null,
    }
  })

  return (
    <PaneSection
      icon={Activity}
      title='实时态势'
      desc='Anthropic / Claude 实时调度：每个活跃会话在请求处理期间占用 1 个会话占位，已成功对话在空闲窗口内保持粘性占座；同一会话的并发请求复用该会话占位，粘性只记录偏好账号而不额外占位，会话占位占满后按到达顺序排队。'
      aside={
        <span className='inline-flex items-center gap-1.5 rounded-full border px-2 py-0.5 text-[11px] text-muted-foreground'>
          <Radio
            className='size-3 text-[color:var(--status-ok-solid)] motion-safe:animate-pulse'
            aria-hidden
          />
          实时
        </span>
      }
    >
      <div className='flex flex-wrap items-center justify-between gap-3'>
        <div className='flex min-w-0 flex-wrap items-center gap-x-4 gap-y-1 text-xs'>
          <span className='font-medium'>
            会话占位 {totals.used}/{totals.max}
          </span>
          <span
            className={cn(queuedAll > 0 && 'text-[color:var(--status-warn)]')}
          >
            排队 {queuedAll}/{runningMax || '—'}
          </span>
          <span className='text-muted-foreground'>
            可用 {availableRows.length}/{rows.length} 台
            {restrictedRows.length > 0
              ? `（含受限 ${restrictedRows.length}）`
              : ''}
          </span>
          {strategyLabel ? (
            <span className='rounded-md border bg-muted/40 px-1.5 py-0.5 text-[11px] text-muted-foreground'>
              策略：{strategyLabel}
            </span>
          ) : null}
        </div>
        <Dialog open={detailsOpen} onOpenChange={setDetailsOpen}>
          <DialogTrigger asChild>
            <Button type='button' variant='outline' size='sm'>
              <Eye className='size-4' aria-hidden />
              查看运行详情
            </Button>
          </DialogTrigger>
          <DialogContent className='flex max-h-[90dvh] max-w-5xl flex-col overflow-hidden'>
            <DialogHeader>
              <DialogTitle>实时会话占位与排队</DialogTitle>
              <DialogDescription>
                这是当前运行态势；页面中的设置草稿只会在全局保存后生效。
              </DialogDescription>
            </DialogHeader>
            <div
              role='region'
              aria-label='实时会话占位与排队详情'
              tabIndex={0}
              className='min-h-0 flex-1 space-y-4 overflow-y-auto overscroll-contain rounded-sm pr-1 focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none'
            >
              <div className='grid grid-cols-2 gap-2 sm:grid-cols-4'>
                <Kpi
                  label='会话占位占用'
                  value={
                    <>
                      {totals.used}
                      <span className='text-sm font-normal text-muted-foreground'>
                        /{totals.max}
                      </span>
                    </>
                  }
                  hint={`可用 ${availableRows.length}/${rows.length} 台`}
                >
                  <div
                    role='progressbar'
                    aria-label='会话占位占用率'
                    aria-valuemin={0}
                    aria-valuemax={100}
                    aria-valuenow={Math.round(seatFill)}
                    className='mt-1.5 h-1.5 overflow-hidden rounded-full bg-muted'
                  >
                    <div
                      className='h-full rounded-full bg-primary transition-[width] duration-300'
                      style={{ width: `${seatFill}%` }}
                    />
                  </div>
                </Kpi>
                <Kpi
                  label='分组池排队'
                  value={namedPoolDepth}
                  tone={namedPoolDepth ? 'warn' : undefined}
                  hint='绑定了分组池的 Key 在各自池里等待会话占位'
                />
                <Kpi
                  label='默认池排队'
                  value={defaultPoolDepth}
                  tone={defaultPoolDepth ? 'warn' : undefined}
                  hint='未绑定分组池的请求在默认 Claude 池里等待会话占位'
                />
                <Kpi
                  label='排队总量 / 上限'
                  value={
                    <>
                      {queuedAll}
                      <span className='text-sm font-normal text-muted-foreground'>
                        /{runningMax || '—'}
                      </span>
                    </>
                  }
                  tone={
                    queueFill >= 100
                      ? 'bad'
                      : queueFill >= 80
                        ? 'warn'
                        : undefined
                  }
                  hint={
                    !runningMax
                      ? '运行上限读取中'
                      : runningMax !== queueMax
                        ? `运行上限 ${runningMax} · 保存后改为 ${queueMax}`
                        : '队列满时新请求将返回 529 过载保护'
                  }
                >
                  <div
                    role='progressbar'
                    aria-label='排队占用率'
                    aria-valuemin={0}
                    aria-valuemax={100}
                    aria-valuenow={Math.round(queueFill)}
                    className='mt-1.5 h-1.5 overflow-hidden rounded-full bg-muted'
                  >
                    <div
                      className={cn(
                        'h-full rounded-full transition-[width] duration-300',
                        queueFill >= 80
                          ? 'bg-[color:var(--status-warn-solid)]'
                          : 'bg-primary'
                      )}
                      style={{ width: `${queueFill}%` }}
                    />
                  </div>
                </Kpi>
              </div>
              <div className='space-y-2'>
                <div className='flex flex-wrap items-center justify-between gap-2'>
                  <div className='text-xs font-medium'>各实例会话占位</div>
                  <SeatLegend />
                </div>
                {list.isError ? (
                  <p className='rounded-lg border border-[color:var(--status-bad)]/40 px-3 py-6 text-center text-xs text-[color:var(--status-bad)]'>
                    运行详情读取失败，请稍后重试。
                  </p>
                ) : rows.length ? (
                  <ul className='grid gap-2 sm:grid-cols-2 xl:grid-cols-3'>
                    {rows.map((row) => (
                      <li key={row.vm.id}>
                        <Link
                          to='/vm/$id'
                          params={{ id: row.vm.id }}
                          title={seatTitle(row.vm)}
                          className={cn(
                            'flex h-full items-center gap-3 rounded-lg border px-3 py-2 hover:border-primary/50 hover:bg-accent/40',
                            availabilityStateOf(row.vm) === 'unavailable' &&
                              'opacity-60'
                          )}
                        >
                          <span className='grid size-6 shrink-0 place-items-center rounded-full bg-muted text-[11px] font-semibold tabular-nums'>
                            {formatScheduleRankBadge(row.rank)}
                          </span>
                          <div className='min-w-0 flex-1 space-y-1'>
                            <div className='flex items-baseline justify-between gap-2'>
                              <span className='truncate text-xs font-medium'>
                                {row.vm.name || row.vm.id}
                              </span>
                              <span className='shrink-0 text-[11px] text-muted-foreground tabular-nums'>
                                {row.why ? `${row.why} · ` : ''}
                                {row.used}/{row.max}
                                {row.queued
                                  ? ` · 所在池排队 ${row.queued}`
                                  : ''}
                              </span>
                            </div>
                            <SeatCells
                              used={row.used}
                              max={row.max}
                              next={isNextScheduledSeat(row.rank)}
                              size='sm'
                            />
                          </div>
                        </Link>
                      </li>
                    ))}
                  </ul>
                ) : (
                  <p className='rounded-lg border border-dashed px-3 py-6 text-center text-xs text-muted-foreground'>
                    {list.isLoading ? '读取中…' : '还没有 Claude VM'}
                  </p>
                )}
              </div>
            </div>
            <DialogFooter>
              <Button
                type='button'
                variant='outline'
                className='min-h-11'
                onClick={() => setDetailsOpen(false)}
              >
                关闭
              </Button>
            </DialogFooter>
          </DialogContent>
        </Dialog>
      </div>
      <div
        className='mt-2.5 flex flex-wrap items-center gap-2 text-[11px] text-muted-foreground'
        aria-label='三主池实时汇总'
      >
        {mainPoolSummaries.map((item) => (
          <span
            key={item.pool}
            className='inline-flex items-center gap-1.5 rounded-md border bg-muted/30 px-2 py-0.5 tabular-nums'
          >
            <span className='font-medium text-foreground'>{item.label}</span>
            <span className='text-[color:var(--status-ok)]'>
              可用 {item.available}
              {item.restricted > 0 ? `（含受限 ${item.restricted}）` : ''}
            </span>
            <span>·</span>
            <span>不可用 {item.unavailable}</span>
            {item.strategyLabel ? (
              <>
                <span>·</span>
                <span>{item.strategyLabel}</span>
              </>
            ) : null}
            {item.queueDepth != null && item.queueDepth > 0 ? (
              <>
                <span>·</span>
                <span className='text-[color:var(--status-warn)]'>
                  排队 {item.queueDepth}
                  {item.queueMax ? `/${item.queueMax}` : ''}
                </span>
              </>
            ) : null}
          </span>
        ))}
      </div>
    </PaneSection>
  )
}
