import { useEffect, useMemo, useRef, useState } from 'react'
import type { VmProxySnap } from '@/types/panel-vm'
import { AlertTriangle, CheckCircle2, CircleSlash, XCircle } from 'lucide-react'
import { toast } from 'sonner'
import { consumeSubmitEnter } from '@/lib/submit-enter'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Progress } from '@/components/ui/progress'
import {
  matchesProxyBatchConfirmPhrase,
  partitionProxyBatchTargets,
  proxyBatchConfirmPhrase,
  proxyBatchKeepSelectedHint,
  proxyDisplayTitle,
  runProxyBatchOperation,
  summarizeProxyBatchImpact,
  summarizeProxyBatchOutcomes,
  type ProxyBatchAction,
  type ProxyBatchProgress,
} from '@/features/proxies/proxy-batch-model'
import {
  proxyBoundIds,
  proxyIsLocal,
  proxyStatusLabel,
} from '@/features/proxies/proxy-sort'
import { useRefreshProxies } from '@/features/proxies/queries'

const ACTION_META: Record<
  ProxyBatchAction,
  {
    title: string
    confirmLabel: string
    doneVerb: string
    destructive?: boolean
  }
> = {
  probe: {
    title: '批量测通代理',
    confirmLabel: '开始测通',
    doneVerb: '测通',
  },
  anthropic: {
    title: '批量检测 Anthropic 连通性',
    confirmLabel: '开始检测',
    doneVerb: '检测 Anthropic',
  },
  geo: {
    title: '批量检测出口地理',
    confirmLabel: '开始检测',
    doneVerb: '检测地理',
  },
  enable: {
    title: '批量启用代理',
    confirmLabel: '确认启用',
    doneVerb: '启用',
  },
  disable: {
    title: '批量禁用代理',
    confirmLabel: '确认禁用',
    doneVerb: '禁用',
    destructive: true,
  },
  delete: {
    title: '批量删除代理',
    confirmLabel: '开始串行删除',
    doneVerb: '删除',
    destructive: true,
  },
}

/** 写成字符串而不是 JSX 文本：JSX 折行会在中文中间塞进空格。 */
const ANTHROPIC_NOTE =
  '经各代理连接 api.anthropic.com:443，只做 TLS 握手，不发送任何请求内容；结果不影响代理的健康状态，失败也不会让代理下线。'

type Phase = 'confirm' | 'running' | 'summary'

