import { useId } from 'react'
import { Activity, KeyRound, Power, RefreshCw } from 'lucide-react'
import { fmtNum } from '@/lib/format'
import { cn } from '@/lib/utils'
import {
  ringToneForPct,
  type RingTone,
  type VmRecentEvent,
} from '@/features/vm/detail-events'

export function EventIcon({ kind }: { kind: VmRecentEvent['kind'] }) {
  switch (kind) {
    case 'quota':
      return <RefreshCw className='size-3.5' aria-hidden='true' />
    case 'test':
      return <Activity className='size-3.5' aria-hidden='true' />
    case 'credential':
      return <KeyRound className='size-3.5' aria-hidden='true' />
    case 'stop':
      return <Power className='size-3.5' aria-hidden='true' />
    default:
      return <Activity className='size-3.5' aria-hidden='true' />
  }
}

const RING_STROKE: Record<RingTone, string> = {
  ok: 'var(--status-ok)',
  caution: 'var(--status-caution)',
  warn: 'var(--status-warn)',
  bad: 'var(--status-bad)',
  none: 'var(--status-none)',
}

/**
 * 单指标环形进度图（内联 SVG，不依赖外部图表库）。
 * 缺值时明确显示「未提供」或状态文案，不以 0% 代替未知。
 */
export function QuotaRing({
  label,
  pct,
  note,
  subLabel,
  tone,
  className,
}: {
  label: string
  pct: number | null
  note?: string | null
  subLabel?: string | null
  tone?: RingTone
  className?: string
}) {
  const valid = pct != null && Number.isFinite(pct)
  const clamped = valid ? Math.max(0, Math.min(100, pct)) : 0
  const resolvedTone = tone ?? ringToneForPct(valid ? clamped : null)
  const missingText = note === '待刷新' ? '待刷新' : note || '未提供'

  return (
    <div className={cn('flex flex-col items-center text-center', className)}>
      <div className='relative grid size-28 place-items-center sm:size-32'>
        <svg
          viewBox='0 0 120 120'
          aria-hidden='true'
          fill='none'
          strokeWidth={10}
          className='size-full -rotate-90'
        >
          <circle cx={60} cy={60} r={53} stroke='var(--track)' />
          {valid && clamped > 0 ? (
            <circle
              cx={60}
              cy={60}
              r={53}
              pathLength={100}
              strokeDasharray={`${clamped} 100`}
              strokeLinecap='round'
              stroke={RING_STROKE[resolvedTone]}
            />
          ) : null}
        </svg>
        <div className='absolute inset-0 grid place-items-center'>
          {valid ? (
            <span className='text-2xl leading-none font-semibold tracking-tight tabular-nums sm:text-[30px]'>
              {Math.round(clamped)}
              <span className='ml-0.5 text-base font-medium sm:text-lg'>%</span>
            </span>
          ) : (
            <span className='px-2 text-sm font-semibold text-muted-foreground'>
              {missingText}
            </span>
          )}
        </div>
      </div>
      <strong className='mt-2 text-sm font-semibold'>{label}</strong>
      <p className='mt-1 text-xs text-muted-foreground tabular-nums'>
        {subLabel || '—'}
      </p>
    </div>
  )
}

export type DailyRequestPoint = {
  day: string
  label: string
  requests: number
  errors?: number
}

/**
 * 近 7 天请求折线面积图（内联 SVG，使用 theme.css 语义色 token）。
 */
export function SevenDayRequestsChart({
  points,
  className,
}: {
  points: DailyRequestPoint[]
  className?: string
}) {
  const gradId = useId()
  if (points.length === 0) {
    return (
      <div
        className={cn(
          'flex h-[116px] items-center justify-center rounded-lg border border-dashed text-xs text-muted-foreground',
          className
        )}
      >
        暂无近 7 天日统计数据
      </div>
    )
  }

  const width = 480
  const maxY = 9
  const minY = 111
  const maxVal = Math.max(1, ...points.map((p) => p.requests))
  const step = points.length > 1 ? width / (points.length - 1) : 0

  const coords = points.map((p, i) => {
    const x = points.length === 1 ? width / 2 : i * step
    const ratio = Math.max(0, p.requests) / maxVal
    const y = p.requests <= 0 ? minY : minY - ratio * (minY - maxY)
    return { x, y, point: p }
  })

  const linePath = coords
    .map((c, i) => `${i === 0 ? 'M' : 'L'}${c.x.toFixed(1)} ${c.y.toFixed(1)}`)
    .join(' ')
  const areaPath =
    coords.length > 1
      ? `${linePath} L${coords[coords.length - 1].x.toFixed(1)} 120 H${coords[0].x.toFixed(1)} Z`
      : ''

  const ariaLabel = `每日请求，${points
    .map(
      (p, idx) =>
        `${idx === points.length - 1 ? '今天' : p.label} ${fmtNum(p.requests)} 次`
    )
    .join('，')}`

  return (
    <figure
      className={cn('m-0 text-primary', className)}
      role='img'
      aria-label={ariaLabel}
    >
      <svg
        viewBox='0 0 480 120'
        preserveAspectRatio='none'
        aria-hidden='true'
        className='h-[96px] w-full overflow-visible sm:h-[116px]'
      >
        <defs>
          <linearGradient id={gradId} x2='0' y2='1'>
            <stop stopColor='currentColor' stopOpacity={0.19} />
            <stop offset='1' stopColor='currentColor' stopOpacity={0.01} />
          </linearGradient>
        </defs>
        {[10, 45, 80, 115].map((y) => (
          <line
            key={y}
            x1={0}
            x2={480}
            y1={y}
            y2={y}
            stroke='var(--track)'
            strokeDasharray='4 4'
            strokeWidth={1}
            vectorEffect='non-scaling-stroke'
          />
        ))}
        {areaPath ? <path d={areaPath} fill={`url(#${gradId})`} /> : null}
        <path
          d={linePath}
          fill='none'
          stroke='currentColor'
          strokeWidth={2.5}
          strokeLinejoin='round'
          vectorEffect='non-scaling-stroke'
        />
        {coords.map((c, idx) => {
          const isLast = idx === coords.length - 1
          const dayLabel = isLast ? '今天' : c.point.label
          return (
            <circle
              key={c.point.day}
              cx={c.x}
              cy={c.y}
              r={isLast ? 4.5 : 3.2}
              stroke='currentColor'
              fill={isLast ? 'currentColor' : 'var(--card)'}
              strokeWidth={2}
              vectorEffect='non-scaling-stroke'
            >
              <title>{`${dayLabel} · ${fmtNum(c.point.requests)} 次`}</title>
            </circle>
          )
        })}
      </svg>
      <figcaption className='mt-2 flex justify-between text-[11px] text-muted-foreground tabular-nums sm:text-xs'>
        {points.map((p, idx) => {
          const isLast = idx === points.length - 1
          return (
            <span
              key={p.day}
              className={cn(isLast && 'font-semibold text-foreground')}
            >
              {isLast ? '今天' : p.label}
            </span>
          )
        })}
      </figcaption>
    </figure>
  )
}
