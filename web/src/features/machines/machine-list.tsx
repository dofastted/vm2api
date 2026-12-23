import { Loader2, Play, Power, X } from 'lucide-react'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { CopyChip } from '@/components/copy-chip'
import { StatusMark } from '@/components/status-mark'
import { LeftBar } from './meter'
import {
  bytes,
  cores,
  isBroken,
  machineTone,
  sourceOf,
  sshCommand,
  uptime,
  type Host,
} from './model'
import type { Machine, MachineJob, MachineKind, MachineUsage } from './queries'

export type Row = {
  host: Host
  machine: Machine
  job: MachineJob | undefined
  usage: MachineUsage | null | undefined
  /** 从外面访问这台宿主机的地址。 */
  address: string
  /** 列表没能刷新、显示的是旧数据时的原因。 */
  outdated: string | null
}

// 多出来的宽度按比例分给每一列，不堆在某一列上。
const COLS =
  '@4xl/list:grid-cols-[minmax(0,2.4fr)_minmax(0,1.3fr)_minmax(0,1.5fr)_minmax(0,1.5fr)_minmax(0,2.2fr)_auto]'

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
export function UsageCell({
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
      <p className='text-xs text-muted-foreground @4xl/list:sr-only'>{label}</p>
      <p
        className={cn(
          'truncate text-sm tabular-nums',
          known ? 'font-medium' : 'text-muted-foreground'
        )}
      >
        {main}
      </p>
      {limit && running ? (
        <LeftBar
          amount={{ total: limit, used: used ?? null }}
          color={color}
          className='mt-1 max-w-40'
        />
      ) : null}
      <p className='mt-0.5 truncate text-xs text-muted-foreground tabular-nums'>
        {sub}
      </p>
    </div>
  )
}

/** 一台机器的内存。KVM 的剩余只认虚拟机自己报的数。 */
export function MemoryCell({ row }: { row: Row }) {
  const { machine: m, usage } = row
  const kvm = m.kind === 'kvm'
  const free = usage?.free
  return (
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
      running={m.state === 'running'}
      color='var(--m-mem)'
      format={bytes}
    />
  )
}

function Ports({ ports }: { ports: string[] | null }) {
  if (!ports) return <p className='text-sm text-muted-foreground'>读不到</p>
  if (!ports.length) {
    return <p className='text-sm text-muted-foreground'>没开端口</p>
  }
  return (
    <ul className='space-y-0.5 text-sm tabular-nums'>
      {ports.slice(0, 2).map((p) => {
        const [host, container] = [
          p.slice(0, p.lastIndexOf(':')),
          p.slice(p.lastIndexOf(':') + 1),
        ]
        return (
          <li key={p} className='truncate' title={p}>
            {host}
            <span className='text-muted-foreground'>
              {' '}
              → {container.replace('/tcp', '')}
            </span>
          </li>
        )
      })}
      {ports.length > 2 ? (
        <li className='text-xs text-muted-foreground'>
          还有 {ports.length - 2} 个
        </li>
      ) : null}
    </ul>
  )
}

