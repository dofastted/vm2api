import { Link } from '@tanstack/react-router'
import type { VmProxySnap } from '@/types/panel-vm'
import { cn } from '@/lib/utils'
import { StatusMark } from '@/components/status-mark'
import {
  type GeminiSeats,
  geminiSeatsOf,
} from '@/features/import/gemini-operations'
import { GeoText, Latency, PROXY_ROW_GRID } from './proxy-row'
import { SeatCells } from './proxy-seats'
import { proxyHealthKey, proxyHostText } from './proxy-sort'
import { PROXY_HEALTH_SOLID, proxyStatusTone } from './proxy-tone'

/** Same columns as the main table; this table has no Anthropic reading and no row actions. */
const COLUMNS = [
  '节点',
  '地区',
  '状态',
  '延迟',
  '',
  '环境名额',
  '已绑 Gemini',
  '',
]

/**
 * Gemini 表：同一批代理，每条只看它的 Gemini 环境名额和绑在上面的 Gemini 环境。
 * 环境名额在「导入 → Gemini」新建环境或换代理时占用，这里只读；Claude 表的拖拽和批量操作不涉及它。
 */
export function GeminiProxyTable({
  rows,
  all,
  seats,
}: {
  /** 当前筛选后的行（已排除本地代理）。 */
  rows: VmProxySnap[]
  /** 未筛选的全部可用行，用于表头总数。 */
  all: VmProxySnap[]
  seats: GeminiSeats
}) {
  const totals = all.reduce(
    (acc, proxy) => {
      const s = geminiSeatsOf(proxy.id || '', seats)
      return { used: acc.used + s.used, cap: acc.cap + s.limit }
    },
    { used: 0, cap: 0 }
  )
  return (
    <section aria-label='Gemini 代理环境名额' className='border-t'>
      <div className='flex flex-wrap items-center justify-between gap-x-3 gap-y-1 border-b bg-muted/40 px-4 py-2 text-xs'>
        <h3 className='font-medium text-foreground'>
          Gemini · 环境名额 {totals.used}/{totals.cap}
        </h3>
        <span className='text-muted-foreground'>
          每条代理 {seats.limit} 个 Gemini 环境名额，在「导入 →
          Gemini」新建或换代理时占用
        </span>
      </div>
      {rows.length ? (
        <div role='table' aria-label='Gemini 代理环境名额'>
          <div role='rowgroup'>
            <div
              role='row'
              className={cn(
                'hidden border-b bg-muted/30 px-4 py-1 text-[11px] font-medium text-muted-foreground',
                PROXY_ROW_GRID
              )}
            >
              {/* 空列也占位：sr-only 是绝对定位，会让后面的表头左移一格。 */}
              {COLUMNS.map((label, i) => (
                <span
                  key={i}
                  role={label ? 'columnheader' : 'presentation'}
                  aria-hidden={label ? undefined : true}
                  className={cn(i === 0 && 'ms-[18px]')}
                >
                  {label}
                </span>
              ))}
            </div>
          </div>
          <ul role='rowgroup' className='divide-y divide-border/60'>
            {rows.map((proxy) => (
              <GeminiProxyRow key={proxy.id} proxy={proxy} seats={seats} />
            ))}
          </ul>
        </div>
      ) : (
        <p className='px-4 py-6 text-center text-sm text-muted-foreground'>
          没有符合条件的代理。
        </p>
      )}
    </section>
  )
}

function GeminiProxyRow({
  proxy,
  seats,
}: {
  proxy: VmProxySnap
  seats: GeminiSeats
}) {
  const id = proxy.id || ''
  const { ids, used, limit, free } = geminiSeatsOf(id, seats)
  const health = proxyHealthKey(proxy)
  const name = proxy.label || proxyHostText(proxy)
  return (
    <li role='none' data-gemini-proxy={id}>
      <div
        role='row'
        className={cn(
          'flex min-h-10 flex-wrap items-center gap-x-3 gap-y-1.5 px-4 py-1.5',
          PROXY_ROW_GRID
        )}
      >
        {/* ps-[22px]：主表这里是展开箭头（14px + 8px 间距），名称对齐。 */}
        <span
          role='cell'
          className='flex min-w-0 basis-full items-center gap-2 ps-[22px] @3xl/plist:basis-auto'
        >
          <span
            className={cn(
              'min-w-0 shrink truncate text-[13px] font-medium',
              !proxy.label && 'field-host'
            )}
          >
            {name}
          </span>
          {proxy.label ? (
            <span className='field-host min-w-0 flex-1 truncate text-[11px] text-muted-foreground'>
              {proxyHostText(proxy)}
            </span>
          ) : null}
        </span>
        <div role='cell' className='min-w-0'>
          <GeoText proxy={proxy} />
        </div>
        <div role='cell'>
          <StatusMark tone={proxyStatusTone(proxy)} />
        </div>
        <div role='cell'>
          <Latency proxy={proxy} local={false} />
        </div>
        <span aria-hidden='true' />
        <div role='cell'>
          <div
            role='meter'
            aria-label='Gemini 环境名额'
            aria-valuemin={0}
            aria-valuemax={limit}
            aria-valuenow={used}
            aria-valuetext={`已绑 ${used} / ${limit}`}
            className='flex w-[88px] shrink-0 items-center gap-2 @3xl/plist:w-auto'
          >
            <span className='w-9 shrink-0 text-xs tabular-nums'>
              <span
                className={cn(
                  'font-semibold',
                  used > limit
                    ? 'text-[color:var(--status-warn)]'
                    : !used && 'text-muted-foreground'
                )}
              >
                {used}
              </span>
              <span className='text-muted-foreground'>/{limit}</span>
            </span>
            <SeatCells
              used={used}
              limit={limit}
              color={PROXY_HEALTH_SOLID[health]}
              className='min-w-0 flex-1'
            />
          </div>
        </div>
        <div
          role='cell'
          className='flex min-w-[180px] flex-1 flex-wrap items-center gap-1 @3xl/plist:min-w-0'
        >
          {ids.map((envId) => {
            const envName = seats.names.get(envId)
            return (
              <Link
                key={envId}
                to='/import'
                search={{ tab: 'gemini' }}
                title={envName ? `${envName} · ${envId}` : envId}
                className='inline-flex h-6 max-w-[220px] items-center gap-1.5 rounded-md border bg-background px-1.5 text-xs transition-colors hover:border-foreground/25 max-md:h-11'
              >
                <span
                  aria-hidden='true'
                  className='size-1.5 shrink-0 rounded-full bg-[color:var(--tier-gemini-solid)]'
                />
                <span className='truncate'>{envName || envId}</span>
              </Link>
            )
          })}
          {!ids.length ? (
            <span className='truncate text-xs text-muted-foreground'>
              {health === 'off'
                ? '已禁用'
                : health === 'dead'
                  ? '已失效'
                  : `空 ${free}`}
            </span>
          ) : null}
        </div>
        <span aria-hidden='true' />
      </div>
    </li>
  )
}
