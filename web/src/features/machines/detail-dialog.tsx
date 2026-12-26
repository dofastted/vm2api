import { useEffect, useRef, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { Loader2, Play, Power, RotateCw, Trash2 } from 'lucide-react'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { StatusMark } from '@/components/status-mark'
import { adviceOf, guideOf, type Part } from './guide'
import { KindTag, UsagePair, type Row } from './machine-list'
import {
  draftOf,
  isBroken,
  machineTone,
  nameOf,
  RESTART,
  sizeOf,
  sizeProblem,
  sourceOf,
  uptime,
  type Size,
} from './model'
import { Fold, HowTo } from './parts'
import { machineLogsQueryOptions } from './queries'
import { SizePicker } from './size-picker'

function Logs({ host, id }: { host: string; id: string }) {
  const logs = useQuery(machineLogsQueryOptions(host, id))
  const text = logs.data?.lines.map((l) => l.text).join('')
  return (
    <pre
      tabIndex={0}
      aria-label='日志'
      className='h-72 overflow-auto rounded-md border bg-muted/30 p-3 font-mono text-xs leading-relaxed break-all whitespace-pre-wrap focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none'
    >
      {logs.error
        ? `读不到日志：${logs.error.message}`
        : logs.isLoading
          ? '加载中…'
          : text || '还没有日志'}
    </pre>
  )
}

export function Resize({
  row,
  busy,
  onResize,
}: {
  row: Row
  busy: boolean
  onResize: (size: Size) => void
}) {
  const m = row.machine
  const kvm = m.kind === 'kvm'
  const [draft, setDraft] = useState(() => draftOf(m))
  const size = sizeOf(draft, m.kind)
  const same =
    size?.cpus === m.cpus &&
    size?.memory_mb === (m.memory ?? 0) / 1024 ** 2 &&
    (!kvm || size?.disk_gb === m.disk_gb)
  const shrunk = (size?.disk_gb ?? 0) < (m.disk_gb ?? 0)
  if (!m.inspected || (kvm && m.disk_gb == null)) {
    return (
      <p className='text-sm text-muted-foreground'>
        读不到这台机器现在的大小，暂时不能改。读到后这里会自动恢复。
      </p>
    )
  }
  return (
    <div className='space-y-4'>
      {m.cpus && m.memory ? null : (
        <p className='text-sm text-muted-foreground'>
          {m.cpus || m.memory
            ? `${m.cpus ? '内存' : 'CPU'}现在没设上限。改大小时两项都要填。`
            : '现在没设上限。选一个大小就会加上，加上后不能再取消。'}
        </p>
      )}
      <SizePicker
        draft={draft}
        onChange={setDraft}
        host={row.host}
        kind={m.kind}
        diskMin={m.disk_gb ?? undefined}
      />
      <p className='text-sm text-muted-foreground'>
        {kvm
          ? '重启后生效：运行中的虚拟机会先关机，改完自动开机。磁盘只能扩大，不能缩小。'
          : '改完立即生效，不用重启。内存改到比正在用的还小时，里面的程序可能会被系统结束。'}
      </p>
      {row.outdated ? (
        <p role='alert' className='text-sm text-destructive'>
          现在显示的是旧数据，不能改大小。{row.outdated}
        </p>
      ) : null}
      <Button
        disabled={
          busy ||
          !!row.outdated ||
          !size ||
          same ||
          shrunk ||
          !!sizeProblem(size, row.host)
        }
        onClick={() => size && onResize(size)}
      >
        改成这个大小
      </Button>
    </div>
  )
}

function Facts({ row: { machine: m, host } }: { row: Row }) {
  const kvm = m.kind === 'kvm'
  // 配置没读到时，空值不能说成「没有」。
  const read = (text: string) => (m.inspected ? text : '读不到')
  const facts: [string, string][] = [
    [kvm ? '系统' : '镜像', sourceOf(m)],
    ...(kvm
      ? ([['磁盘', m.disk_gb ? `${m.disk_gb} GB` : '读不到']] as [
          string,
          string,
        ][])
      : []),
    ['宿主机', `${host.name}（${host.address}）`],
    ['开机时长', m.state === 'running' ? uptime(m.started_at) : '没在运行'],
    ['创建时间', m.created_at ? new Date(m.created_at).toLocaleString() : '—'],
    ['端口', read(m.ports?.join('、') || '没开端口')],
    [
      '重启策略',
      read(RESTART.find((r) => r.value === m.restart)?.label ?? '—'),
    ],
    ...(kvm
      ? []
      : ([['启动命令', read(m.command?.join(' ') || '镜像自带的')]] as [
          string,
          string,
        ][])),
    ['容器 ID', m.id.slice(0, 12)],
  ]
  return (
    <dl className='grid gap-x-6 gap-y-3 sm:grid-cols-2'>
      {facts.map(([k, v]) => (
        <div key={k} className='min-w-0'>
          <dt className='text-xs text-muted-foreground'>{k}</dt>
          <dd className='mt-0.5 text-sm break-words tabular-nums'>{v}</dd>
        </div>
      ))}
    </dl>
  )
}

/** 一台机器的全部信息和操作，居中弹出：左边怎么用和几段能展开的内容，右边用量和操作。 */
export function DetailDialog({
  row,
  part,
  onClose,
  onPower,
  onResize,
  onDelete,
  onDismiss,
}: {
  row: Row
  /** 打开时直接展开的那一段。 */
  part?: Part
  onClose: () => void
  onPower: (action: 'start' | 'stop' | 'restart') => void
  onResize: (size: Size) => void
  onDelete: () => void
  onDismiss: (jobId: string) => void
}) {
  const { machine: m, host, job, usage } = row
  const running = m.state === 'running'
  const up = running || m.state === 'restarting'
  const busy = job?.status === 'running'
  const broken = isBroken(m)
  const show = part ?? (adviceOf(row)?.go === 'logs' ? 'logs' : undefined)
  const target = useRef<HTMLDivElement>(null)
  useEffect(() => {
    // 从「看日志」「改大小」点进来的，直接滚到那一段。
    target.current?.scrollIntoView({ block: 'nearest' })
  }, [])
  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent
        className='machines outline-none sm:max-w-4xl'
        onOpenAutoFocus={(e) => {
          // 默认会停在「重启」上，误按回车就弹确认；停在弹窗本身。
          e.preventDefault()
          ;(e.currentTarget as HTMLElement).focus()
        }}
      >
        <DialogHeader className='pe-8 text-start'>
          <DialogTitle className='flex min-w-0 flex-wrap items-center gap-2'>
            <span className='min-w-0 break-all'>{nameOf(m)}</span>
            <KindTag kind={m.kind} />
          </DialogTitle>
          <DialogDescription asChild>
            <div>
              {busy ? (
                <span className='flex items-center gap-1.5 text-[color:var(--select-fg)]'>
                  <Loader2
                    className='size-3.5 animate-spin motion-reduce:animate-none'
                    aria-hidden='true'
                  />
                  {job.step}
                </span>
              ) : (
                <StatusMark tone={machineTone(m, usage)} className='text-sm' />
              )}
            </div>
          </DialogDescription>
        </DialogHeader>

        {job?.status === 'failed' ? (
          <Alert variant='destructive'>
            <AlertTitle>上次操作失败</AlertTitle>
            <AlertDescription className='break-words'>
              <p>{job.error}</p>
              {job.notice ? <p>{job.notice}</p> : null}
            </AlertDescription>
          </Alert>
        ) : job?.status === 'done' ? (
          <Alert>
            <AlertTitle>提醒</AlertTitle>
            <AlertDescription className='break-words'>
              {job.notice}
              <Button
                size='sm'
                variant='outline'
                className='mt-1'
                onClick={() => onDismiss(job.id)}
              >
                知道了
              </Button>
            </AlertDescription>
          </Alert>
        ) : null}

        {broken ? (
          <Alert>
            <AlertTitle>这台虚拟机没建完</AlertTitle>
            <AlertDescription>
              创建时被中断了，不能开机。删掉后重新建一台。
            </AlertDescription>
          </Alert>
        ) : null}

        <div className='grid min-w-0 gap-6 md:grid-cols-[minmax(0,1fr)_15rem]'>
          <aside className='min-w-0 space-y-4 md:order-last'>
            <UsagePair
              row={row}
              className='rounded-lg border border-[var(--m-line)] bg-[var(--m-host)] p-4 md:grid-cols-1'
            />
            <div className='flex flex-wrap gap-2 *:flex-1 md:grid'>
              {up ? (
                <>
                  <Button
                    variant='outline'
                    disabled={busy}
                    onClick={() => onPower('restart')}
                  >
                    <RotateCw aria-hidden='true' />
                    重启
                  </Button>
                  <Button
                    variant='outline'
                    disabled={busy}
                    onClick={() => onPower('stop')}
                  >
                    <Power aria-hidden='true' />
                    关机
                  </Button>
                </>
              ) : broken ? null : (
                <Button
                  variant='outline'
                  disabled={busy}
                  onClick={() => onPower('start')}
                >
                  <Play aria-hidden='true' />
                  开机
                </Button>
              )}
              <Button
                variant='destructive-outline'
                disabled={busy}
                onClick={onDelete}
              >
                <Trash2 aria-hidden='true' />
                删除
              </Button>
            </div>
          </aside>
          <div className='min-w-0 space-y-4'>
            {running ? (
              <section className='space-y-4'>
                <h3 className='text-sm font-semibold'>怎么用</h3>
                <HowTo guide={guideOf(row)} />
              </section>
            ) : null}
            <div className='divide-y border-y'>
              {broken ? null : (
                <>
                  <div ref={part === 'logs' ? target : null}>
                    <Fold title='日志' open={show === 'logs'}>
                      <Logs host={host.id} id={m.id} />
                    </Fold>
                  </div>
                  <div ref={part === 'size' ? target : null}>
                    <Fold title='改大小' open={show === 'size'}>
                      <Resize
                        key={`${m.cpus}-${m.memory}-${m.disk_gb}`}
                        row={row}
                        busy={busy}
                        onResize={onResize}
                      />
                    </Fold>
                  </div>
                </>
              )}
              <Fold
                title='全部信息'
                open={show === 'info' || (!running && !show)}
              >
                <Facts row={row} />
              </Fold>
            </div>
          </div>
        </div>
      </DialogContent>
    </Dialog>
  )
}
