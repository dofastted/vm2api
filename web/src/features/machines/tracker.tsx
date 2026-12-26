import { useEffect, useState } from 'react'
import { Check, Loader2 } from 'lucide-react'
import { cn } from '@/lib/utils'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { fixOf, guideOf, stageOf, type Part, type Phase } from './guide'
import { KindTag, type Row } from './machine-list'
import { nameOf } from './model'
import { HowTo, Working } from './parts'
import type { MachineJob, MachineKind } from './queries'

/** 创建走到哪一段，下面是后端的原话；不认得的步骤只显示原话。 */
function Progress({ job }: { job: MachineJob }) {
  const stage = stageOf(job.kind, job.step)
  if (!stage) return <Working>{job.step}</Working>
  const { names, now, pct } = stage
  return (
    <div className='space-y-4'>
      <ol className='grid gap-2 sm:auto-cols-fr sm:grid-flow-col sm:gap-4'>
        {names.map((name, i) => (
          <li
            key={name}
            aria-current={i === now ? 'step' : undefined}
            className={cn(
              'flex items-center gap-2.5 text-sm sm:border-t-2 sm:pt-2.5',
              i <= now
                ? 'sm:border-[var(--m-mem)]'
                : 'text-muted-foreground sm:border-[var(--track)]',
              i === now && 'font-medium'
            )}
          >
            <span className='grid size-5 shrink-0 place-items-center text-[color:var(--m-mem)]'>
              {i < now ? (
                <Check className='size-4' strokeWidth={2.5} aria-label='完成' />
              ) : i === now ? (
                <Loader2
                  className='size-4 animate-spin motion-reduce:animate-none'
                  aria-label='进行中'
                />
              ) : (
                <span className='size-1.5 rounded-full bg-muted-foreground opacity-50' />
              )}
            </span>
            {name}
          </li>
        ))}
      </ol>
      {pct == null ? null : (
        <span
          role='progressbar'
          aria-label='下载进度'
          aria-valuenow={pct}
          aria-valuemin={0}
          aria-valuemax={100}
          className='block h-1.5 overflow-hidden rounded-full bg-[var(--track)]'
        >
          <span
            className='block h-full rounded-full bg-[var(--m-mem)] transition-[width] duration-300 motion-reduce:transition-none'
            style={{ width: `${pct}%` }}
          />
        </span>
      )}
      <p
        role='status'
        className='text-sm break-words text-muted-foreground tabular-nums'
      >
        {job.step}
      </p>
    </div>
  )
}

/** 任务和机器都查不到：多半只是差一次刷新，催一下；一直没有就照实说。 */
function Missing({
  onRefresh,
  onClose,
}: {
  onRefresh: () => void
  onClose: () => void
}) {
  const [tries, setTries] = useState(0)
  const gone = tries >= 5
  useEffect(() => {
    if (gone) return
    const timer = window.setTimeout(() => {
      onRefresh()
      setTries((n) => n + 1)
    }, 1500)
    return () => window.clearTimeout(timer)
  }, [tries, gone, onRefresh])
  return gone ? (
    <div className='space-y-4'>
      <p className='text-sm'>
        没找到这台机器，也没有它的创建记录。可能已经被删掉，或者面板重启过。
      </p>
      <Button onClick={onClose}>知道了</Button>
    </div>
  ) : (
    <Working>正在确认结果…</Working>
  )
}

/** 刚建的那台：进度、失败和「接下来怎么用」都写在页面最上面，不弹窗。 */
export function Tracker({
  name,
  kind,
  phase,
  saved,
  onRefresh,
  onRetry,
  onDismiss,
  onClose,
  onOpen,
}: {
  name: string
  kind: MachineKind
  phase: Exclude<Phase, { at: 'listed' }>
  /** 创建时填的内容还在，可以改一下再建。 */
  saved: boolean
  onRefresh: () => void
  onRetry: (field?: string) => void
  /** 清掉后端那条任务记录。 */
  onDismiss: () => void
  onClose: () => void
  onOpen: (row: Row, part?: Part) => void
}) {
  let title = `正在建「${name}」`
  let body = <Missing onRefresh={onRefresh} onClose={onClose} />

  if (phase.at === 'running') {
    body = (
      <>
        <Progress job={phase.job} />
        <p className='text-sm text-muted-foreground'>离开这一页也会继续建。</p>
      </>
    )
  } else if (phase.at === 'failed') {
    const fix = fixOf(phase.job.error ?? '')
    title = `「${name}」没建成`
    body = (
      <>
        <div className='space-y-1 text-sm'>
          <p
            role='alert'
            className='font-medium break-words text-[color:var(--status-bad)]'
          >
            {phase.job.error}
          </p>
          {fix ? <p>{fix.text}</p> : null}
          <p className='text-muted-foreground'>
            {saved
              ? '刚才填的内容都还在。'
              : '刚才填的内容没有保存下来，要重新填一遍。'}
          </p>
        </div>
        <div className='flex flex-wrap gap-2'>
          <Button onClick={() => onRetry(fix?.field)}>
            {saved ? '改一下再建' : '重新填'}
          </Button>
          <Button
            variant='outline'
            onClick={() => {
              onDismiss()
              onClose()
            }}
          >
            清掉这条记录
          </Button>
        </div>
      </>
    )
  } else if (phase.at === 'ready') {
    const { row, notice } = phase
    // 刚建好只说最先要做的，其余在详情里。
    const all = guideOf(row)
    const guide = { ...all, steps: all.steps.filter((s) => !s.later) }
    const up = row.machine.state === 'running'
    const close = () => {
      if (notice) onDismiss()
      onClose()
    }
    title = `「${nameOf(row.machine)}」${
      notice
        ? '建好了，但要看一下'
        : guide.waiting === 'stuck'
          ? '建好了，但 SSH 没响应'
          : guide.waiting
            ? '建好了，正在等它能登录'
            : '可以用了'
    }`
    body = (
      <>
        {notice ? (
          <Alert>
            <AlertDescription className='break-words'>
              {notice.notice}
            </AlertDescription>
          </Alert>
        ) : null}
        {up ? <HowTo guide={guide} wide /> : null}
        <div className='flex flex-wrap gap-2'>
          {up ? null : (
            <Button onClick={() => onOpen(row, 'logs')}>看日志</Button>
          )}
          <Button variant={up ? 'default' : 'outline'} onClick={close}>
            知道了
          </Button>
          <Button variant='outline' onClick={() => onOpen(row)}>
            打开详情
          </Button>
        </div>
      </>
    )
  }

  return (
    <section
      aria-label={title}
      className='space-y-4 rounded-xl border bg-card p-4 sm:p-6'
    >
      <h2 className='flex min-w-0 flex-wrap items-center gap-2 text-lg font-semibold break-all'>
        {title}
        <KindTag kind={kind} />
      </h2>
      {body}
    </section>
  )
}
