import { useRef, useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import type { HealthFinding } from '@/types/panel-vm'
import { ShieldAlert } from 'lucide-react'
import { toast } from 'sonner'
import {
  formatRecoveryHint,
  formatRemainingShort,
  formatScopeLabel,
  isTrustedActionUrl,
  reasonCodeLabel,
  USER_ACTION_LABELS,
  verdictPrimaryView,
  vmScopePills,
} from '@/lib/health-verdict'
import { cn } from '@/lib/utils'
import { isRestrictedSchedule } from '@/lib/vm-status'
import { Button } from '@/components/ui/button'
import { StatusMark } from '@/components/status-mark'
import { GEMINI_INVENTORY_KEY } from '@/features/import/gemini-operations'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { vmQueryOptions, vmsListQueryOptions } from '@/features/vm/queries'
import type {
  HealthEvidenceDialogProps,
  HealthActions,
} from './health-status-badges'
import { VmConfirmDialog } from './vm-confirm-dialog'
import { VmDialogActions } from './vm-dialog-actions'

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

export default function HealthEvidencePanel({
  vm,
  onOpenChange,
  returnFocusRef,
  actions: { clearVmRestriction, ExternalLink, RefreshCw, pillToneClass },
  now,
  canRecover = false,
  canUnban = false,
  extraActions,
  extraEvidence,
}: HealthEvidenceDialogProps & { actions: HealthActions; now: number }) {
  const qc = useQueryClient()
  const [busy, setBusy] = useState<'recover' | 'unban' | null>(null)
  const [confirmStep, setConfirmStep] = useState<'recover' | 'unban' | null>(
    null
  )
  const [errorMsg, setErrorMsg] = useState<string | null>(null)

  const trigger = useRef<HTMLElement>(null)
  const submitting = useRef(false)
  const verdict = vm.health_verdict ?? null
  const primary = verdict?.credential ? verdictPrimaryView(verdict, now) : null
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
  const showUnban = canUnban && isBanCandidate

  const credAxisSummary = (() => {
    if (!verdict?.credential)
      return { key: 'unknown', text: '无裁决快照', cls: 'off' }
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
    if (!verdict?.capacity?.some((entry) => entry.kind === 'ok'))
      return { key: 'unknown', text: '未知', cls: 'off' }
    return { key: 'ok', text: '正常', cls: 'ok' }
  })()

  const pathAxisSummary = (() => {
    if (!verdict?.path) return { key: 'unknown', text: '未知', cls: 'off' }
    if (verdict.path.kind === 'ok') {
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
    if (submitting.current || !(clearBan ? showUnban : showRecover)) return
    submitting.current = true
    setBusy(clearBan ? 'unban' : 'recover')
    setErrorMsg(null)
    try {
      await clearVmRestriction(vm, clearBan ? { clearBan: true } : undefined)
      await Promise.all([
        qc.invalidateQueries({ queryKey: vmQueryOptions(vm.id).queryKey }),
        qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
        qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY }),
        qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
      ])
      toast.success(clearBan ? '已解除账号封禁标记' : '已清理可恢复限制')
      // 成功时两层一起关闭，确认框也要回到页面上最初的入口。
      trigger.current = returnFocusRef?.current ?? null
      setConfirmStep(null)
      onOpenChange(false)
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : '操作失败')
    } finally {
      submitting.current = false
      setBusy(null)
    }
  }

  const isUnban = confirmStep === 'unban'
  return (
    <>
      <div className='flex flex-wrap items-center gap-2'>
        <span className='rounded border px-1.5 py-0.5 font-mono text-[11px] font-normal text-muted-foreground'>
          mode: {vm.health_mode || '未知'}
        </span>
        {primary ? <StatusMark tone={primary.tone} variant='pill' /> : null}
        {verdict?.quarantined ? (
          <span className='rounded border border-red-500/40 bg-red-500/12 px-1.5 py-0.5 text-[11px] font-semibold text-red-700 dark:text-red-300'>
            已隔离
          </span>
        ) : null}
      </div>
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

        {verdict?.operator_pause && verdict.operator_pause.until_ms > now ? (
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
            <div className='text-xs font-semibold'>模型 / 配额组活动冷却</div>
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

        {extraEvidence}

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
                        <span>恢复: {formatRecoveryHint(f.recovery, now)}</span>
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

      <VmDialogActions pending={busy !== null}>
        {extraActions}
        {showRecover ? (
          <Button
            size='sm'
            variant='destructive-outline'
            disabled={busy !== null}
            loading={busy === 'recover'}
            onClick={(event) => {
              trigger.current = event.currentTarget
              setErrorMsg(null)
              setConfirmStep('recover')
            }}
          >
            <RefreshCw className='mr-1.5 size-3.5' aria-hidden />
            一键恢复
          </Button>
        ) : null}
        {showUnban ? (
          <Button
            size='sm'
            variant='destructive-outline'
            disabled={busy !== null}
            loading={busy === 'unban'}
            onClick={(event) => {
              trigger.current = event.currentTarget
              setErrorMsg(null)
              setConfirmStep('unban')
            }}
          >
            <ShieldAlert className='mr-1.5 size-3.5' aria-hidden />
            强制解封
          </Button>
        ) : null}
      </VmDialogActions>
      <VmConfirmDialog
        vm={vm}
        returnFocusRef={trigger}
        error={errorMsg}
        disabled={isUnban ? !showUnban : !showRecover}
        open={confirmStep !== null}
        onOpenChange={(next) => !next && setConfirmStep(null)}
        title={isUnban ? '强制解封账号' : '一键恢复调度'}
        desc={
          vm.gemini
            ? isUnban
              ? `清除 ${vm.id} 封禁并恢复调度。`
              : `清除 ${vm.id} 冷却与熔断并恢复调度。`
            : isUnban
              ? `清除账号封禁标记及冷却、熔断限制，恢复调度。${vm.restriction_reason === 'kernel_faulted' ? '将重启服务，中断在途对话。' : ''}`
              : `清除冷却与熔断并恢复调度。${vm.restriction_reason === 'kernel_faulted' ? '将重启服务，中断在途对话。' : ''}`
        }
        confirmText={isUnban ? '确认解封' : '确认恢复'}
        isLoading={busy !== null}
        handleConfirm={() => void runAction(isUnban)}
      />
    </>
  )
}
