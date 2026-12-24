import { useEffect, useState, type MouseEvent } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import type { HealthFinding, Vm } from '@/types/panel-vm'
import { Activity, ExternalLink, RefreshCw, ShieldAlert } from 'lucide-react'
import { toast } from 'sonner'
import {
  formatRecoveryHint,
  formatRemainingShort,
  formatScopeLabel,
  isTrustedActionUrl,
  reasonCodeLabel,
  USER_ACTION_LABELS,
  verdictPrimaryView,
  vmHasHealthEvidence,
  vmScopePills,
} from '@/lib/health-verdict'
import { cn } from '@/lib/utils'
import {
  accountStatus,
  codexWeeklyRestriction,
  isRestrictedSchedule,
} from '@/lib/vm-status'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { StatusMark } from '@/components/status-mark'
import {
  GEMINI_INVENTORY_KEY,
  trackVmWrite,
} from '@/features/import/gemini-operations'
import { dashboardQueryOptions } from '@/features/overview/queries'
import {
  clearVmRestriction,
  recoverCopy,
} from '@/features/vm/clear-restriction'
import { vmQueryOptions, vmsListQueryOptions } from '@/features/vm/queries'

type HealthScopePillsProps = {
  vm: Vm
  now?: number
  compact?: boolean
  canRecover?: boolean
  canUnban?: boolean
}

type HealthEvidenceDialogProps = {
  vm: Vm
  open: boolean
  onOpenChange: (open: boolean) => void
  canRecover?: boolean
  canUnban?: boolean
}

const PILL_CLS =
  'inline-flex min-h-6 min-w-6 shrink-0 cursor-pointer items-center justify-center gap-1 rounded-[4px] border px-1.5 py-px text-[10.5px] leading-[1.4] font-semibold transition-colors pointer-coarse:min-h-11 pointer-coarse:min-w-11'

function pillToneClass(tone: 'warn' | 'caution' | 'bad' | 'neutral'): string {
  switch (tone) {
    case 'warn':
      return 'border-amber-500/40 bg-amber-500/12 text-amber-700 hover:bg-amber-500/20 dark:text-amber-300'
    case 'caution':
      return 'border-orange-500/40 bg-orange-500/12 text-orange-700 hover:bg-orange-500/20 dark:text-orange-300'
    case 'bad':
      return 'border-red-500/40 bg-red-500/12 text-red-700 hover:bg-red-500/20 dark:text-red-300'
    case 'neutral':
      return 'border-border bg-muted/60 text-muted-foreground hover:bg-muted'
  }
}

function findingSeverityTone(f: HealthFinding): {
  label: string
  cls: string
} {
  if (f.severity === 'terminal') return { label: '终态', cls: 'bad' }
  if (f.severity === 'action_required') return { label: '需操作', cls: 'bad' }
  return { label: '暂态', cls: 'caution' }
}

function formatSinceTime(sinceMs: number): string {
  if (!Number.isFinite(sinceMs) || sinceMs <= 0) return '—'
  try {
    return new Date(sinceMs).toLocaleString('zh-CN', {
      hour12: false,
      month: '2-digit',
      day: '2-digit',
      hour: '2-digit',
      minute: '2-digit',
      second: '2-digit',
    })
  } catch {
    return String(sinceMs)
  }
}

