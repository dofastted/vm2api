import { fmtUsd } from '@/lib/format'
import { cn } from '@/lib/utils'
import { StatusMark } from '@/components/status-mark'
import { machineCreatorLabel } from '@/features/cluster/creator-filter'
import {
  capacityTitle,
  gib,
  gibFloor,
  HOT_PCT,
  meterColor,
  tierSummary,
  type ClusterMachine,
  type Meter,
} from '@/features/cluster/model'
import { CardMore } from '@/features/mobile/card-more'

const PRESSURE_TEXT = {
  ok: '',
  tight: '内存紧张',
  critical: '内存告急',
} as const
const PRESSURE_CLASS = {
  ok: '',
  tight: 'font-medium text-[color:var(--status-warn)]',
  critical: 'font-medium text-[color:var(--status-bad)]',
} as const
const PRESSURE_TITLE = {
  ok: '',
  tight: '可用内存低于阈值：新对话优先派到其他机器，已有对话照常',
  critical: '可用内存告急：这台机器不再接新对话，已有对话照常',
} as const

function MeterCell({
  pct,
  sub,
  title,
  subClass,
}: {
  pct: number
  sub: string
  title?: string
  subClass?: string
}) {
  const hot = pct >= HOT_PCT
  return (
    <div className='min-w-0' title={title}>
      <div className='flex items-center gap-2'>
        <span className='h-1.5 w-14 shrink-0 overflow-hidden rounded-full bg-muted max-md:min-w-0 max-md:shrink'>
          <span
            className='block h-full rounded-full'
            style={{
              width: `${Math.min(100, pct)}%`,
              background: meterColor(pct),
            }}
          />
        </span>
        <span
          className='field-metric text-[13px] font-semibold max-md:whitespace-nowrap'
          style={hot ? { color: meterColor(pct) } : undefined}
        >
          {Math.round(pct)}%
        </span>
      </div>
      <div
        className={cn(
          'field-metric mt-0.5 truncate text-[11px] text-muted-foreground',
          subClass
        )}
      >
        {sub}
      </div>
    </div>
  )
}

function Dash({ sub }: { sub?: string }) {
  return (
    <div>
      <span className='field-metric text-[13px] text-muted-foreground'>—</span>
      {sub ? (
        <div className='mt-0.5 text-[11px] text-muted-foreground'>{sub}</div>
      ) : null}
    </div>
  )
}

function memSub(m: Meter): string {
  return `${gib(m.used)} / ${gib(m.total)}G`
}

function diskSub(m: Meter): string {
  return `${gib(m.used, 0)} / ${gib(m.total, 0)}G`
}

/** Hover text lists every mount; the column itself still shows the primary disk. */
function diskTitle(m: ClusterMachine): string {
  const base = m.role === 'local' ? '数据目录所在磁盘' : '根分区'
  if (!m.disks?.length) return base
  const lines = m.disks.map(
    (d) =>
      `${d.device} (${d.mount})  ${gib(d.used, 0)}/${gib(d.total, 0)}G · ${Math.round(d.pct)}%`
  )
  return [base, ...lines].join('\n')
}

export function MachineChip({ role }: { role: ClusterMachine['role'] }) {
  return (
    <span
      className={cn(
        'inline-flex shrink-0 items-center rounded-[5px] border px-1.5 py-0.5 text-[10px] leading-none font-semibold tracking-[0.03em]',
        role === 'remote'
          ? 'border-primary/40 text-foreground'
          : 'border-border/70 text-muted-foreground'
      )}
    >
      {role === 'local' ? '本机' : '节点'}
    </span>
  )
}

const GRID =
  'grid-cols-[minmax(150px,1.35fr)_minmax(160px,1.35fr)_minmax(104px,1fr)_minmax(116px,1.15fr)_minmax(108px,1.05fr)_minmax(76px,.8fr)_minmax(76px,.9fr)_minmax(80px,.8fr)]'
const GRID_WITH_CREATOR =
  'grid-cols-[minmax(150px,1.35fr)_minmax(100px,.9fr)_minmax(160px,1.35fr)_minmax(104px,1fr)_minmax(116px,1.15fr)_minmax(108px,1.05fr)_minmax(76px,.8fr)_minmax(76px,.9fr)_minmax(80px,.8fr)]'