function MachineRow({
  row,
  showHost,
  onOpen,
  onStart,
  onStop,
}: {
  row: Row
  showHost: boolean
  onOpen: () => void
  onStart: () => void
  onStop: () => void
}) {
  const { machine: m, job, usage, host } = row
  const ssh = sshCommand(m, usage, row.address)
  const name = m.name || m.id.slice(0, 12)
  // 反复重启的机器也要能关掉。
  const up = m.state === 'running' || m.state === 'restarting'
  const busy = job?.status === 'running'
  const since = uptime(m.started_at)
  return (
    <li
      className={cn(
        'relative grid grid-cols-2 gap-x-4 gap-y-3 px-4 py-3.5 transition-colors hover:bg-muted/40 @4xl/list:items-center @4xl/list:gap-x-6',
        COLS
      )}
    >
      <div className='col-span-2 min-w-0 pe-24 @4xl/list:col-span-1 @4xl/list:pe-0'>
        <div className='flex min-w-0 items-center gap-2'>
          <button
            type='button'
            onClick={onOpen}
            className='truncate rounded-sm text-start text-sm font-semibold outline-none after:absolute after:inset-0 hover:underline focus-visible:ring-2 focus-visible:ring-ring'
          >
            {name}
          </button>
          <KindTag kind={m.kind} />
        </div>
        <p
          className='mt-0.5 truncate text-xs text-muted-foreground'
          title={sourceOf(m)}
        >
          {sourceOf(m)}
          {m.disk_gb ? ` · ${m.disk_gb} GB 磁盘` : ''}
          {showHost ? ` · ${host.name}` : ''}
        </p>
      </div>

      <div className='col-span-2 flex min-w-0 flex-wrap items-baseline gap-x-3 gap-y-0.5 @4xl/list:col-span-1 @4xl/list:block'>
        {busy ? (
          <p className='flex items-center gap-1.5 text-sm text-[color:var(--select-fg)]'>
            <Loader2
              className='size-3.5 shrink-0 animate-spin motion-reduce:animate-none'
              aria-hidden='true'
            />
            <span className='truncate'>{job.step}</span>
          </p>
        ) : (
          <StatusMark tone={machineTone(m, usage)} className='text-sm' />
        )}
        {job?.status === 'failed' ? (
          <p
            className='truncate text-xs text-[color:var(--status-bad)]'
            title={job.error ?? undefined}
          >
            上次操作失败，点开看原因
          </p>
        ) : job?.notice && !busy ? (
          <p
            className='truncate text-xs text-[color:var(--status-caution)]'
            title={job.notice}
          >
            有一条提醒，点开看
          </p>
        ) : m.state === 'running' ? (
          <p className='text-xs text-muted-foreground tabular-nums'>
            {since === '刚开机' ? since : `已开机 ${since}`}
          </p>
        ) : null}
      </div>

      <UsageCell
        label='CPU'
        limit={m.cpus}
        unread={!m.inspected}
        used={usage === undefined ? undefined : (usage?.cpu ?? null)}
        running={m.state === 'running'}
        color='var(--m-cpu)'
        format={cores}
      />
      <MemoryCell row={row} />

      <div className='col-span-2 min-w-0 space-y-1 @4xl/list:col-span-1'>
        <p className='text-xs text-muted-foreground @4xl/list:sr-only'>
          登录和端口
        </p>
        {ssh ? <CopyChip text={ssh} className='z-10' /> : null}
        {ssh && !m.ports?.length ? null : <Ports ports={m.ports} />}
      </div>

      <div className='absolute top-3 right-3 z-10 @4xl/list:static'>
        {up ? (
          <Button
            size='sm'
            variant='outline'
            disabled={busy}
            onClick={onStop}
            aria-label={`关机 ${name}`}
          >
            <Power aria-hidden='true' />
            关机
          </Button>
        ) : isBroken(m) ? null : (
          <Button
            size='sm'
            variant='outline'
            disabled={busy}
            onClick={onStart}
            aria-label={`开机 ${name}`}
          >
            <Play aria-hidden='true' />
            开机
          </Button>
        )}
      </div>
    </li>
  )
}

/** 正在创建或创建失败的：还没有机器，先占一行。 */
function CreateRow({
  job,
  onDismiss,
}: {
  job: MachineJob
  onDismiss: () => void
}) {
  const failed = job.status === 'failed'
  return (
    <li className='flex min-w-0 flex-wrap items-center gap-x-4 gap-y-1 px-4 py-3.5'>
      <span className='flex min-w-0 items-center gap-2'>
        <span className='truncate text-sm font-semibold'>{job.name}</span>
        <KindTag kind={job.kind} />
      </span>
      {failed ? (
        <span className='min-w-0 flex-1 basis-64 text-sm break-words text-[color:var(--status-bad)]'>
          创建失败：{job.error}
        </span>
      ) : (
        <span className='flex min-w-0 flex-1 basis-64 items-center gap-1.5 text-sm text-[color:var(--select-fg)]'>
          <Loader2
            className='size-3.5 shrink-0 animate-spin motion-reduce:animate-none'
            aria-hidden='true'
          />
          <span className='min-w-0 break-words'>{job.step}</span>
        </span>
      )}
      {failed ? (
        <Button
          size='sm'
          variant='ghost'
          onClick={onDismiss}
          aria-label={`清掉 ${job.name} 的失败记录`}
        >
          <X aria-hidden='true' />
          清掉
        </Button>
      ) : null}
    </li>
  )
}

export function MachineList({
  rows,
  creating,
  showHost,
  onOpen,
  onStart,
  onStop,
  onDismiss,
}: {
  rows: Row[]
  creating: { host: string; job: MachineJob }[]
  showHost: boolean
  onOpen: (row: Row) => void
  onStart: (row: Row) => void
  onStop: (row: Row) => void
  onDismiss: (host: string, job: MachineJob) => void
}) {
  return (
    <div className='@container/list overflow-hidden rounded-xl border bg-card'>
      <div
        aria-hidden='true'
        className={cn(
          'hidden gap-x-6 border-b bg-muted/40 px-4 py-2 text-xs text-muted-foreground @4xl/list:grid',
          COLS
        )}
      >
        <span>机器</span>
        <span>状态</span>
        <span>CPU</span>
        <span>内存</span>
        <span>登录和端口</span>
        <span className='invisible h-0 overflow-hidden'>
          {/* 占住操作列的宽度，表头才和内容对齐。 */}
          <Button size='sm' variant='outline' tabIndex={-1}>
            <Power />
            关机
          </Button>
        </span>
      </div>
      <ul aria-label='机器' className='divide-y'>
        {creating.map(({ host, job }) => (
          <CreateRow
            key={job.id}
            job={job}
            onDismiss={() => onDismiss(host, job)}
          />
        ))}
        {rows.map((row) => (
          <MachineRow
            key={row.machine.id}
            row={row}
            showHost={showHost}
            onOpen={() => onOpen(row)}
            onStart={() => onStart(row)}
            onStop={() => onStop(row)}
          />
        ))}
      </ul>
    </div>
  )
}