export function HealthScopePills({
  vm,
  now: nowProp,
  compact = false,
  canRecover = false,
  canUnban = false,
}: HealthScopePillsProps) {
  const fallbackNow = useNow(30_000, nowProp === undefined)
  const now = nowProp ?? fallbackNow
  const [open, setOpen] = useState(false)
  const pills = vmScopePills(vm, now)
  const hasEvidence = vmHasHealthEvidence(vm, now)

  if (!pills.length && !hasEvidence) return null

  const maxInline = compact ? 2 : pills.length
  const visible = pills.slice(0, maxInline)
  const overflowCount = pills.length - visible.length
  const strikeFinding = vm.health_verdict?.findings?.find((f) => f.strikes)
  const credKind = vm.health_verdict?.credential?.kind
  const isBadCred =
    credKind === 'banned' ||
    credKind === 'revoked' ||
    credKind === 'suspected_ban' ||
    credKind === 'needs_user_action'

  const triggerLabel = strikeFinding?.strikes
    ? `复核 ${strikeFinding.strikes.count}/${strikeFinding.strikes.threshold}`
    : isBadCred || vm.health_verdict?.quarantined || visible.length === 0
      ? '诊断'
      : null
  const openDialog = (e: MouseEvent<HTMLButtonElement>) => {
    e.stopPropagation()
    setOpen(true)
  }

  return (
    <>
      {visible.map((pill) => (
        <button
          key={pill.id}
          type='button'
          data-row-stop=''
          data-health-scope-pill={pill.id}
          onClick={openDialog}
          title={`${pill.detail} · 点击查看三轴健康证据`}
          className={cn(PILL_CLS, pillToneClass(pill.tone))}
        >
          <span>{pill.label}</span>
        </button>
      ))}
      {overflowCount > 0 ? (
        <button
          type='button'
          data-row-stop=''
          onClick={openDialog}
          title={`另有 ${overflowCount} 项作用域冷却 · 点击查看详情`}
          className={cn(PILL_CLS, pillToneClass('neutral'))}
        >
          +{overflowCount}
        </button>
      ) : null}
      {hasEvidence && (!compact || triggerLabel != null) ? (
        <button
          type='button'
          data-row-stop=''
          data-health-evidence-trigger=''
          onClick={openDialog}
          title='查看三轴健康裁决与上游证据'
          className={cn(PILL_CLS, pillToneClass(isBadCred ? 'bad' : 'neutral'))}
        >
          {isBadCred ? (
            <ShieldAlert className='size-2.5 shrink-0' aria-hidden />
          ) : (
            <Activity className='size-2.5 shrink-0' aria-hidden />
          )}
          <span>{triggerLabel || '诊断'}</span>
        </button>
      ) : null}
      {open ? (
        <HealthEvidenceDialog
          vm={vm}
          open={open}
          onOpenChange={setOpen}
          canRecover={canRecover}
          canUnban={canUnban}
        />
      ) : null}
    </>
  )
}

