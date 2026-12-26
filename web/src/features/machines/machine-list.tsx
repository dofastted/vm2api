import { useState } from 'react'
import { ChevronDown, Play, Power } from 'lucide-react'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { CopyChip } from '@/components/copy-chip'
import { StatusMark } from '@/components/status-mark'
import { GiB } from '@/features/cluster/model'
import { adviceOf, type Part } from './guide'
import { LeftBar } from './meter'
import {
  bytes,
  cores,
  isBroken,
  left,
  lowLevel,
  machineTone,
  nameOf,
  sourceOf,
  sshCommand,
  type Amount,
  type Host,
} from './model'
import { Working } from './parts'
import { at, LOOPBACK, parsePorts } from './ports'
import type { Machine, MachineJob, MachineKind, MachineUsage } from './queries'

export type Row = {
  host: Host
  machine: Machine
  job: MachineJob | undefined
  usage: MachineUsage | null | undefined
  /** 列表没能刷新、显示的是旧数据时的原因。 */
  outdated: string | null
}

export type RowActions = {
  onOpen: (row: Row, part?: Part) => void
  onStart: (row: Row) => void
  onStop: (row: Row) => void
  onDelete: (row: Row) => void
}

export function KindTag({ kind }: { kind: MachineKind }) {
  return (
    <span
      className='shrink-0 rounded px-1.5 py-0.5 text-[11px] leading-4 font-medium'
      style={{
        background: `var(--m-${kind}-bg)`,
        color: `var(--m-${kind}-fg)`,
      }}
    >
      {kind === 'kvm' ? 'KVM' : 'Docker'}
    </span>
  )
}

/** 一项用量：设了上限显示还剩多少，没设或读不到上限只显示用了多少。 */
function UsageCell({
  label,
  limit,
  unread,
  used,
  running,
  color,
  format,
  onHost,
}: {
  label: string
  limit: number | null
  /** 上限没读到，和「没设上限」不是一回事。 */
  unread: boolean
  /** `undefined` 还没读到，`null` 读不到。 */
  used: number | null | undefined
  running: boolean
  color: string
  format: (n: number, round?: (n: number) => number) => string
  /** `used` 读不到时改显示占用宿主机多少，不拿它算剩余。 */
  onHost?: number | null
}) {
  const known = running && used != null
  const noLimit = unread ? '上限读不到' : '未设上限'
  let main = limit ? format(limit) : noLimit
  if (known) {
    main = limit
      ? `剩 ${format(Math.max(0, limit - used), Math.floor)}`
      : `已用 ${format(used)}`
  } else if (running) {
    main =
      used === undefined
        ? '…'
        : onHost != null
          ? `占用宿主机 ${format(onHost)}`
          : '读不到'
  }
  const sub = !running ? '没在运行' : limit ? `上限 ${format(limit)}` : noLimit
  return (
    <div className='min-w-0'>
      <p className='text-xs text-muted-foreground'>{label}</p>
      <p
        className={cn(
          'text-sm tabular-nums',
          known ? 'font-medium' : 'text-muted-foreground'
        )}
      >
        {main}
      </p>
      {limit && running ? (
        <LeftBar
          amount={{ total: limit, used: used ?? null }}
          color={color}
          className='mt-1'
        />
      ) : null}
      <p className='mt-0.5 text-xs text-muted-foreground tabular-nums'>{sub}</p>
    </div>
  )
}

/** 一台机器的 CPU 和内存。KVM 的内存剩余只认虚拟机自己报的数。 */
export function UsagePair({
  row,
  className,
}: {
  row: Row
  className?: string
}) {
  const { machine: m, usage } = row
  const kvm = m.kind === 'kvm'
  const free = usage?.free
  const running = m.state === 'running'
  return (
    <div
      className={cn(
        'grid grid-cols-[minmax(0,1fr)_minmax(0,1.3fr)] gap-3',
        className
      )}
    >
      <UsageCell
        label='CPU'
        limit={m.cpus}
        unread={!m.inspected}
        used={usage === undefined ? undefined : (usage?.cpu ?? null)}
        running={running}
        color='var(--m-cpu)'
        format={cores}
      />
      <UsageCell
        label='内存'
        limit={m.memory}
        unread={!m.inspected}
        used={
          usage === undefined
            ? undefined
            : !kvm
              ? (usage?.memory ?? null)
              : free != null && m.memory
                ? m.memory - free
                : null
        }
        onHost={kvm ? usage?.memory : null}
        running={running}
        color='var(--m-mem)'
        format={bytes}
      />
    </div>
  )
}

