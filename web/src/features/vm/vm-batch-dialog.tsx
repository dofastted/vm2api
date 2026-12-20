import {
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  type RefObject,
} from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { AlertTriangle, CheckCircle2, CircleSlash, XCircle } from 'lucide-react'
import { toast } from 'sonner'
import { consumeSubmitEnter } from '@/lib/submit-enter'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Progress } from '@/components/ui/progress'
import { ChoiceTiles } from '@/components/choice-tiles'
import { SlotIdentity } from '@/components/platform-chip'
import { clusterNodesQueryOptions } from '@/features/cluster/queries'
import { GEMINI_INVENTORY_KEY } from '@/features/import/gemini-operations'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { isActiveVmPointer } from '@/features/vm/active-vm'
import { NodeGoneDeleteOption } from '@/features/vm/delete-active-hint'
import {
  cragHostStatusQueryOptions,
  vmQueryOptions,
  vmsListQueryOptions,
} from '@/features/vm/queries'
import {
  batchConfirmPhrase,
  matchesBatchConfirmPhrase,
  nodeGoneMapForTargets,
  partitionBatchTargets,
  planBatchDeleteActiveVm,
  runVmBatchOperation,
  summarizeBatchOutcomes,
  type VmBatchAction,
  type VmBatchProgress,
  type VmBatchPermissions,
  type VmBatchResetMode,
} from '@/features/vm/vm-batch-model'
import { PendingVmWrite } from './pending-vm-write'
import { VmDialog } from './vm-dialog'
import { VmDialogActions } from './vm-dialog-actions'

export const VM_RESET_CHOICES: {
  value: 'keep' | 'traits'
  title: string
  detail: string
}[] = [
  {
    value: 'keep',
    title: '保留原数据重建',
    detail: '留下凭证、指纹、主机名和统计，只换容器里的服务。',
  },
  {
    value: 'traits',
    title: '重建新特征',
    detail: '清掉凭证和家目录，重新生成主机名、machine-id 和设备特征。',
  },
]

const ACTION_META: Record<
  VmBatchAction,
  {
    title: string
    confirmLabel: string
    doneVerb: string
  }
> = {
  recover: {
    title: '批量恢复状态',
    confirmLabel: '确认恢复状态',
    doneVerb: '恢复状态',
  },
  enable: {
    title: '批量开启调度',
    confirmLabel: '确认开启调度',
    doneVerb: '开启调度',
  },
  disable: {
    title: '批量关闭调度',
    confirmLabel: '确认关闭调度',
    doneVerb: '关闭调度',
  },
  reset: {
    title: '批量重置槽位',
    confirmLabel: '开始串行重建',
    doneVerb: '重建槽位',
  },
  delete: {
    title: '批量删除槽位',
    confirmLabel: '开始串行删除',
    doneVerb: '删除',
  },
}

type Phase = 'confirm' | 'running' | 'summary'

