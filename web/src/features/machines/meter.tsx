import { cn } from '@/lib/utils'
import { lowLevel, type Amount } from './model'

const LOW_COLOR = {
  low: 'var(--status-caution-solid)',
  critical: 'var(--status-bad-solid)',
} as const

/** 剩余条：填充的是还剩多少，快用完时变色。读不到用量时是空槽。 */
export function LeftBar({
  amount,
  color,
  className,
}: {
  amount: Amount
  color: string
  className?: string
}) {
  const low = lowLevel(amount)
  const share =
    amount.used == null
      ? 0
      : Math.max(0, Math.min(1, 1 - amount.used / amount.total))
  return (
    <span
      aria-hidden='true'
      className={cn(
        'block h-1.5 overflow-hidden rounded-full bg-[var(--track)]',
        className
      )}
    >
      <span
        className='block h-full rounded-full transition-[width] duration-300 motion-reduce:transition-none'
        style={{
          width: `${share * 100}%`,
          background: low ? LOW_COLOR[low] : color,
        }}
      />
    </span>
  )
}
