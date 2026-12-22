import { useState } from 'react'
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
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { StatusMark } from '@/components/status-mark'
import { KindTag, UsageCell, type Row } from './machine-list'
import {
  bytes,
  cores,
  draftOf,
  machineTone,
  sizeOf,
  tooBig,
  uptime,
  type Size,
} from './model'
import { machineLogsQueryOptions } from './queries'
import { SizePicker } from './size-picker'

const RESTART_TEXT: Record<string, string> = {
  'unless-stopped': '自动重启（手动关机后除外）',
  always: '总是自动重启',
  'on-failure': '出错时重启',
  no: '不自动重启',
}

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
  const [draft, setDraft] = useState(() => draftOf(m))
  const size = sizeOf(draft)
  const same =
    size?.cpus === m.cpus && size?.memory_mb === (m.memory ?? 0) / 1024 ** 2
  if (!m.inspected) {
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
      <SizePicker draft={draft} onChange={setDraft} host={row.host} />
      <p className='text-sm text-muted-foreground'>
        改完立即生效，不用重启。内存改到比正在用的还小时，里面的程序可能会被系统结束。
      </p>
      {row.outdated ? (
        <p role='alert' className='text-sm text-destructive'>
          现在显示的是旧数据，不能改大小。{row.outdated}
        </p>
      ) : null}
      <Button
        disabled={
          busy || !!row.outdated || !size || same || !!tooBig(size, row.host)
        }
        onClick={() => size && onResize(size)}
      >
        改成这个大小
      </Button>
    </div>
  )
}

/** 一台机器的全部信息和操作。居中弹出。 */
export function DetailDialog({
  row,
  onClose,
  onPower,
  onResize,
  onDelete,
  onDismiss,
}: {
  row: Row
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
  const used = (key: 'cpu' | 'memory') =>
    usage === undefined ? undefined : (usage?.[key] ?? null)
  // 配置没读到时，空值不能说成「没有」。
  const read = (text: string) => (m.inspected ? text : '读不到')
  const facts: [string, string][] = [
    ['镜像', m.image],
    ['宿主机', `${host.name}（${host.address}）`],
    ['开机时长', running ? uptime(m.started_at) : '没在运行'],
    ['创建时间', m.created_at ? new Date(m.created_at).toLocaleString() : '—'],
    ['端口', read(m.ports?.join('、') || '没开端口')],
    ['重启策略', read(RESTART_TEXT[m.restart ?? ''] ?? '—')],
    ['启动命令', read(m.command?.join(' ') || '镜像自带的')],
    ['容器 ID', m.id.slice(0, 12)],
  ]
  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent className='machines sm:max-w-2xl'>
        <DialogHeader className='pe-8 text-start'>
          <DialogTitle className='flex min-w-0 flex-wrap items-center gap-2'>
            <span className='min-w-0 break-all'>
              {m.name || m.id.slice(0, 12)}
            </span>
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
                <StatusMark tone={machineTone(m)} className='text-sm' />
              )}
            </div>
          </DialogDescription>
        </DialogHeader>

        {job?.status === 'failed' ? (
          <Alert variant='destructive'>
            <AlertTitle>上次操作失败</AlertTitle>
            <AlertDescription className='break-words'>
              {job.error}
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

        <div className='flex flex-wrap gap-2'>
          {up ? (
            <>
              <Button
                size='sm'
                variant='outline'
                disabled={busy}
                onClick={() => onPower('restart')}
              >
                <RotateCw aria-hidden='true' />
                重启
              </Button>
              <Button
                size='sm'
                variant='outline'
                disabled={busy}
                onClick={() => onPower('stop')}
              >
                <Power aria-hidden='true' />
                关机
              </Button>
            </>
          ) : (
            <Button
              size='sm'
              variant='outline'
              disabled={busy}
              onClick={() => onPower('start')}
            >
              <Play aria-hidden='true' />
              开机
            </Button>
          )}
          <Button
            size='sm'
            variant='destructive-outline'
            className='ms-auto'
            disabled={busy}
            onClick={onDelete}
          >
            <Trash2 aria-hidden='true' />
            删除
          </Button>
        </div>

        <Tabs defaultValue='info' className='min-w-0'>
          <TabsList>
            <TabsTrigger value='info'>信息</TabsTrigger>
            <TabsTrigger value='logs'>日志</TabsTrigger>
            <TabsTrigger value='size'>改大小</TabsTrigger>
          </TabsList>
          <TabsContent value='info' className='space-y-4 pt-2'>
            <div className='grid grid-cols-2 gap-4 rounded-lg border border-[var(--m-line)] bg-[var(--m-host)] p-4'>
              <UsageCell
                label='CPU'
                limit={m.cpus}
                unread={!m.inspected}
                used={used('cpu')}
                running={running}
                color='var(--m-cpu)'
                format={cores}
              />
              <UsageCell
                label='内存'
                limit={m.memory}
                unread={!m.inspected}
                used={used('memory')}
                running={running}
                color='var(--m-mem)'
                format={bytes}
              />
            </div>
            <dl className='grid gap-x-6 gap-y-3 sm:grid-cols-2'>
              {facts.map(([k, v]) => (
                <div key={k} className='min-w-0'>
                  <dt className='text-xs text-muted-foreground'>{k}</dt>
                  <dd className='mt-0.5 text-sm break-words tabular-nums'>
                    {v}
                  </dd>
                </div>
              ))}
            </dl>
          </TabsContent>
          <TabsContent value='logs' className='pt-2'>
            <Logs host={host.id} id={m.id} />
          </TabsContent>
          <TabsContent value='size' className='pt-2'>
            <Resize
              key={`${m.cpus}-${m.memory}`}
              row={row}
              busy={busy}
              onResize={onResize}
            />
          </TabsContent>
        </Tabs>
      </DialogContent>
    </Dialog>
  )
}