const RESOURCE = {
  cpu: {
    label: 'CPU',
    unit: 1,
    text: '核',
    color: 'var(--m-cpu)',
    format: cores,
  },
  memory: {
    label: '内存',
    unit: GiB,
    text: 'GB',
    color: 'var(--m-mem)',
    format: bytes,
  },
  disk: {
    label: '磁盘',
    unit: GiB,
    text: 'GB',
    color: 'var(--m-disk)',
    format: bytes,
  },
}

/** 宿主机一项资源还剩多少。`plain` 只有数字，用在新建时的「用满以后还剩」。 */
export function Left({
  what,
  amount,
  plain,
}: {
  what: keyof typeof RESOURCE
  amount: Amount | null
  plain?: boolean
}) {
  const { label, unit, text, color, format } = RESOURCE[what]
  const n = amount ? left(amount, unit) : null
  const low = amount ? lowLevel(amount) : null
  const over = amount?.used != null && amount.used > amount.total
  return (
    <div className='min-w-0'>
      <dt className='flex items-center gap-1.5 text-xs text-muted-foreground'>
        <span
          aria-hidden='true'
          className='size-2 rounded-[3px]'
          style={{ background: color }}
        />
        {plain ? label : what === 'cpu' ? 'CPU 还剩' : `${label}还剩`}
      </dt>
      <dd>
        {plain && over ? (
          <span className='text-lg font-semibold text-[color:var(--status-bad)]'>
            不够
          </span>
        ) : (
          <span className='flex items-baseline gap-1 whitespace-nowrap'>
            <span
              className={cn(
                'leading-tight font-semibold tracking-tight tabular-nums',
                plain ? 'text-2xl' : 'text-[1.625rem] @5xl/content:text-4xl'
              )}
              style={{
                color:
                  low && !plain
                    ? `var(--status-${low === 'critical' ? 'bad' : 'caution'})`
                    : 'var(--m-ink)',
              }}
            >
              {n == null ? '—' : n >= 100 ? Math.floor(n) : n.toFixed(1)}
            </span>
            <span
              className={cn(
                'text-muted-foreground',
                plain ? 'text-xs' : 'text-sm'
              )}
            >
              {text}
            </span>
          </span>
        )}
        {plain ? null : (
          <>
            {amount ? (
              <LeftBar amount={amount} color={color} className='mt-1.5 h-2' />
            ) : null}
            <span className='mt-1 block text-xs text-muted-foreground tabular-nums'>
              {!amount
                ? '读不到'
                : amount.used == null
                  ? `共 ${format(amount.total)}，已用读不到`
                  : `共 ${format(amount.total)}`}
            </span>
          </>
        )}
      </dd>
    </div>
  )
}

const GO_TEXT = {
  logs: '看日志',
  size: '改大小',
  delete: '删除',
  info: '看详情',
} as const