export function HealthEvidenceDialog({
  vm,
  open,
  onOpenChange,
  canRecover = false,
  canUnban = false,
}: HealthEvidenceDialogProps) {
  const now = useNow()
  const qc = useQueryClient()
  const [busy, setBusy] = useState<'recover' | 'unban' | null>(null)
  const [confirmStep, setConfirmStep] = useState<'recover' | 'unban' | null>(
    null
  )
  const [errorMsg, setErrorMsg] = useState<string | null>(null)

  useEffect(() => {
    if (!open) {
      setConfirmStep(null)
      setErrorMsg(null)
    }
  }, [open])

  const verdict = vm.health_verdict ?? null
  const weekly = codexWeeklyRestriction(vm)
  const primary =
    vm.gemini || weekly
      ? { tone: accountStatus(vm) }
      : verdict
        ? verdictPrimaryView(verdict, now)
        : null
  const pills = vmScopePills(vm, now)
  const findings = verdict?.findings ?? []

  const credKind = verdict?.credential?.kind
  const isRevoked = credKind === 'revoked'
  const isBanCandidate =
    credKind === 'banned' ||
    credKind === 'suspected_ban' ||
    Boolean(
      vm.unavailable_reasons?.includes('permanent_ban') ||
      vm.unavailable_reasons?.includes('ban_suspected')
    )
  const hasRecoverableIssue =
    !isRevoked &&
    credKind !== 'banned' &&
    (findings.length > 0 ||
      pills.length > 0 ||
      verdict?.path?.kind === 'fault' ||
      (verdict?.operator_pause?.until_ms ?? 0) > now ||
      isRestrictedSchedule(vm))

  const showRecover = canRecover && hasRecoverableIssue
  const degradedCopy =
    !vm.gemini && vm.openai_degradation?.restricted === true
      ? recoverCopy(vm)
      : null
  const showUnban = !vm.gemini && canUnban && isBanCandidate

  const credAxisSummary = (() => {
    if (!verdict) return { key: 'unknown', text: '无裁决快照', cls: 'off' }
    const c = verdict.credential
    if (c.kind === 'valid') return { key: 'ok', text: '有效', cls: 'ok' }
    if (c.kind === 'unknown') return { key: 'none', text: '未知', cls: 'off' }
    if (c.kind === 'banned') return { key: 'bad', text: '账号封禁', cls: 'bad' }
    if (c.kind === 'revoked')
      return { key: 'revoke', text: '已吊销', cls: 'bad' }
    if (c.kind === 'needs_user_action') {
      return {
        key: 'bad',
        text: USER_ACTION_LABELS[c.action] || String(c.action),
        cls: 'bad',
      }
    }
    if (c.kind === 'suspected_ban') {
      const rem = formatRemainingShort(c.until_ms, now)
      return {
        key: 'bad',
        text: rem ? `疑似封禁 · ${rem}` : '疑似封禁',
        cls: 'bad',
      }
    }
    return { key: 'unknown', text: '未知', cls: 'off' }
  })()

  const capAxisSummary = (() => {
    if (weekly) return weekly
    if (pills.length > 0) {
      return {
        key: 'warn',
        text: `${pills.length} 项限额/冷却`,
        cls: pills.some((p) => p.tone === 'warn') ? 'warn' : 'caution',
      }
    }
    const activeAcct = (verdict?.capacity || []).find(
      (c) => c.kind !== 'ok' && c.until_ms > now
    )
    if (activeAcct && activeAcct.kind !== 'ok') {
      const rem = formatRemainingShort(activeAcct.until_ms, now)
      return {
        key: 'warn',
        text: rem ? `全账号受限 · ${rem}` : '全账号受限',
        cls: activeAcct.kind === 'quota_exhausted' ? 'warn' : 'caution',
      }
    }
    return { key: 'ok', text: '正常', cls: 'ok' }
  })()

  const pathAxisSummary = (() => {
    if (!verdict || verdict.path?.kind !== 'fault') {
      return { key: 'ok', text: '正常', cls: 'ok' }
    }
    return {
      key: 'fault',
      text: reasonCodeLabel(verdict.path.fault),
      cls:
        verdict.path.fault === 'proxy_egress' ||
        verdict.path.fault === 'host_admission'
          ? 'bad'
          : 'caution',
    }
  })()

  async function runAction(clearBan: boolean) {
    setBusy(clearBan ? 'unban' : 'recover')
    setErrorMsg(null)
    try {
      await trackVmWrite(qc, () =>
        clearVmRestriction(vm, clearBan ? { clearBan: true } : undefined)
      )
      await Promise.all([
        qc.invalidateQueries({ queryKey: vmQueryOptions(vm.id).queryKey }),
        qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
        qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY }),
        qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
      ])
      toast.success(
        vm.gemini
          ? '模型复测完成'
          : clearBan
            ? '已解除账号封禁标记'
            : (degradedCopy?.done ?? '已清理可恢复限制')
      )
      setConfirmStep(null)
      onOpenChange(false)
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : '操作失败')
    } finally {
      setBusy(null)
    }
  }

  const stopIfBusy = (e: Event) => {
    if (busy) e.preventDefault()
  }
  const isUnban = confirmStep === 'unban'
  const errBanner = errorMsg ? (
    <p
      role='alert'
      className='rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-xs text-destructive'
    >
      {errorMsg}
    </p>
  ) : null

  return (
    <>
      <Dialog open={open} onOpenChange={(next) => !busy && onOpenChange(next)}>
        <DialogContent
          className='max-h-[85vh] overflow-y-auto sm:max-w-2xl'
          onClick={(e) => e.stopPropagation()}
          onEscapeKeyDown={stopIfBusy}
          onPointerDownOutside={stopIfBusy}
        >
          <DialogHeader>
            <DialogTitle className='flex flex-wrap items-center gap-2'>
              <span>{String(vm.name || vm.id)}</span>
              <span className='rounded border px-1.5 py-0.5 font-mono text-[11px] font-normal text-muted-foreground'>
                mode: {vm.health_mode || 'off'}
              </span>
              {primary ? (
                <StatusMark tone={primary.tone} variant='pill' />
              ) : null}
              {verdict?.quarantined ? (
                <span className='rounded border border-red-500/40 bg-red-500/12 px-1.5 py-0.5 text-[11px] font-semibold text-red-700 dark:text-red-300'>
                  已隔离
                </span>
              ) : null}
            </DialogTitle>
            <DialogDescription>
              Credential Health 三轴实时状态、作用域冷却与结构化上游诊断依据
            </DialogDescription>
          </DialogHeader>

          <div className='space-y-4'>
            <div className='grid grid-cols-1 gap-2 sm:grid-cols-3'>
              <div className='rounded-md border p-2.5'>
                <div className='text-[11px] text-muted-foreground'>凭据轴</div>
                <div className='mt-1'>
                  <StatusMark tone={credAxisSummary} variant='pill' />
                </div>
              </div>
              <div className='rounded-md border p-2.5'>
                <div className='text-[11px] text-muted-foreground'>容量轴</div>
                <div className='mt-1'>
                  <StatusMark tone={capAxisSummary} variant='pill' />
                </div>
              </div>
              <div className='rounded-md border p-2.5'>
                <div className='text-[11px] text-muted-foreground'>路径轴</div>
                <div className='mt-1'>
                  <StatusMark tone={pathAxisSummary} variant='pill' />
                </div>
              </div>
            </div>

            {verdict?.operator_pause &&
            verdict.operator_pause.until_ms > now ? (
              <div className='rounded-md border border-border bg-muted/40 px-3 py-2 text-xs'>
                管理员临时暂停生效中，剩余{' '}
                <span className='font-mono font-semibold'>
                  {formatRemainingShort(verdict.operator_pause.until_ms, now) ||
                    '不足 1 分钟'}
                </span>
              </div>
            ) : null}

            {pills.length > 0 ? (
              <div className='space-y-1.5'>
                <div className='text-xs font-semibold'>
                  模型 / 配额组活动冷却
                </div>
                <div className='flex flex-wrap gap-1.5'>
                  {pills.map((pill) => (
                    <span
                      key={pill.id}
                      className={cn(
                        'inline-flex items-center rounded border px-2 py-0.5 text-xs font-medium',
                        pillToneClass(pill.tone)
                      )}
                      title={pill.detail}
                    >
                      {pill.detail}
                    </span>
                  ))}
                </div>
              </div>
            ) : null}

            <div className='space-y-2'>
              <div className='text-xs font-semibold'>
                结构化诊断事件（{findings.length}）
              </div>
              {findings.length === 0 ? (
                <div className='rounded-md border border-dashed px-3 py-4 text-center text-xs text-muted-foreground'>
                  {verdict
                    ? '当前无活跃健康故障记录'
                    : '当前运行态未启用或尚未收到 Rust health_verdict 快照'}
                </div>
              ) : (
                <div className='space-y-2'>
                  {findings.map((f, idx) => {
                    const sev = findingSeverityTone(f)
                    const trustedUrl = isTrustedActionUrl(f.action_url)
                      ? f.action_url
                      : null
                    return (
                      <div
                        key={`${f.axis}:${f.code}:${idx}`}
                        className='space-y-1.5 rounded-md border p-3 text-xs'
                      >
                        <div className='flex flex-wrap items-center gap-1.5'>
                          <StatusMark
                            tone={{
                              key: f.severity,
                              text: sev.label,
                              cls: sev.cls,
                            }}
                            variant='pill'
                          />
                          <span className='font-semibold'>
                            {reasonCodeLabel(f.code)}
                          </span>
                          <span className='rounded bg-muted px-1.5 py-0.5 font-mono text-[11px] text-muted-foreground'>
                            {f.code}
                          </span>
                          {typeof f.http_status === 'number' ? (
                            <span className='rounded border px-1.5 py-0.5 font-mono text-[11px]'>
                              HTTP {f.http_status}
                            </span>
                          ) : null}
                          <span className='rounded border px-1.5 py-0.5 text-[11px] text-muted-foreground'>
                            范围: {formatScopeLabel(f.scope)}
                          </span>
                          {f.strikes ? (
                            <span className='rounded border border-red-500/40 bg-red-500/10 px-1.5 py-0.5 font-mono text-[11px] font-semibold text-red-700 dark:text-red-300'>
                              计数 {f.strikes.count}/{f.strikes.threshold}
                            </span>
                          ) : null}
                        </div>
                        {f.message ? (
                          <p className='text-xs break-all text-muted-foreground'>
                            {f.message}
                          </p>
                        ) : null}
                        <div className='flex flex-wrap items-center justify-between gap-2 text-[11px] text-muted-foreground'>
                          <div className='flex flex-wrap items-center gap-3'>
                            <span>时间: {formatSinceTime(f.since)}</span>
                            <span>
                              恢复: {formatRecoveryHint(f.recovery, now)}
                            </span>
                            {f.evidence && f.evidence.length > 0 ? (
                              <span className='font-mono'>
                                来源:{' '}
                                {f.evidence
                                  .map((e) => `${e.source}:${e.code}`)
                                  .join(', ')}
                              </span>
                            ) : null}
                          </div>
                          {trustedUrl ? (
                            <a
                              href={trustedUrl}
                              target='_blank'
                              rel='noopener noreferrer'
                              className='inline-flex items-center gap-1 font-medium text-primary underline underline-offset-2 hover:opacity-80'
                            >
                              前往验证 / 申诉
                              <ExternalLink
                                className='size-3 shrink-0'
                                aria-hidden
                              />
                            </a>
                          ) : null}
                        </div>
                      </div>
                    )
                  })}
                </div>
              )}
            </div>
          </div>

          {errBanner}

          {showRecover || showUnban ? (
            <div className='mt-2 flex flex-wrap items-center justify-end gap-2 border-t pt-3'>
              {showRecover ? (
                <Button
                  size='sm'
                  variant='destructive-outline'
                  disabled={busy !== null}
                  loading={busy === 'recover'}
                  onClick={() => setConfirmStep('recover')}
                >
                  <RefreshCw className='mr-1.5 size-3.5' aria-hidden />
                  {vm.gemini ? '立即复测' : '一键恢复'}
                </Button>
              ) : null}
              {showUnban ? (
                <Button
                  size='sm'
                  variant='destructive-outline'
                  disabled={busy !== null}
                  loading={busy === 'unban'}
                  onClick={() => setConfirmStep('unban')}
                >
                  <ShieldAlert className='mr-1.5 size-3.5' aria-hidden />
                  强制解封
                </Button>
              ) : null}
            </div>
          ) : null}
        </DialogContent>
      </Dialog>
      <ConfirmDialog
        open={confirmStep !== null}
        onOpenChange={(next) => !next && setConfirmStep(null)}
        title={
          vm.gemini
            ? '立即复测模型'
            : isUnban
              ? '强制解封账号？'
              : (degradedCopy?.title ?? '一键恢复调度？')
        }
        desc={
          vm.gemini
            ? `使用 ${vm.id} 测试模型，通过后恢复调度。`
            : isUnban
              ? `清除 ${vm.id} 封禁并恢复调度。`
              : (degradedCopy?.desc ?? `清除 ${vm.id} 冷却与熔断并恢复调度。`)
        }
        confirmText={
          vm.gemini
            ? '立即复测'
            : isUnban
              ? '确认解封'
              : (degradedCopy?.confirmText ?? '确认恢复')
        }
        destructive
        isLoading={busy !== null}
        handleConfirm={() => void runAction(isUnban)}
      >
        {errBanner}
      </ConfirmDialog>
    </>
  )
}