/** 每台机器一行，本机和节点同一口径；点一行切到下面那台的页签。 */
export function MachineTable({
  machines,
  selectedId,
  onSelect,
  showCreator = false,
}: {
  machines: ClusterMachine[]
  selectedId: string
  onSelect: (id: string) => void
  showCreator?: boolean
}) {
  return (
    <div
      tabIndex={0}
      role='region'
      aria-label='集群机器列表'
      className='overflow-x-auto [contain:inline-size] focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none'
    >
      <div
        className={cn(
          'm-cards grid gap-x-3',
          showCreator
            ? `min-w-[1092px] ${GRID_WITH_CREATOR}`
            : `min-w-[980px] ${GRID}`
        )}
        role='table'
        aria-label='集群机器'
      >
        <div role='rowgroup' className='col-span-full grid grid-cols-subgrid'>
          <div
            className='col-span-full grid h-8 grid-cols-subgrid items-center border-b bg-muted/30 px-4 text-[11px] font-medium tracking-wide text-muted-foreground/80'
            role='row'
          >
            {[
              '机器',
              ...(showCreator ? ['添加人'] : []),
              '连接',
              '负载',
              '内存',
              '磁盘',
              '槽位',
              '还能放',
              '今日花费 · 北京时间',
            ].map((h) => (
              <div
                key={h}
                role='columnheader'
                className={
                  h === '今日花费 · 北京时间' ? 'text-right' : undefined
                }
              >
                {h}
              </div>
            ))}
          </div>
        </div>
        <div role='rowgroup' className='col-span-full grid grid-cols-subgrid'>
          {machines.map((m) => {
            const sel = m.id === selectedId
            const fit = m.capacity?.fit
            return (
              <div
                key={m.id}
                role='row'
                aria-selected={sel}
                className={cn(
                  'relative col-span-full grid grid-cols-subgrid items-center border-b border-border/40 px-4 py-2 last:border-b-0 hover:bg-muted/40',
                  sel &&
                    'bg-accent/50 before:absolute before:inset-y-0 before:left-0 before:w-0.5 before:bg-primary hover:bg-accent/60'
                )}
              >
                <div role='cell' data-m='head' className='min-w-0'>
                  <button
                    type='button'
                    aria-pressed={sel}
                    onClick={() => onSelect(m.id)}
                    className='flex w-full min-w-0 cursor-pointer items-center gap-1.5 rounded-xs text-start after:absolute after:inset-0 focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none'
                  >
                    <span
                      className='truncate text-[13px] font-semibold'
                      title={m.remote?.label || m.name}
                    >
                      {m.name}
                    </span>
                    <MachineChip role={m.role} />
                  </button>
                  <div className='field-host mt-0.5 truncate text-[11px] text-muted-foreground'>
                    {m.address}
                  </div>
                </div>
                {showCreator ? (
                  <div
                    role='cell'
                    data-m='more'
                    data-label='添加人'
                    className='min-w-0 truncate text-[13px]'
                    title={machineCreatorLabel(m)}
                  >
                    {machineCreatorLabel(m)}
                  </div>
                ) : null}
                <div role='cell' data-m='end' className='min-w-0'>
                  <StatusMark tone={m.tone} />
                  <div
                    className='field-metric mt-0.5 truncate text-[11px] text-muted-foreground'
                    title={m.linkSub}
                  >
                    {m.linkSub}
                  </div>
                </div>
                <div role='cell' data-label='负载'>
                  {m.cpu ? (
                    <MeterCell
                      pct={m.cpu.pct}
                      sub={`${m.cpu.cores} 核 · load ${m.cpu.load[0].toFixed(2)}`}
                      title={`load ${m.cpu.load.map((n) => (n == null ? '—' : n.toFixed(2))).join(' / ')}（1 / 5 / 15 分钟）`}
                    />
                  ) : (
                    <Dash />
                  )}
                </div>
                <div role='cell' data-label='内存'>
                  {m.mem ? (
                    <MeterCell
                      pct={m.mem.pct}
                      sub={
                        m.memPressure
                          ? `${PRESSURE_TEXT[m.memPressure.level]} · 可用 ${(m.memPressure.ratio * 100).toFixed(0)}%`
                          : memSub(m.mem)
                      }
                      subClass={
                        m.memPressure
                          ? PRESSURE_CLASS[m.memPressure.level]
                          : undefined
                      }
                      title={
                        m.memPressure
                          ? PRESSURE_TITLE[m.memPressure.level]
                          : '实际用量（不含可回收缓存）'
                      }
                    />
                  ) : (
                    <Dash />
                  )}
                </div>
                <div role='cell' data-label='磁盘'>
                  {m.disk ? (
                    <MeterCell
                      pct={m.disk.pct}
                      sub={
                        m.disks && m.disks.length > 1
                          ? `${diskSub(m.disk)} · +${m.disks.length - 1} 盘`
                          : diskSub(m.disk)
                      }
                      title={diskTitle(m)}
                    />
                  ) : (
                    <Dash sub={m.cpu ? '没读到' : undefined} />
                  )}
                </div>
                <div role='cell' data-m='more' data-label='槽位'>
                  <span className='field-metric text-[13px] font-semibold'>
                    {m.slots.length}
                  </span>
                  <div className='mt-0.5 truncate text-[11px] text-muted-foreground'>
                    {tierSummary(m.slots)}
                  </div>
                </div>
                <div role='cell' data-m='more' data-label='还能放'>
                  {fit == null ? (
                    <Dash />
                  ) : (
                    <div title={capacityTitle(m)}>
                      <span
                        className={cn(
                          'field-metric text-[13px] font-semibold',
                          fit === 0 && 'text-[color:var(--status-caution)]'
                        )}
                      >
                        {fit === 0 ? '满' : `${fit} 台`}
                      </span>
                      <div className='field-metric mt-0.5 text-[11px] text-muted-foreground'>
                        剩 {gibFloor(m.capacity?.free)}G
                      </div>
                    </div>
                  )}
                </div>
                <div
                  role='cell'
                  data-m='more'
                  data-label='今日花费'
                  className='text-right'
                >
                  <span
                    className={cn(
                      'field-metric text-[13px] font-semibold',
                      !m.todayUsd && 'text-muted-foreground'
                    )}
                  >
                    {fmtUsd(m.todayUsd, 2)}
                  </span>
                </div>
                <CardMore as='div' label={m.name} />
              </div>
            )
          })}
        </div>
      </div>
    </div>
  )
}
