import { useId, useMemo, type ReactNode } from 'react'
import type { MainPoolKind } from '@/types/panel-pools'
import type { ViewerUsage, Vm } from '@/types/panel-vm'
import Claude from '@lobehub/icons/es/Claude/components/Color'
import OpenAI from '@lobehub/icons/es/OpenAI/components/Mono'
import { LayoutGrid } from 'lucide-react'
import { fmtNum, fmtUsd } from '@/lib/format'
import { cn } from '@/lib/utils'
import { fmtHealthPct, healthBuckets, healthSummary } from '@/lib/vm-health'
import { MAIN_POOL_LABELS, MAIN_POOL_ORDER, mainPoolOf } from '@/lib/vm-status'
import { TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import {
  VM_KINDS,
  VM_STATES,
  vmListState,
  type VmListState,
  type VmKindFilter,
  type VmZoneFilter,
} from './vm-table'
import { VendorSummary } from './vm-vendor-fields'

const colors = {
  anthropic: 'bg-brand-anthropic',
  openai: 'bg-chart-1',
  google: 'bg-chart-2',
}
const states = Object.keys(VM_STATES) as VmListState[]

export function VendorIcon({
  pool,
  className,
}: {
  pool: MainPoolKind
  className?: string
}) {
  const size = cn('size-4 shrink-0', className)
  if (pool === 'google')
    return <img src='/model-icons/google-color.svg' alt='' className={size} />
  if (pool === 'openai')
    return (
      <OpenAI
        aria-hidden
        className={cn(size, 'text-[color:var(--status-ok)]')}
      />
    )
  return <Claude aria-hidden className={size} />
}

export function VmVendorTabs({
  vms,
  showGoogle,
  children,
}: {
  vms: Vm[]
  showGoogle: boolean
  children: ReactNode
}) {
  const counts = { anthropic: 0, openai: 0, google: 0 }
  for (const vm of vms) counts[mainPoolOf(vm)]++
  const tabs = (['all', ...MAIN_POOL_ORDER] as const)
    .filter((pool) => pool !== 'google' || showGoogle)
    .map((pool) => ({ pool, value: pool === 'all' ? 'all' : VM_KINDS[pool] }))
  return (
    <>
      <TabsList
        aria-label='按厂牌查看槽位'
        className='h-12 w-full justify-between gap-1 rounded-none border-b bg-transparent p-0 sm:h-14 sm:justify-start sm:gap-7'
      >
        {tabs.map(({ pool, value }) => (
          <TabsTrigger
            key={pool}
            value={value}
            className='group h-full flex-none gap-1 rounded-none border-0 border-b-[3px] px-0.5 text-xs font-semibold text-muted-foreground transition-none hover:text-foreground focus-visible:ring-inset data-[state=active]:bg-transparent data-[state=active]:text-foreground data-[state=active]:shadow-none sm:gap-2 sm:px-1.5 sm:text-base dark:data-[state=active]:bg-transparent'
          >
            {pool === 'all' ? (
              <LayoutGrid className='size-4 text-primary sm:size-5' />
            ) : (
              <VendorIcon pool={pool} className='sm:size-5' />
            )}
            {pool === 'all' ? '全部' : MAIN_POOL_LABELS[pool]}
            <span className='hidden rounded-md bg-muted px-1.5 py-0.5 text-xs tabular-nums group-data-[state=active]:bg-primary/10 group-data-[state=active]:text-primary sm:inline'>
              {pool === 'all' ? vms.length : counts[pool]}
            </span>
          </TabsTrigger>
        ))}
      </TabsList>
      {tabs.map(({ value }) => (
        <TabsContent
          key={value}
          value={value}
          className='min-w-0 focus-visible:ring-2 focus-visible:ring-ring'
        >
          {children}
        </TabsContent>
      ))}
    </>
  )
}

function summarize(vms: Vm[]) {
  const counts = { normal: 0, restricted: 0, unavailable: 0 }
  const costs: Partial<Record<MainPoolKind, number>> = {}
  const buckets = healthBuckets(null)
  let total = 0
  let hasHealth = false
  for (const vm of vms) {
    counts[vmListState(vm)]++
    const pool = mainPoolOf(vm)
    if (vm.today_cost != null) {
      costs[pool] = (costs[pool] ?? 0) + vm.today_cost
      total += vm.today_cost
    }
    if (!vm.health_24h?.length) continue
    hasHealth = true
    healthBuckets(vm.health_24h).forEach(([ok, err], i) => {
      buckets[i][0] += ok
      buckets[i][1] += err
    })
  }
  return { counts, costs, total, buckets, hasHealth }
}

function Trend({ values }: { values: number[] }) {
  const gradient = useId()
  const peak = Math.max(1, ...values)
  const line = values
    .map((n, i) => `${i * 6},${60 - (56 * n) / peak}`)
    .join(' ')
  return (
    <svg
      viewBox='0 0 282 62'
      preserveAspectRatio='none'
      aria-hidden
      className='h-8 w-full text-[color:var(--status-ok)] @min-[920px]/vms:h-16'
    >
      <defs>
        <linearGradient id={gradient} x1='0' x2='0' y1='0' y2='1'>
          <stop stopColor='currentColor' stopOpacity='.2' />
          <stop offset='1' stopColor='currentColor' stopOpacity='.02' />
        </linearGradient>
      </defs>
      <path
        d='M0 4H282M0 32H282M0 60H282'
        stroke='var(--border)'
        strokeDasharray='3 4'
        vectorEffect='non-scaling-stroke'
      />
      <polygon points={`0,60 ${line} 282,60`} fill={`url(#${gradient})`} />
      <polyline
        points={line}
        fill='none'
        stroke='currentColor'
        strokeWidth='1.8'
        strokeLinejoin='round'
        vectorEffect='non-scaling-stroke'
      />
    </svg>
  )
}

function ViewerSummary({ usage }: { usage: ViewerUsage | null }) {
  const total = usage ? usage.week_success + usage.week_errors : 0
  return (
    <>
      <div className='space-y-1 border-s ps-[8%]'>
        <span>我的 Key 今日消耗</span>
        <strong className='block text-xl'>
          {usage ? fmtUsd(usage.today_cost, 2) : '—'}
        </strong>
        <div>
          {usage
            ? `${fmtNum(usage.today_requests)} req · ${fmtNum(usage.today_tokens)} tok`
            : '网关未上报用量'}
        </div>
      </div>
      <div className='col-span-full space-y-1 border-t pt-2 @min-[920px]/vms:col-span-1 @min-[920px]/vms:border-s @min-[920px]/vms:border-t-0 @min-[920px]/vms:ps-[8%]'>
        <div>
          我的 Key 近 7 天消耗 {usage ? fmtUsd(usage.week_cost, 2) : '—'}
        </div>
        <div>我的 Key 近 7 天成败</div>
        <strong>
          {usage
            ? `${usage.week_success} 成 · ${usage.week_errors} 败`
            : '网关未上报成败'}
        </strong>
        {usage &&
          total > 0 &&
          ` · ${((usage.week_success / total) * 100).toFixed(1)}%`}
      </div>
    </>
  )
}

export function VmOverview({
  viewerUsage,
  kind = 'all',
  vms,
  filter,
  onFilter,
}: {
  kind?: VmKindFilter
  viewerUsage?: ViewerUsage | null
  vms: Vm[]
  filter: VmZoneFilter
  onFilter: (next: VmZoneFilter) => void
}) {
  const { counts, costs, total, buckets, hasHealth } = useMemo(
    () => summarize(vms),
    [vms]
  )
  const { req, pct } = healthSummary(buckets)
  const pools = MAIN_POOL_ORDER.filter((pool) => costs[pool] != null)
  let offset = 0
  return (
    <section
      aria-label='槽位概况'
      className='grid grid-cols-[1.15fr_1fr] items-center gap-y-3 rounded-xl border bg-card p-3 text-xs tabular-nums shadow-xs sm:p-5 @min-[920px]/vms:grid-cols-[1fr_1.62fr_1.25fr] @min-[920px]/vms:px-[2.5%] @min-[920px]/vms:py-6 @min-[920px]/vms:text-sm'
    >
      <div className='flex items-center gap-[6%] pe-[8%]'>
        <div className='relative grid aspect-square w-[44%] max-w-28 shrink-0 place-content-center text-center'>
          <svg
            viewBox='0 0 100 100'
            aria-hidden
            className='absolute inset-0 -rotate-90'
          >
            <circle
              cx='50'
              cy='50'
              r='44'
              fill='none'
              stroke='var(--muted)'
              strokeWidth='10'
            />
            {states.map((key) => {
              const part = (counts[key] * 100) / (vms.length || 1)
              const start = offset
              offset += part
              if (!part) return null
              const gap = part === 100 ? 0 : Math.min(0.7, part / 4)
              return (
                <circle
                  key={key}
                  cx='50'
                  cy='50'
                  r='44'
                  pathLength='100'
                  fill='none'
                  stroke={`var(--status-${VM_STATES[key].tone}-solid)`}
                  strokeWidth='10'
                  strokeDasharray={`${part - gap} 100`}
                  strokeDashoffset={-start}
                />
              )
            })}
          </svg>
          <strong className='text-xl sm:text-3xl'>{vms.length}</strong>
          <span className='text-[11px] text-muted-foreground sm:text-xs'>
            总槽位
          </span>
        </div>
        <div className='flex-1'>
          {states.map((key) => (
            <button
              key={key}
              type='button'
              aria-pressed={filter === key}
              onClick={() => onFilter(filter === key ? 'all' : key)}
              className='flex min-h-7 w-full items-center gap-1 rounded px-1 hover:bg-muted focus-visible:outline-ring aria-pressed:bg-muted sm:min-h-9 sm:gap-2'
            >
              <i
                aria-hidden
                className='size-1.5 rounded-full sm:size-2'
                style={{
                  background: `var(--status-${VM_STATES[key].tone}-solid)`,
                }}
              />
              {VM_STATES[key].label}
              <b className='ms-auto'>{counts[key]}</b>
            </button>
          ))}
        </div>
      </div>
      {viewerUsage !== undefined ? (
        <ViewerSummary usage={viewerUsage} />
      ) : (
        <>
          <div className='min-w-0 border-s ps-[8%] @min-[920px]/vms:flex @min-[920px]/vms:items-center @min-[920px]/vms:gap-4 @min-[920px]/vms:border-e @min-[920px]/vms:px-[6%]'>
            <div className='shrink-0'>
              <span className='text-muted-foreground'>近 24 小时请求</span>
              <strong className='block text-xl sm:my-1 sm:text-[1.75rem] sm:leading-10'>
                {hasHealth ? req.toLocaleString('en-US') : '—'}
              </strong>
              <span className='sr-only text-xs font-semibold text-[color:var(--status-ok)] sm:not-sr-only'>
                成功率 {fmtHealthPct(pct)}
              </span>
            </div>
            <div className='min-w-0 flex-1'>
              <Trend values={buckets.map(([ok, err]) => ok + err)} />
              <div className='mt-2 hidden justify-between text-xs text-muted-foreground @min-[920px]/vms:flex'>
                <span>24 小时前</span>
                <span>12 小时前</span>
                <span>现在</span>
              </div>
            </div>
          </div>
          {kind !== 'all' ? (
            <VendorSummary kind={kind} vms={vms} />
          ) : (
            <div className='col-span-full flex items-center justify-between gap-1 border-t pt-2 @min-[920px]/vms:col-span-1 @min-[920px]/vms:block @min-[920px]/vms:border-0 @min-[920px]/vms:ps-[8%] @min-[920px]/vms:pt-0'>
              <div className='items-center justify-between @min-[920px]/vms:flex'>
                <span className='text-muted-foreground' title='北京时间'>
                  今日费用
                </span>
                <strong className='block text-sm sm:text-2xl'>
                  {pools.length ? fmtUsd(total, 2) : '—'}
                </strong>
              </div>
              <div className='w-[62%] @min-[920px]/vms:w-full'>
                <div
                  aria-hidden
                  className='my-1 flex h-1.5 gap-0.5 overflow-hidden rounded bg-muted sm:my-3 sm:h-2.5'
                >
                  {total > 0 &&
                    pools.map((pool) => (
                      <i
                        key={pool}
                        className={colors[pool]}
                        style={{ flex: costs[pool] }}
                      />
                    ))}
                </div>
                <div className='flex flex-wrap justify-between gap-1 text-[11px] sm:text-sm'>
                  {pools.map((pool) => (
                    <span
                      className='inline-flex items-center gap-0.5 font-semibold sm:gap-1'
                      key={pool}
                    >
                      <VendorIcon pool={pool} className='size-3 sm:size-4' />
                      <span className='sr-only'>{MAIN_POOL_LABELS[pool]}</span>
                      {fmtUsd(costs[pool], 2)}
                    </span>
                  ))}
                </div>
              </div>
            </div>
          )}
        </>
      )}
    </section>
  )
}
