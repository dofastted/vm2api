import { GiB } from '@/features/cluster/model'
import { LeftBar } from './meter'
import { bytes, cores, left, lowLevel, type Amount, type Host } from './model'

function Resource({
  label,
  amount,
  unit,
  unitText,
  color,
  format,
}: {
  label: string
  amount: Amount | null
  unit: number
  unitText: string
  color: string
  format: (n: number) => string
}) {
  const value = amount ? left(amount, unit) : null
  const low = amount ? lowLevel(amount) : null
  return (
    <div className='min-w-0'>
      <dt className='flex items-center gap-1.5 text-xs text-muted-foreground'>
        <span
          aria-hidden='true'
          className='size-2 rounded-[3px]'
          style={{ background: color }}
        />
        {label}剩余
      </dt>
      <dd>
        <span className='mt-1 flex items-baseline gap-1 whitespace-nowrap'>
          <span
            className='text-[clamp(1.5rem,1.1rem+1.2vw,2.25rem)] leading-tight font-semibold tracking-tight tabular-nums'
            style={{
              color: low
                ? `var(--status-${low === 'critical' ? 'bad' : 'caution'})`
                : 'var(--m-ink)',
            }}
          >
            {value == null
              ? '—'
              : value >= 100
                ? Math.floor(value)
                : value.toFixed(1)}
          </span>
          <span className='text-sm text-muted-foreground'>{unitText}</span>
        </span>
        {amount ? (
          <LeftBar amount={amount} color={color} className='mt-1.5 h-2' />
        ) : null}
        <span className='mt-1.5 block text-xs text-muted-foreground tabular-nums'>
          {amount ? (
            amount.used == null ? (
              `共 ${format(amount.total)}，已用读不到`
            ) : (
              <>
                <span className='inline-block'>已用 {format(amount.used)}</span>{' '}
                <span className='inline-block'>
                  / 共 {format(amount.total)}
                </span>
              </>
            )
          ) : (
            '读不到'
          )}
        </span>
      </dd>
    </div>
  )
}

/** 每台宿主机一块：剩余量是主角，已用和总量退到下面一行。 */
export function HostStrip({
  hosts,
  counts,
}: {
  hosts: Host[]
  counts: Record<string, number>
}) {
  return (
    <ul
      aria-label='宿主机'
      className='grid [grid-template-columns:repeat(auto-fit,minmax(min(100%,30rem),1fr))] gap-3'
    >
      {hosts.map((h) => (
        <li
          key={h.id}
          className='min-w-0 rounded-xl border border-[var(--m-line)] bg-[var(--m-host)] p-4 sm:px-5'
        >
          <div className='mb-3 flex min-w-0 items-baseline gap-2'>
            <h2 className='truncate text-sm font-semibold'>{h.name}</h2>
            <span className='truncate text-xs text-muted-foreground'>
              {h.address}
            </span>
            <span className='ms-auto shrink-0 text-xs text-muted-foreground tabular-nums'>
              {h.blocked ? '' : `${counts[h.id] ?? 0} 台机器`}
            </span>
          </div>
          {h.cpu || h.memory || !h.blocked ? (
            <dl className='grid grid-cols-3 gap-4 sm:gap-6'>
              <Resource
                label='CPU '
                amount={h.cpu}
                unit={1}
                unitText='核'
                color='var(--m-cpu)'
                format={cores}
              />
              <Resource
                label='内存'
                amount={h.memory}
                unit={GiB}
                unitText='GB'
                color='var(--m-mem)'
                format={bytes}
              />
              <Resource
                label='磁盘'
                amount={h.disk}
                unit={GiB}
                unitText='GB'
                color='var(--m-disk)'
                format={bytes}
              />
            </dl>
          ) : null}
          {h.blocked ? (
            <p className='mt-3 text-sm break-words text-[color:var(--status-warn)]'>
              {h.blocked}
            </p>
          ) : null}
        </li>
      ))}
    </ul>
  )
}