/** 要处理的机器集中在最上面：一句话说清怎么了，右边就是该点的按钮。 */
export function Attention({
  rows,
  onOpen,
  onDelete,
}: { rows: Row[] } & Pick<RowActions, 'onOpen' | 'onDelete'>) {
  const [all, setAll] = useState(false)
  const list = rows
    .flatMap((row) => {
      const advice = adviceOf(row)
      return advice ? [{ row, advice }] : []
    })
    .sort(
      (a, b) =>
        Number(b.advice.level === 'bad') - Number(a.advice.level === 'bad')
    )
  if (!list.length) return null
  // 多于 4 台时先列最要紧的 3 台，免得把下面的剩余量挤出第一屏。
  const shown = all || list.length <= 4 ? list : list.slice(0, 3)
  return (
    <section
      aria-labelledby='machines-attention'
      className='rounded-xl border bg-card'
    >
      <h2
        id='machines-attention'
        className='px-4 pt-3.5 pb-1 text-sm font-semibold'
      >
        要处理 {list.length} 台
      </h2>
      <ul className='divide-y px-4'>
        {shown.map(({ row, advice: { level, text, go } }) => (
          <li
            key={row.machine.id}
            className='flex min-w-0 items-center gap-4 py-2.5'
          >
            <div className='min-w-0 flex-1 @3xl/content:grid @3xl/content:grid-cols-[minmax(0,14rem)_1fr] @3xl/content:items-baseline @3xl/content:gap-4'>
              <p className='truncate text-sm font-medium'>
                {nameOf(row.machine)}{' '}
                <span className='font-normal text-muted-foreground'>
                  {row.host.name}
                </span>
              </p>
              <StatusMark
                tone={{ key: level, cls: level, text, label: text }}
                className='mt-0.5 min-w-0 shrink items-baseline text-sm break-words whitespace-normal'
              />
            </div>
            <Button
              size='sm'
              variant='outline'
              onClick={() =>
                go === 'delete' ? onDelete(row) : onOpen(row, go)
              }
              aria-label={`${GO_TEXT[go]} ${nameOf(row.machine)}`}
            >
              {GO_TEXT[go]}
            </Button>
          </li>
        ))}
      </ul>
      {shown.length < list.length ? (
        <Button
          variant='ghost'
          size='sm'
          className='mx-2 mb-2 text-muted-foreground'
          onClick={() => setAll(true)}
        >
          <ChevronDown aria-hidden='true' />
          再看 {list.length - shown.length} 台
        </Button>
      ) : null}
    </section>
  )
}

/** 一台宿主机一块：一边是还剩多少，一边是上面的机器。 */
export function HostBand({
  host,
  rows,
  loading,
  error,
  ...actions
}: {
  host: Host
  rows: Row[]
  loading: boolean
  /** 列表读不到的原因；有旧数据时继续显示旧的。 */
  error: string | null
} & RowActions) {
  if (host.blocked && !rows.length) {
    return (
      <section
        id={`jump-${host.id}`}
        className='rounded-xl border bg-card px-4 py-3 text-sm'
      >
        <div className='flex flex-wrap items-baseline gap-x-3 gap-y-1'>
          <h2 className='font-semibold'>{host.name}</h2>
          <span className='text-muted-foreground'>{host.address}</span>
          <span className='min-w-0 break-words text-[color:var(--status-warn)]'>
            {host.blocked}
          </span>
        </div>
      </section>
    )
  }
  const up = (r: Row) => ['running', 'restarting'].includes(r.machine.state)
  const sorted = [...rows].sort((a, b) => Number(up(b)) - Number(up(a)))
  return (
    <section
      id={`jump-${host.id}`}
      aria-label={host.name}
      className='grid overflow-hidden rounded-xl border border-[var(--m-line)] bg-card @5xl/content:grid-cols-[17rem_minmax(0,1fr)] @7xl/content:grid-cols-[20rem_minmax(0,1fr)]'
    >
      <div className='min-w-0 border-b border-[var(--m-line)] bg-[var(--m-host)] p-4 @5xl/content:border-e @5xl/content:border-b-0 @5xl/content:p-5'>
        <div className='flex min-w-0 items-baseline gap-2'>
          <h2 className='truncate text-base font-semibold'>{host.name}</h2>
          <span className='truncate text-xs text-muted-foreground'>
            {host.address}
          </span>
          {loading || (error && !rows.length) ? null : (
            <span className='ms-auto shrink-0 text-xs text-muted-foreground tabular-nums'>
              {rows.length} 台
            </span>
          )}
        </div>
        {host.blocked ? (
          <p className='mt-2 text-sm break-words text-[color:var(--status-warn)]'>
            {host.blocked}
          </p>
        ) : null}
        {error ? (
          <p role='alert' className='mt-2 text-sm break-words text-destructive'>
            读不到这里的机器：{error}
            {rows.length ? '。现在显示的是上一次读到的，可能不准。' : ''}
          </p>
        ) : null}
        <dl className='mt-3 grid grid-cols-3 gap-3 @5xl/content:mt-4 @5xl/content:grid-cols-1 @5xl/content:gap-4'>
          <Left what='cpu' amount={host.cpu} />
          <Left what='memory' amount={host.memory} />
          <Left what='disk' amount={host.disk} />
        </dl>
      </div>
      {/* 格子之间共用一条线：每格画右边和下边，多出来的一圈被外框裁掉。 */}
      <ul
        id={`jump-${host.id}-list`}
        aria-label={`${host.name}上的机器`}
        className='-me-px -mb-px grid [grid-template-columns:repeat(auto-fill,minmax(min(100%,17.5rem),1fr))]'
      >
        {sorted.map((row) => (
          <Tile key={row.machine.id} row={row} {...actions} />
        ))}
        {rows.length || error ? null : (
          <li className='p-5 text-sm text-muted-foreground'>
            {loading ? '正在读取…' : '这里还没有机器。'}
          </li>
        )}
      </ul>
    </section>
  )
}