export function VmBatchDialog({
  action,
  perms,
  returnFocusRef,
  selectedVms,
  allNormalVms,
  onOpenChange,
  onFinished,
}: {
  action: VmBatchAction
  perms: VmBatchPermissions
  returnFocusRef: RefObject<HTMLButtonElement | null>
  selectedVms: readonly Vm[]
  allNormalVms: readonly Vm[]
  onOpenChange: (open: boolean) => void
  /** 仅移除成功项，失败与未执行项保留选中以便重试。 */
  onFinished: (succeededIds: string[], allSucceeded: boolean) => void
}) {
  const qc = useQueryClient()
  const [phase, setPhase] = useState<Phase>('confirm')
  const [resetMode, setResetMode] = useState<VmBatchResetMode>('keep')
  const [confirmInput, setConfirmInput] = useState('')
  const [forceNodeGone, setForceNodeGone] = useState(false)
  const [stopRequested, setStopRequested] = useState(false)
  const [progress, setProgress] = useState<VmBatchProgress | null>(null)
  const stopRef = useRef(false)
  const started = useRef(false)
  const proof = useRef<HTMLInputElement>(null)
  const stopButton = useRef<HTMLButtonElement>(null)
  const summary = useRef<HTMLDivElement>(null)
  useEffect(() => {
    if (phase === 'summary') summary.current?.focus()
  }, [phase])
  const confirmInputId = useId()
  // 只在弹窗打开时取快照，之后轮询只能作废确认，不能替换目标。
  const [confirmSnapshot] = useState(() => {
    const snapshot = partitionBatchTargets(action, selectedVms)
    const plan = planBatchDeleteActiveVm(snapshot.eligible, allNormalVms)
    return {
      ...snapshot,
      replacement: plan.kind === 'switch' ? plan.replacement.id : undefined,
      plan: plan.kind,
    }
  })

  const eligible = confirmSnapshot.eligible
  const skipped = phase === 'confirm' ? confirmSnapshot.skipped : []

  const hasRemoteDeleteTargets =
    action === 'delete' && eligible.some((vm) => !vm.gemini && !!vm.node_id)
  const nodesQ = useQuery({
    ...clusterNodesQueryOptions(),
    enabled: hasRemoteDeleteTargets,
  })
  const goneMap = useMemo(
    () =>
      action === 'delete'
        ? nodeGoneMapForTargets(eligible, nodesQ.data)
        : new Map(),
    [action, eligible, nodesQ.data]
  )
  const goneIds = useMemo(() => new Set<string>(goneMap.keys()), [goneMap])
  const firstGoneState = goneMap.values().next().value ?? null

  const activePlan = useMemo(
    () =>
      action === 'delete'
        ? planBatchDeleteActiveVm(eligible, allNormalVms)
        : ({ kind: 'normal' } as const),
    [action, eligible, allNormalVms]
  )

  const meta = ACTION_META[action]
  const phrase = batchConfirmPhrase(action, eligible.length)
  const current = partitionBatchTargets(action, selectedVms).eligible
  const allowed =
    perms[action === 'enable' || action === 'disable' ? 'schedule' : action]
  const changed =
    !allowed ||
    current.length !== eligible.length ||
    eligible.some((vm, i) => {
      const next = current[i]
      return (
        vm.id !== next.id ||
        Boolean(vm.gemini) !== Boolean(next.gemini) ||
        vm.node_id !== next.node_id ||
        (action === 'delete' &&
          isActiveVmPointer(vm) !== isActiveVmPointer(next)) ||
        (action === 'recover' &&
          (vm.cooldown_until !== next.cooldown_until ||
            vm.circuit?.open_until !== next.circuit?.open_until ||
            vm.restriction_reason !== next.restriction_reason))
      )
    }) ||
    (action === 'delete' &&
      (activePlan.kind !== confirmSnapshot.plan ||
        (activePlan.kind === 'switch' &&
          activePlan.replacement.id !== confirmSnapshot.replacement)))
  const [invalid, setInvalid] = useState(false)
  useEffect(() => {
    if (phase === 'confirm' && changed) setInvalid(true)
  }, [phase, changed])
  const goneTargets = JSON.stringify([...goneMap])
  useEffect(() => {
    setForceNodeGone(false)
    setConfirmInput('')
  }, [goneTargets])
  const blocked =
    changed ||
    invalid ||
    eligible.length === 0 ||
    (action === 'delete' && activePlan.kind === 'blocked')
  const confirmReady =
    !blocked && matchesBatchConfirmPhrase(action, eligible.length, confirmInput)
  const isDestructive = action !== 'enable'

  const invalidateAfterBatch = async (targets: readonly Vm[]) => {
    const hasGemini = targets.some((vm) => Boolean(vm.gemini))
    const hasNormal = targets.some((vm) => !vm.gemini)
    const keys: Promise<unknown>[] = [
      qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
    ]
    if (hasNormal) {
      keys.push(
        qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey })
      )
      if (action === 'delete') {
        keys.push(
          qc.invalidateQueries({
            queryKey: cragHostStatusQueryOptions().queryKey,
          })
        )
      } else {
        for (const vm of targets) {
          if (!vm.gemini) {
            keys.push(
              qc.invalidateQueries({ queryKey: vmQueryOptions(vm.id).queryKey })
            )
          }
        }
      }
    }
    if (hasGemini) {
      keys.push(qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY }))
    }
    await Promise.all(keys)
  }

  const startBatch = async () => {
    if (!confirmReady || phase !== 'confirm' || started.current) return
    started.current = true
    const targets = confirmSnapshot.eligible.slice()
    stopRef.current = false
    setStopRequested(false)
    setPhase('running')

    const result = await runVmBatchOperation({
      action,
      targets,
      resetMode,
      activePlan,
      forceNodeGone: forceNodeGone && goneIds.size > 0,
      goneIds,
      shouldStop: () => stopRef.current,
      onProgress: (next) => setProgress(next),
    })

    const counts = summarizeBatchOutcomes(result.outcomes)
    const succeededIds = result.outcomes
      .filter((o) => o.status === 'succeeded')
      .map((o) => o.id)

    await invalidateAfterBatch(targets)
    onFinished(succeededIds, succeededIds.length === targets.length)

    const needsReport =
      counts.failed > 0 || counts.warned > 0 || counts.cancelled > 0
    if (!needsReport) {
      toast.success(`已${meta.doneVerb} ${counts.succeeded} 台槽位`)
      onOpenChange(false)
      return
    }

    if (counts.succeeded > 0) {
      toast.warning(
        `批量${meta.doneVerb}完成：成功 ${counts.succeeded}${counts.warned ? `（含 ${counts.warned} 条提醒）` : ''}，失败 ${counts.failed}${counts.cancelled ? `，未执行 ${counts.cancelled}` : ''}`
      )
    } else {
      toast.error(`批量${meta.doneVerb}失败：共 ${counts.failed} 台失败`)
    }
    setProgress(result)
    setPhase('summary')
  }

  const pct =
    progress && progress.total > 0
      ? Math.round((progress.completed / progress.total) * 100)
      : 0
  const counts = progress ? summarizeBatchOutcomes(progress.outcomes) : null

  return (
    <div
      className='contents'
      onKeyDownCapture={(event) => {
        // 外壳在提交时拦住 Tab，批量任务仍有一个可用的页脚操作。
        if (phase === 'running' && !stopRequested && event.key === 'Tab') {
          event.preventDefault()
          stopButton.current?.focus()
        }
      }}
    >
      <VmDialog
        open
        title={meta.title}
        returnFocusRef={returnFocusRef}
        initialFocusRef={proof}
        closeLabel={phase === 'confirm' ? '取消' : '关闭'}
        onOpenChange={(open) => {
          if (phase !== 'running') onOpenChange(open)
        }}
        description={
          phase === 'confirm'
            ? `本次将对 ${eligible.length} 台槽位执行「${meta.doneVerb}」${
                skipped.length
                  ? `（已自动跳过 ${skipped.length} 台不适用槽位）`
                  : ''
              }。`
            : phase === 'running'
              ? action === 'reset' || action === 'delete'
                ? '为避免并发冲击宿主，正在逐台串行处理。'
                : '正在批量执行，请稍候。'
              : '批量执行结束，请核对下方明细。'
        }
      >
        {phase === 'running' ? <PendingVmWrite action={meta.title} /> : null}
        {phase === 'confirm' && (invalid || changed) ? (
          <p role='alert' className='text-destructive'>
            所选槽位、接管目标或权限已变化，请关闭后重新确认。
          </p>
        ) : null}
        {phase === 'confirm' ? (
          <div className='space-y-3'>
            {action === 'reset' ? (
              <ChoiceTiles
                label='重建方式'
                value={resetMode}
                onChange={(mode) => {
                  setResetMode(mode)
                  setConfirmInput('')
                }}
                choices={VM_RESET_CHOICES}
              />
            ) : null}

            {action === 'delete' ? (
              <div className='space-y-2 text-xs'>
                {activePlan.kind === 'blocked' ? (
                  <p className='rounded-md border border-destructive/40 bg-destructive/10 p-2.5 text-destructive'>
                    已选中的{' '}
                    <span className='font-mono font-semibold'>
                      {activePlan.activeVm.id}
                    </span>{' '}
                    仍是全局活跃槽（active.json），且未选中的剩余普通槽里没有可调度、凭证有效的接管候选。请先取消勾选该槽、切换活跃槽，或一并清理剩余不可用槽位后再试。
                  </p>
                ) : activePlan.kind === 'switch' ? (
                  <p className='rounded-md border border-amber-500/40 bg-amber-500/10 p-2.5 text-foreground'>
                    已选中全局活跃槽{' '}
                    <span className='font-mono font-semibold'>
                      {activePlan.activeVm.id}
                    </span>
                    ：确认后将先自动把活跃切到{' '}
                    <span className='font-mono font-semibold'>
                      {activePlan.replacement.id}
                    </span>
                    ，再依次删除。
                  </p>
                ) : activePlan.kind === 'sole_active' ? (
                  <p className='rounded-md border border-amber-500/40 bg-amber-500/10 p-2.5 text-foreground'>
                    本次将删除全部普通槽位，全局活跃槽{' '}
                    <span className='font-mono font-semibold'>
                      {activePlan.activeVm.id}
                    </span>{' '}
                    会排在最后删除。
                  </p>
                ) : (
                  <p className='text-destructive'>
                    删除槽位不可恢复：容器、家目录、凭证与代理绑定将一并清除；Gemini
                    环境会释放已绑定的 CRAGGemini 授权名额。
                  </p>
                )}

                {firstGoneState ? (
                  <div className='rounded-md border p-2.5'>
                    <NodeGoneDeleteOption
                      gone={firstGoneState}
                      checked={forceNodeGone}
                      onCheckedChange={(checked) => {
                        setForceNodeGone(checked)
                        setConfirmInput('')
                      }}
                    />
                    <p className='mt-1 text-[11px] text-muted-foreground'>
                      仅对处于失联/缺失节点的 {goneIds.size}{' '}
                      台槽位生效，在线节点槽位仍按普通删除清理容器。
                    </p>
                  </div>
                ) : null}
              </div>
            ) : null}

            <div className='max-h-44 space-y-1 overflow-y-auto rounded-md border bg-muted/30 p-2'>
              {eligible.map((vm) => (
                <div
                  key={vm.id}
                  className='flex items-center justify-between gap-2 rounded px-1.5 py-1 text-xs'
                >
                  <span className='flex min-w-0 items-center gap-1.5'>
                    <SlotIdentity vm={vm} compact />
                    <span className='shrink-0 font-mono text-[11px] text-muted-foreground'>
                      · {vm.id}
                    </span>
                  </span>
                  <span className='flex shrink-0 items-center gap-1'>
                    {isActiveVmPointer(vm) ? (
                      <span className='rounded bg-amber-500/15 px-1.5 py-0.5 text-[10px] font-medium text-amber-700 dark:text-amber-300'>
                        活跃槽
                      </span>
                    ) : null}
                    {goneMap.has(vm.id) ? (
                      <span className='rounded bg-destructive/15 px-1.5 py-0.5 text-[10px] font-medium text-destructive'>
                        节点不可达
                      </span>
                    ) : null}
                  </span>
                </div>
              ))}
            </div>

            {skipped.length > 0 ? (
              <p className='text-xs text-muted-foreground'>
                已自动跳过 {skipped.length} 台：{skipped[0].reason}
                {skipped.length > 1 ? ' 等' : ''}。
              </p>
            ) : null}

            {phrase ? (
              <div className='space-y-1.5'>
                <Label
                  htmlFor={confirmInputId}
                  className='text-xs font-normal text-muted-foreground'
                >
                  请输入{' '}
                  <code className='rounded bg-muted px-1.5 py-0.5 font-mono font-semibold text-foreground'>
                    {phrase}
                  </code>{' '}
                  以确认：
                </Label>
                <Input
                  ref={proof}
                  id={confirmInputId}
                  autoComplete='off'
                  spellCheck={false}
                  placeholder={phrase}
                  aria-label='批量操作确认口令'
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
            <Progress value={pct} aria-label={`${meta.title}进度`} />
            <div
              role='status'
              className='flex items-center justify-between text-xs tabular-nums'
            >
              <span className='text-muted-foreground'>
                进度 {progress.completed} / {progress.total}
                {progress.currentId ? (
                  <>
                    {' '}
                    · 当前{' '}
                    <span className='font-mono text-foreground'>
                      {progress.currentId}
                    </span>
                  </>
                ) : null}
              </span>
              <span className='font-mono text-muted-foreground'>{pct}%</span>
            </div>
            {counts ? (
              <div className='flex gap-3 text-xs text-muted-foreground tabular-nums'>
                <span>成功 {counts.succeeded}</span>
                {counts.failed > 0 ? (
                  <span className='text-destructive'>失败 {counts.failed}</span>
                ) : null}
                {counts.cancelled > 0 ? (
                  <span>未执行 {counts.cancelled}</span>
                ) : null}
              </div>
            ) : null}
            {stopRequested ? (
              <p className='text-xs text-muted-foreground'>
                已请求停止，等待当前槽位执行完成后结束剩余项…
              </p>
            ) : null}
          </div>
        ) : null}

        {phase === 'summary' && progress && counts ? (
          <div ref={summary} tabIndex={-1} className='space-y-3'>
            <div
              role='status'
              className='flex flex-wrap gap-3 rounded-md border bg-muted/30 px-3 py-2 text-xs tabular-nums'
            >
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
                    <span className='shrink-0 font-mono font-medium'>
                      {item.name && item.name !== item.id
                        ? `${item.name} (${item.id})`
                        : item.id}
                    </span>
                    <span
                      className={
                        item.status === 'failed'
                          ? 'text-right text-destructive'
                          : item.status === 'cancelled'
                            ? 'text-right text-muted-foreground'
                            : 'text-right text-[color:var(--status-warn)]'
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
                失败或未执行的槽位仍保持勾选状态，可直接重试。
              </p>
            ) : null}
          </div>
        ) : null}

        <VmDialogActions pending={phase === 'running'}>
          {phase === 'confirm' ? (
            <Button
              type='button'
              variant={isDestructive ? 'destructive' : 'default'}
              disabled={!confirmReady}
              onClick={() => void startBatch()}
            >
              {action === 'delete' && activePlan.kind === 'switch'
                ? '切换活跃并删除'
                : action === 'reset'
                  ? resetMode === 'keep'
                    ? '保留原数据重建'
                    : '重建新特征'
                  : meta.confirmLabel}
            </Button>
          ) : phase === 'running' ? (
            <Button
              ref={stopButton}
              type='button'
              variant='outline'
              disabled={stopRequested}
              onClick={(event) => {
                event.currentTarget
                  .closest<HTMLElement>('[role="dialog"]')
                  ?.focus({ preventScroll: true })
                stopRef.current = true
                setStopRequested(true)
              }}
            >
              {stopRequested ? '正在停止…' : '停止剩余'}
            </Button>
          ) : null}
        </VmDialogActions>
      </VmDialog>
    </div>
  )
}
