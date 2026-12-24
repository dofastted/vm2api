import { cn } from '@/lib/utils'

/** 内核固定预开的 native 位，也是会话占位上限的硬上限。 */
export const SEAT_CAP_MAX = 20

/**
 * 会话占位格：实心 = 请求进行中，绿虚线 = 优先分配，空格 = 空闲可用会话占位。请求结束后不占格。
 */
export function SeatCells({
  used,
  max,
  next = false,
  size = 'md',
  className,
}: {
  used: number
  max: number
  /** 在第一个空格上画出「优先分配」标记。 */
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