/** 从哪里访问：能登录的给登录命令，否则给第一个端口。 */
function Access({ row }: { row: Row }) {
  const { machine: m, usage, host } = row
  const ssh = sshCommand(m, usage, host.address)
  const muted = 'min-w-0 text-xs break-all text-muted-foreground'
  if (ssh) return <CopyChip text={ssh} className='z-10 self-start' />
  if (!m.ports) return <p className={muted}>端口读不到</p>
  const more = m.ports.length > 1 ? `，共 ${m.ports.length} 个端口` : ''
  const [first] = parsePorts(m.ports)
  if (first) {
    return (
      <div className='flex min-w-0 flex-wrap items-center gap-x-1.5 gap-y-1'>
        <CopyChip
          text={at(first.ip || host.address, first.host)}
          className='z-10'
        />
        <span className={muted}>
          {first.ip === LOOPBACK ? '仅宿主机' : `→ ${first.guest}`}
          {first.proto === 'udp' ? ' UDP' : ''}
          {more}
        </span>
      </div>
    )
  }
  if (m.ports.length) {
    return (
      <p className={muted}>
        {m.ports[0]}
        {more}
      </p>
    )
  }
  return m.kind === 'docker' ? <p className={muted}>没开端口</p> : null
}

function Tile({
  row,
  onOpen,
  onStart,
  onStop,
}: { row: Row } & Omit<RowActions, 'onDelete'>) {
  const { machine: m, job, usage } = row
  const name = nameOf(m)
  // 反复重启的机器也要能关掉。
  const up = m.state === 'running' || m.state === 'restarting'
  const busy = job?.status === 'running'
  const source = `${sourceOf(m)}${m.disk_gb ? ` · ${m.disk_gb} GB` : ''}`
  return (
    <li className='relative flex min-w-0 flex-col gap-3 border-e border-b p-4 transition-colors hover:bg-muted/40'>
      <div className='flex min-w-0 items-start gap-2'>
        <div className='min-w-0 flex-1'>
          <button
            type='button'
            onClick={() => onOpen(row)}
            className='block max-w-full truncate rounded-sm text-start text-sm font-semibold outline-none after:absolute after:inset-0 hover:underline focus-visible:ring-2 focus-visible:ring-ring'
          >
            {name}
          </button>
          <p className='mt-1 flex min-w-0 items-center gap-1.5'>
            <KindTag kind={m.kind} />
            <span
              className='truncate text-xs text-muted-foreground'
              title={source}
            >
              {source}
            </span>
          </p>
        </div>
        {up ? (
          <Button
            size='sm'
            variant='outline'
            className='z-10'
            disabled={busy}
            onClick={() => onStop(row)}
            aria-label={`关机 ${name}`}
          >
            <Power aria-hidden='true' />
            关机
          </Button>
        ) : isBroken(m) ? null : (
          <Button
            size='sm'
            variant='outline'
            className='z-10'
            disabled={busy}
            onClick={() => onStart(row)}
            aria-label={`开机 ${name}`}
          >
            <Play aria-hidden='true' />
            开机
          </Button>
        )}
      </div>
      {busy ? (
        <Working>{job.step}</Working>
      ) : (
        <StatusMark tone={machineTone(m, usage)} className='text-sm' />
      )}
      {m.state === 'running' ? (
        <>
          <UsagePair row={row} />
          <Access row={row} />
        </>
      ) : null}
    </li>
  )
}
