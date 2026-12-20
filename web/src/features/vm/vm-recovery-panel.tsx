import { useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { Check, CircleAlert, Loader2, Minus, X } from 'lucide-react'
import { toast } from 'sonner'
import { api, isApiError } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { vmQueryOptions, vmsListQueryOptions } from '@/features/vm/queries'
import { vmDiagnoseQueryOptions } from '@/features/vm/use-vm-recovery'
import {
  type firstFailingCheck,
  type firstRecoverFailure,
  type CheckStatus,
  type Diagnosis,
  type DiagnosisCheck,
  type RecoverReport,
  type RecoverStep,
} from '@/features/vm/vm-recovery-types'
import { VmConfirmDialog } from './vm-confirm-dialog'
import { VmDialogActions } from './vm-dialog-actions'

const CHECK_TONE: Record<CheckStatus, { icon: typeof Check; color: string }> = {
  ok: { icon: Check, color: 'var(--status-ok)' },
  warn: { icon: CircleAlert, color: 'var(--status-warn)' },
  error: { icon: X, color: 'var(--status-bad)' },
  skip: { icon: Minus, color: 'var(--status-none)' },
}

function toastApiError(error: Error) {
  const code = isApiError(error) ? error.code : ''
  toast.error(code ? `${error.message} [${code}]` : error.message)
}

function CheckRow({ check }: { check: DiagnosisCheck }) {
  const tone = CHECK_TONE[check.status] ?? CHECK_TONE.skip
  const Icon = tone.icon
  return (
    <li className='flex min-w-0 items-start gap-2 text-sm'>
      <Icon
        className='mt-0.5 size-3.5 shrink-0'
        style={{ color: tone.color }}
        aria-hidden='true'
      />
      <div className='min-w-0 flex-1'>
        <div className='flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-0.5'>
          <span className='font-medium'>{check.label}</span>
          {check.code ? (
            <span className='font-mono text-xs text-muted-foreground'>
              {check.code}
            </span>
          ) : null}
        </div>
        <p className='text-xs break-words text-muted-foreground'>
          {check.message}
        </p>
      </div>
    </li>
  )
}

function DiagnosisList({ diagnosis }: { diagnosis: Diagnosis }) {
  return (
    <ul className='space-y-2'>
      {diagnosis.checks.map((check) => (
        <CheckRow key={check.id} check={check} />
      ))}
    </ul>
  )
}

function StepRow({ step }: { step: RecoverStep }) {
  const Icon = step.ok ? Check : X
  const color = step.ok ? 'var(--status-ok)' : 'var(--status-bad)'
  return (
    <li className='flex min-w-0 items-start gap-2 text-sm'>
      <Icon
        className='mt-0.5 size-3.5 shrink-0'
        style={{ color }}
        aria-hidden='true'
      />
      <div className='min-w-0 flex-1'>
        <div className='flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-0.5'>
          <span className='font-medium'>{step.label}</span>
          {step.code ? (
            <span className='font-mono text-xs text-muted-foreground'>
              {step.code}
            </span>
          ) : null}
          <span className='ms-auto shrink-0 text-xs text-muted-foreground tabular-nums'>
            {step.ms == null ? '耗时未提供' : `${step.ms}ms`}
          </span>
        </div>
        <p className='text-xs break-words text-muted-foreground'>
          {step.message}
        </p>
      </div>
    </li>
  )
}

type RecoveryProps = {
  vm: Vm
  firstFailingCheck: typeof firstFailingCheck
  firstRecoverFailure: typeof firstRecoverFailure
}
export default function VmRecoveryPanel({
  vm,
  firstFailingCheck,
  firstRecoverFailure,
}: RecoveryProps) {
  const qc = useQueryClient()
  const vmId = vm.id
  const [report, setReport] = useState<RecoverReport | null>(null)
  const [confirm, setConfirm] = useState(false)
  const trigger = useRef<HTMLButtonElement>(null)
  const diagnose = useQuery(vmDiagnoseQueryOptions(vmId))
  const mutationKey = ['panel', 'vm', vmId, 'recover'] as const
  const recover = useMutation({
    mutationKey,
    mutationFn: (id: string) =>
      api<RecoverReport>(`/api/panel/vms/${encodeURIComponent(id)}/recover`, {
        method: 'POST',
        body: JSON.stringify({}),
      }),
    onSuccess: async (data) => {
      if (data.vm_id !== vmId) throw new Error('恢复结果与当前槽位不匹配')
      qc.setQueryData(
        vmDiagnoseQueryOptions(data.vm_id).queryKey,
        data.diagnosis
      )
      await Promise.all([
        qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
        qc.invalidateQueries({
          queryKey: vmQueryOptions(data.vm_id).queryKey,
        }),
        qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
      ])
      setReport(data)
      setConfirm(false)
      if (data.ok) {
        toast.success(
          data.duration_ms == null
            ? '服务已恢复'
            : `服务已恢复 · ${data.duration_ms}ms`
        )
        return
      }
      const fail = firstRecoverFailure(data)
      toast.error(
        fail.code
          ? `恢复失败：[${fail.code}] ${fail.message}`
          : `恢复失败：${fail.message}`
      )
    },
    onError: (error: Error) => toastApiError(error),
  })

  const diagnosis =
    report?.diagnosis ?? (diagnose.isError ? undefined : diagnose.data)
  const failing = diagnosis ? firstFailingCheck(diagnosis) : null
  const summary = !diagnosis
    ? null
    : diagnosis.ok
      ? '正常'
      : (failing?.label ?? '异常')
  const summaryColor = !diagnosis
    ? undefined
    : diagnosis.ok
      ? 'var(--status-ok)'
      : failing?.status === 'warn'
        ? 'var(--status-warn)'
        : 'var(--status-bad)'
  const pending = recover.isPending
  const busy = pending || diagnose.isFetching

  return (
    <>
      <p>检查槽位链路，必要时关机再开机拉起服务。</p>
      <div className='space-y-3'>
        {diagnosis?.checked_at && (
          <p className='text-xs text-muted-foreground'>
            最近检查 · {diagnosis.checked_at}
          </p>
        )}
        {summary ? (
          <p className='text-sm'>
            检查结果：
            <span className='font-medium' style={{ color: summaryColor }}>
              {summary}
            </span>
          </p>
        ) : diagnose.isLoading ? (
          <p className='flex items-center gap-1.5 text-sm text-muted-foreground'>
            <Loader2 className='size-3.5 animate-spin' />
            正在检查槽位服务…
          </p>
        ) : null}
        {diagnose.isError ? (
          <p role='alert' className='text-sm text-destructive'>
            {(diagnose.error as Error).message}
          </p>
        ) : null}
        {diagnosis ? <DiagnosisList diagnosis={diagnosis} /> : null}
        {report ? (
          <div className='space-y-2'>
            <p className='text-xs font-medium text-muted-foreground'>
              执行步骤
              <span className='ms-2 font-normal tabular-nums'>
                {report.duration_ms == null
                  ? '耗时未提供'
                  : `${report.duration_ms}ms`}
              </span>
            </p>
            {!report.ok && (
              <p role='alert' className='text-destructive'>
                {firstRecoverFailure(report).message}
              </p>
            )}
            <ul className='space-y-2'>
              {report.steps.map((step) => (
                <StepRow key={step.id} step={step} />
              ))}
            </ul>
          </div>
        ) : null}
        {pending ? (
          <p className='flex items-center gap-1.5 text-sm text-muted-foreground'>
            <Loader2 className='size-3.5 animate-spin' />
            正在关机并重新拉起服务，大约需要 30–60 秒…
          </p>
        ) : null}
        <p className='text-xs text-[color:var(--status-warn)]'>
          恢复服务会中断该槽位正在进行的对话。
        </p>
      </div>
      <VmDialogActions pending={pending}>
        <Button
          variant='outline'
          disabled={!vmId || busy}
          onClick={() => {
            setReport(null)
            void diagnose.refetch()
          }}
        >
          重新检查
        </Button>
        <Button
          ref={trigger}
          variant='destructive-outline'
          disabled={busy}
          onClick={() => {
            recover.reset()
            setConfirm(true)
          }}
        >
          恢复服务
        </Button>
      </VmDialogActions>
      <VmConfirmDialog
        vm={vm}
        open={confirm}
        onOpenChange={setConfirm}
        title='关机并重新启动服务'
        desc='正在进行的对话将中断。关机再开机大约需要 30–60 秒。'
        confirmText='关机并恢复服务'
        isLoading={pending}
        returnFocusRef={trigger}
        error={recover.error}
        handleConfirm={() => {
          if (!qc.isMutating({ mutationKey })) recover.mutate(vmId)
        }}
      />
    </>
  )
}
