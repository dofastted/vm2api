import type { Vm } from '@/types/panel-vm'
import { seatTitle } from '@/lib/vm-status'

export function GeminiSeats({ vm }: { vm: Vm }) {
  const { seats_used: used, seats_max: max } = vm
  if (max == null) return null
  if (used == null)
    return <span title='控制面在途请求数未知'>在途 —/{max}</span>
  const active = max > 0 ? Math.min(100, (used / max) * 100) : 0
  return (
    <span
      className='inline-flex min-w-0 items-center gap-1.5 overflow-hidden whitespace-nowrap'
      title={seatTitle(vm)}
    >
      <span>在途</span>
      <span
        aria-hidden
        className='relative h-1.5 w-12 shrink-0 overflow-hidden rounded-full track-recessed'
      >
        <i
          className='absolute inset-y-0 left-0 bg-primary'
          style={{ width: `${active}%` }}
        />
      </span>
      <span className='shrink-0 tabular-nums'>
        <b
          className={
            max > 0 && used >= max
              ? 'font-semibold text-[color:var(--status-caution)]'
              : 'font-semibold text-foreground'
          }
        >
          {used}
        </b>
        /{max}
      </span>
    </span>
  )
}