export function ProxyBatchDialog({
  action,
  selectedProxies,
  onOpenChange,
  onFinished,
}: {
  action: ProxyBatchAction | null
  selectedProxies: readonly VmProxySnap[]
  onOpenChange: (open: boolean) => void
  /** 仅移除成功项，失败与未执行项保留勾选以便重试或直接后续处理。 */
  onFinished: (succeededIds: string[]) => void
}) {
  const refresh = useRefreshProxies()
  const [phase, setPhase] = useState<Phase>('confirm')
  const [confirmInput, setConfirmInput] = useState('')
  const [stopRequested, setStopRequested] = useState(false)
  const [progress, setProgress] = useState<ProxyBatchProgress | null>(null)
  const stopRef = useRef(false)
  const snapshotRef = useRef<VmProxySnap[]>([])

  useEffect(() => {
    if (!action) return
    setPhase('confirm')
    setConfirmInput('')
    setStopRequested(false)
    setProgress(null)
    stopRef.current = false
  }, [action])

  const partition = useMemo(
    () =>
      action
        ? partitionProxyBatchTargets(action, selectedProxies)
        : { eligible: [], skipped: [] },
    [action, selectedProxies]
  )
  const eligible =
    phase === 'confirm' ? partition.eligible : snapshotRef.current
  const skipped = phase === 'confirm' ? partition.skipped : []
  const impact = useMemo(() => summarizeProxyBatchImpact(eligible), [eligible])

  if (!action) return null

  const meta = ACTION_META[action]
  const phrase = proxyBatchConfirmPhrase(action, eligible.length)
  const confirmReady =
    eligible.length > 0 &&
    matchesProxyBatchConfirmPhrase(action, eligible.length, confirmInput)
  const isDestructive = Boolean(
    meta.destructive && (action === 'delete' || impact.totalBoundVms > 0)
  )

  const startBatch = async () => {
    if (!confirmReady || phase !== 'confirm') return
    const targets = partition.eligible.slice()
    snapshotRef.current = targets
    stopRef.current = false
    setStopRequested(false)
    setPhase('running')

    const result = await runProxyBatchOperation({
      action,
      targets,
      shouldStop: () => stopRef.current,
      onProgress: (next) => setProgress(next),
    })

    const counts = summarizeProxyBatchOutcomes(result.outcomes)
    const succeededIds = result.outcomes
      .filter((o) => o.status === 'succeeded')
      .map((o) => o.id)

    await refresh()
    onFinished(succeededIds)

    const needsReport =
      counts.failed > 0 || counts.warned > 0 || counts.cancelled > 0
    if (!needsReport) {
      toast.success(`已${meta.doneVerb} ${counts.succeeded} 条代理`)
      onOpenChange(false)
      return
    }

    if (counts.succeeded > 0) {
      toast.warning(
        `批量${meta.doneVerb}完成：成功 ${counts.succeeded}${counts.failed ? `，失败 ${counts.failed}` : ''}${counts.cancelled ? `，未执行 ${counts.cancelled}` : ''}`
      )
    } else {
      toast.error(`批量${meta.doneVerb}失败：共 ${counts.failed} 条失败`)
    }
    setProgress(result)
    setPhase('summary')
  }

  const pct =
    progress && progress.total > 0
      ? Math.round((progress.completed / progress.total) * 100)
      : 0
  const counts = progress
    ? summarizeProxyBatchOutcomes(progress.outcomes)
    : null
  const currentProxy = progress?.currentId
    ? eligible.find((p) => p.id === progress.currentId)
    : undefined

  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open && phase === 'running') return
        onOpenChange(open)
      }}
    >
      <DialogContent
        className='sm:max-w-lg'
        onEscapeKeyDown={(e) => {
          if (phase === 'running') e.preventDefault()
        }}
        onPointerDownOutside={(e) => {
          if (phase === 'running') e.preventDefault()
        }}
      >
        <DialogHeader>
          <DialogTitle>{meta.title}</DialogTitle>
          <DialogDescription>
            {phase === 'confirm'
              ? `本次将对 ${eligible.length} 条代理执行「${meta.doneVerb}」${
                  skipped.length
                    ? `（已自动跳过 ${skipped.length} 条不适用代理）`
                    : ''
                }。`
              : phase === 'running'
                ? action === 'delete'
                  ? '正在逐条串行删除代理并清理绑定关系，请稍候。'
                  : '正在批量执行，请稍候。'
                : '批量执行结束，请核对下方明细。'}
          </DialogDescription>
        </DialogHeader>

        {phase === 'confirm' ? (
          <div className='space-y-3'>
            {action === 'anthropic' ? (
              <p className='rounded-md border bg-muted/40 p-2.5 text-xs text-muted-foreground'>
                {ANTHROPIC_NOTE}
              </p>
            ) : null}

            {action === 'disable' && impact.totalBoundVms > 0 ? (
              <p className='rounded-md border border-amber-500/40 bg-amber-500/10 p-2.5 text-xs text-foreground'>
                其中{' '}
                <span className='font-semibold tabular-nums'>
                  {impact.boundProxies}
                </span>{' '}
                条代理正绑定着{' '}
                <span className='font-semibold tabular-nums'>
                  {impact.totalBoundVms}
                </span>{' '}
                台槽位：禁用后这些槽位会立即停止调度，直至重新启用代理或换绑。
              </p>
            ) : null}

            {action === 'delete' ? (
              <div className='space-y-2 text-xs'>
                {impact.totalBoundVms > 0 ? (
                  <p className='rounded-md border border-destructive/40 bg-destructive/10 p-2.5 text-destructive'>
                    警告：其中{' '}
                    <span className='font-semibold tabular-nums'>
                      {impact.boundProxies}
                    </span>{' '}
                    条代理正被{' '}
                    <span className='font-semibold tabular-nums'>
                      {impact.totalBoundVms}
                    </span>{' '}
                    台槽位使用。删除后将自动解绑并停止这些槽位的调度，需重新绑定可用代理后才能恢复。
                  </p>
                ) : (
                  <p className='text-destructive'>
                    删除代理不可恢复，选中条目将从代理池中永久移除。
                  </p>
                )}
                {impact.localCount > 0 ? (
                  <p className='rounded-md border border-amber-500/40 bg-amber-500/10 p-2.5 text-foreground'>
                    包含 {impact.localCount}{' '}
                    条本地直连出口代理（删除后可在「添加代理」中重新添加）。
                  </p>
                ) : null}
              </div>
            ) : null}

            <div className='max-h-44 space-y-1 overflow-y-auto rounded-md border bg-muted/30 p-2'>
              {eligible.map((proxy) => {
                const boundCount = proxyBoundIds(proxy).length
                const isLocal = proxyIsLocal(proxy)
                return (
                  <div
                    key={proxy.id}
                    className='flex items-center justify-between gap-2 rounded px-1.5 py-1 text-xs'
                  >
                    <span className='min-w-0 truncate font-mono'>
                      {proxyDisplayTitle(proxy)}
                    </span>
                    <span className='flex shrink-0 items-center gap-1'>
                      {isLocal ? (
                        <span className='rounded bg-amber-500/15 px-1.5 py-0.5 text-[10px] font-medium text-amber-700 dark:text-amber-300'>
                          本地代理
                        </span>
                      ) : null}
                      {boundCount > 0 ? (
                        <span
                          className={
                            action === 'delete' || action === 'disable'
                              ? 'rounded bg-destructive/15 px-1.5 py-0.5 text-[10px] font-medium text-destructive tabular-nums'
                              : 'rounded bg-muted px-1.5 py-0.5 text-[10px] text-muted-foreground tabular-nums'
                          }
                        >
                          已绑 {boundCount} 槽
                        </span>
                      ) : (
                        <span className='text-[10px] text-muted-foreground'>
                          {proxyStatusLabel(proxy)}
                        </span>
                      )}
                    </span>
                  </div>
                )
              })}
            </div>

            {skipped.length > 0 ? (
              <p className='text-xs text-muted-foreground'>
                已自动跳过 {skipped.length} 条：{skipped[0].reason}
                {skipped.length > 1 ? ' 等' : ''}。
              </p>
            ) : null}

            {phrase ? (
              <div className='space-y-1.5'>
                <label
                  htmlFor='proxy-batch-confirm-input'
                  className='block text-xs text-muted-foreground'
                >
                  请输入{' '}
                  <code className='rounded bg-muted px-1.5 py-0.5 font-mono font-semibold text-foreground'>
                    {phrase}
                  </code>{' '}
                  以确认：
                </label>
                <Input
                  id='proxy-batch-confirm-input'
                  autoFocus
                  autoComplete='off'
                  spellCheck={false}
                  placeholder={phrase}
                  value={confirmInput}
                  onChange={(e) => setConfirmInput(e.target.value)}
                  onKeyDown={(event) => {
                    if (confirmReady && consumeSubmitEnter(event)) {
                      void startBatch()
                    }
                  }}
                />
              </div>
            ) : null}
          </div>
        ) : null}

        {phase === 'running' && progress ? (
          <div className='space-y-3 py-2'>
            <Progress
              value={pct}
              aria-label='批量执行进度'
              aria-valuetext={`进度 ${progress.completed} / ${progress.total}（${pct}%）`}
            />
            <div aria-live='polite' className='space-y-2'>
              <div className='flex items-center justify-between gap-2 text-xs tabular-nums'>
                <span className='min-w-0 truncate text-muted-foreground'>
                  进度 {progress.completed} / {progress.total}
                  {progress.currentId ? (
                    <>
                      {' '}
                      · 当前{' '}
                      <span className='font-mono text-foreground'>
                        {currentProxy
                          ? proxyDisplayTitle(currentProxy)
                          : progress.currentId}
                      </span>
                    </>
                  ) : null}
                </span>
                <span className='shrink-0 font-mono text-muted-foreground'>
                  {pct}%
                </span>
              </div>
              {counts ? (
                <div className='flex gap-3 text-xs text-muted-foreground tabular-nums'>
                  <span>成功 {counts.succeeded}</span>
                  {counts.failed > 0 ? (
                    <span className='text-destructive'>
                      失败 {counts.failed}
                    </span>
                  ) : null}
                  {counts.cancelled > 0 ? (
                    <span>未执行 {counts.cancelled}</span>
                  ) : null}
                </div>
              ) : null}
            </div>
            {stopRequested ? (
              <p className='text-xs text-muted-foreground'>
                已请求停止，等待当前代理执行完成后结束剩余项…
              </p>
            ) : null}
          </div>
        ) : null}

        {phase === 'summary' && progress && counts ? (
          <div className='space-y-3'>
            <div className='flex flex-wrap gap-3 rounded-md border bg-muted/30 px-3 py-2 text-xs tabular-nums'>
              <span className='inline-flex items-center gap-1 text-[color:var(--status-ok)]'>
                <CheckCircle2 className='size-3.5' />
                成功 {counts.succeeded}
              </span>
              {counts.warned > 0 ? (
                <span className='inline-flex items-center gap-1 text-[color:var(--status-warn)]'>
                  <AlertTriangle className='size-3.5' />
                  提醒 {counts.warned}
                </span>
              ) : null}
              {counts.failed > 0 ? (
                <span className='inline-flex items-center gap-1 text-destructive'>
                  <XCircle className='size-3.5' />
                  失败 {counts.failed}
                </span>
              ) : null}
              {counts.cancelled > 0 ? (
                <span className='inline-flex items-center gap-1 text-muted-foreground'>
                  <CircleSlash className='size-3.5' />
                  未执行 {counts.cancelled}
                </span>
              ) : null}
            </div>
            <div className='max-h-56 space-y-1.5 overflow-y-auto rounded-md border p-2 text-xs'>
              {progress.outcomes
                .filter((item) => item.status !== 'succeeded' || item.warning)
                .map((item) => (
                  <div
                    key={item.id}
                    className='flex items-start justify-between gap-2 rounded bg-muted/30 px-2 py-1.5'
                  >
                    <span className='min-w-0 truncate font-mono font-medium'>
                      {item.label}
                    </span>
                    <span
                      className={
                        item.status === 'failed'
                          ? 'shrink-0 text-right text-destructive'
                          : item.status === 'cancelled'
                            ? 'shrink-0 text-right text-muted-foreground'
                            : 'shrink-0 text-right text-[color:var(--status-warn)]'
                      }
                    >
                      {item.status === 'failed'
                        ? item.error
                        : item.status === 'cancelled'
                          ? '已停止，未执行'
                          : item.warning}
                    </span>
                  </div>
                ))}
            </div>
            {counts.failed > 0 || counts.cancelled > 0 ? (
              <p className='text-xs text-muted-foreground'>
                {proxyBatchKeepSelectedHint(action)}
              </p>
            ) : null}
          </div>
        ) : null}

        <DialogFooter>
          {phase === 'confirm' ? (
            <>
              <Button
                type='button'
                variant='outline'
                onClick={() => onOpenChange(false)}
              >
                取消
              </Button>
              <Button
                type='button'
                variant={isDestructive ? 'destructive' : 'default'}
                disabled={!confirmReady}
                onClick={() => void startBatch()}
              >
                {meta.confirmLabel}
              </Button>
            </>
          ) : phase === 'running' ? (
            <Button
              type='button'
              variant='outline'
              disabled={stopRequested}
              onClick={() => {
                stopRef.current = true
                setStopRequested(true)
              }}
            >
              {stopRequested ? '正在停止…' : '停止剩余'}
            </Button>
          ) : (
            <Button type='button' onClick={() => onOpenChange(false)}>
              关闭
            </Button>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
