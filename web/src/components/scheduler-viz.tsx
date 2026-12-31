import { cn } from '@/lib/utils'

export const SEAT_CAP_MAX = 20

export function SeatCells({
  used,
  max,
  next = false,
  size = 'md',
  className,
}: {
  used: number
  max: number
  next?: boolean
  size?: 'sm' | 'md'
  className?: string
}) {
  const cap = Math.max(0, Math.min(SEAT_CAP_MAX, Math.round(Number(max) || 0)))
  const u = Math.max(0, Math.min(cap, Number(used) || 0))
  const cell = size === 'sm' ? 'size-2' : 'size-2.5'
  return (
    <div
      role='img'
      aria-label={`会话占位 ${Math.max(0, Number(used) || 0)}/${cap}`}
      className={cn('flex flex-wrap gap-[3px]', className)}
    >
      {Array.from({ length: cap }, (_, i) => {
        const kind = i < u ? 'active' : i === u && next ? 'next' : ''
        return (
          <span
            key={i}
            className={cn(
              cell,
              'rounded-[3px] border transition-colors duration-200',
              kind === 'active' && 'border-primary bg-primary',
              kind === 'next' &&
                'border-dashed border-[color:var(--status-ok-solid)] bg-[color:var(--status-ok-bg)]',
              kind === '' && 'border-border bg-muted/60'
            )}
          />
        )
      })}
    </div>
  )
}
