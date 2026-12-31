import { cn } from '@/lib/utils'

export function SeatCells({
  used,
  limit,
  color,
  className,
}: {
  used: number
  limit: number
  color: string
  className?: string
}) {
  const fill = Math.min(used, limit)
  if (limit > 20) {
    return (
      <span
        aria-hidden='true'
        className={cn(
          'relative block h-2 overflow-hidden rounded-[3px] track-recessed',
          className
        )}
      >
        <span
          className='absolute inset-y-0 left-0 rounded-[3px] motion-safe:transition-[width] motion-safe:duration-500'
          style={{
            width: `${(fill / limit) * 100}%`,
            backgroundColor: color,
          }}
        />
      </span>
    )
  }
  const rows = limit > 10 ? 2 : 1
  const cols = Math.ceil(limit / rows)
  return (
    <span
      aria-hidden='true'
      className={cn('grid gap-[2px]', className)}
      style={{ gridTemplateColumns: `repeat(${cols}, minmax(0, 1fr))` }}
    >
      {Array.from({ length: limit }).map((_, i) => (
        <span
          key={i}
          className={cn(
            'rounded-[2px] motion-safe:transition-colors motion-safe:duration-300',
            rows === 2 ? 'h-[7px]' : 'h-4',
            i < fill ? null : 'track-recessed'
          )}
          style={i < fill ? { backgroundColor: color } : undefined}
        />
      ))}
    </span>
  )
}
