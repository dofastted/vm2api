import { useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { UsageAccountRow } from '@/types/panel-usage'
import type { Vm } from '@/types/panel-vm'
import { ExternalLink, KeyRound } from 'lucide-react'
import {
  expiresAtToMs,
  fmtResetClock,
  resetCountdown,
} from '@/lib/fable-status'
import { fmtNum, fmtUsd } from '@/lib/format'
import {
  geminiAccountStatus,
  geminiEligibilityNotice,
  geminiGoogleAccountBadge,
  geminiInferenceErrorAction,
  geminiInferenceErrorLabel,
  geminiQuotaLabel,
  isGeminiQuotaUnprobeable,
} from '@/lib/gemini-account-status'
import { geminiPlanLabel } from '@/lib/gemini-plan'
import { cn } from '@/lib/utils'
import {
  fmtHealthPct,
  HEALTH_FG,
  healthSummary,
  SLOT_BG,
  SLOT_LABEL,
} from '@/lib/vm-health'
import {
  isCodexVm,
  platformLabel,
  slotCodeOf,
  slotRawEmail,
} from '@/lib/vm-kind'
import { claudeTier, credentialStatus, poolStatus } from '@/lib/vm-status'
import {
  usageAccountForVm,
  vmCacheHitPct,
  vmCostLedger,
  vmTodayStats,
  vmTotalRequests,
  vmWeekOutcome,
} from '@/lib/vm-usage'
import { Button } from '@/components/ui/button'
import { StatusMark } from '@/components/status-mark'
import { meQueryOptions } from '@/features/auth/queries'
import { ProxyChip } from '@/features/proxies/proxy-chip'
import { AutoStopBadge } from './auto-stop-badge'
import { CredentialLifecycleStrip } from './credential-lifecycle-panel'
import { GeminiProjectChip, GeminiRowDetailQuota } from './gemini-account-quota'
import { OpenAiDegradationBadge } from './openai-degradation-badge'
import { SchedulableSwitch, vmSchedulableProps } from './schedulable-switch'
import { SubscriptionExpiryBadge } from './subscription-expiry-badge'
import { riskFg } from './usage-meter'
import {
  ClaudeQuotaObservations,
  VmQuotaActions,
  WindowBar,
} from './usage-windows'
import { batchActionPermissions } from './vm-action-permissions'
import { isReadOnlyActions, useOptionalVmActions } from './vm-actions-context'
import { VmRentedMark } from './vm-owner-line'
import { useVmPerms } from './vm-perms'
import { vmHealthQueryOptions, type VmHealthRange } from './vm-stats-model'
import { listOccupancy } from './vm-table'
import { codexWindowMode, summaryWindows, vmWindows } from './vm-windows'
import { windowTiming } from './window-timing'

const CARD = 'min-w-0 rounded-lg border bg-card p-3'
const CARD_HEAD =
  'mb-2.5 flex items-baseline justify-between gap-2 text-xs font-semibold'
const CARD_NOTE = 'text-[11px] font-normal text-muted-foreground'
const KV_LABEL = 'text-[11px] text-muted-foreground'
const KV_VALUE = 'mt-0.5 block font-mono text-sm font-bold tabular-nums'

function fmtDur(ms: number | null): string {
  if (ms == null || !Number.isFinite(ms)) return '—'
  const min = Math.max(0, Math.round(ms / 60_000))
  if (min < 60) return `${min}m`
  const h = Math.floor(min / 60)
  if (h < 24) return min % 60 ? `${h}h${min % 60}m` : `${h}h`
  const d = Math.floor(h / 24)
  return h % 24 ? `${d}d${h % 24}h` : `${d}d`
}

function fmtClock(ms: number | null): string {
  return ms ? (fmtResetClock(new Date(ms).toISOString()) ?? '—') : '—'
}

function healthAxisMarks(range: VmHealthRange) {
  return range === '7d'
    ? [
        { label: '7 天前', at: 0 },
        { label: '5d', at: 2 / 7 },
        { label: '3d', at: 4 / 7 },
        { label: '1d', at: 6 / 7 },
        { label: '现在', at: 1 },
      ]
    : [
        { label: '24h 前', at: 0 },
        { label: '18h', at: 0.25 },
        { label: '12h', at: 0.5 },
        { label: '6h', at: 0.75 },
        { label: '现在', at: 1 },
      ]
}

export function HealthAxis({ range }: { range: VmHealthRange }) {
  return (
    <div className='relative mt-1 h-4 text-[10.5px] text-[color:var(--text-tertiary)]'>
      {healthAxisMarks(range).map((mark) => (
        <span
          key={mark.label}
          className='absolute whitespace-nowrap'
          style={{
            left: `${mark.at * 100}%`,
            transform:
              mark.at === 0
                ? undefined
                : mark.at === 1
                  ? 'translateX(-100%)'
                  : 'translateX(-50%)',
          }}
        >
          {mark.label}
        </span>
      ))}
    </div>
  )
}

function HealthCard({ vm }: { vm: Vm }) {
  const [range, setRange] = useState<VmHealthRange>('24h')
  const q = useQuery(vmHealthQueryOptions(vm.id, range, Boolean(vm.gemini)))
  const displayRange = q.data?.range ?? range
  const slots = displayRange === '7d' ? 84 : 48
  const slotMin = q.data?.slot_min ?? (displayRange === '7d' ? 120 : 30)
  const s = healthSummary(q.data?.buckets ?? null, slots)
  const startMs = q.data ? Date.parse(q.data.start) : null
  return (
    <section className={CARD} aria-label='请求健康'>
      <div className={CARD_HEAD}>
        <span>请求健康</span>
        <span className='flex items-center gap-2'>
          <span className={CARD_NOTE}>按错误率着色 · 无请求不计</span>
          <span
            role='group'
            aria-label='健康时间范围'
            className='inline-flex overflow-hidden rounded-md border'
          >
            {(['24h', '7d'] as const).map((r) => (
              <button
                key={r}
                type='button'
                aria-pressed={range === r}
                onClick={() => setRange(r)}
                className={cn(
                  'px-2 py-0.5 text-[11px] font-medium transition-colors',
                  range === r
                    ? 'bg-foreground text-background'
                    : 'text-muted-foreground hover:bg-muted'
                )}
              >
                {r === '24h' ? '24h' : '近 7 天'}
              </button>
            ))}
          </span>
        </span>
      </div>
      {q.isPending ? (
        <div className='h-7 animate-pulse rounded bg-muted' />
      ) : q.isError ? (
        <div className='text-xs text-[color:var(--status-bad)]'>
          加载失败：{(q.error as Error).message}
        </div>
      ) : (
        <>
          <div className='flex h-7 gap-px' aria-label='请求健康时间线'>
            {s.slots.map((state, i) => (
              <span
                key={i}
                className='flex-1 rounded-[2px]'
                style={{ backgroundColor: SLOT_BG[state] }}
                title={`${startMs ? fmtClock(startMs + i * slotMin * 60_000) : ''} · ${SLOT_LABEL[state]}`}
              />
            ))}
          </div>
          <HealthAxis range={displayRange} />
          <div className='mt-3 grid grid-cols-2 gap-2 sm:grid-cols-4'>
            <div>
              <span className={KV_LABEL}>成功率</span>
              <b className={cn(KV_VALUE, HEALTH_FG[s.tone])}>
                {fmtHealthPct(s.pct)}
              </b>
            </div>
            <div>
              <span className={KV_LABEL}>请求</span>
              <b className={KV_VALUE}>{fmtNum(s.req)}</b>
            </div>
            <div>
              <span className={KV_LABEL}>失败</span>
              <b
                className={cn(
                  KV_VALUE,
                  s.err > 0 && 'text-[color:var(--status-bad)]'
                )}
              >
                {fmtNum(s.err)}
              </b>
            </div>
            <div>
              <span className={KV_LABEL}>有请求的时间段</span>
              <b className={KV_VALUE}>
                {fmtNum(s.active)} 段 · 每段{' '}
                {slotMin >= 60 ? `${slotMin / 60} 小时` : `${slotMin} 分钟`}
              </b>
            </div>
          </div>
          <div className='mt-3 border-t pt-2'>
            <div className={cn(KV_LABEL, 'mb-1 font-medium')}>主要错误</div>
            {q.data?.top_errors?.length ? (
              q.data.top_errors.map((e) => (
                <div
                  key={e.code}
                  className='grid grid-cols-[1fr_auto_auto] gap-3 py-0.5 text-[11.5px]'
                >
                  <span className='truncate font-mono'>
                    {e.status && String(e.status) !== e.code
                      ? `${e.status} `
                      : ''}
                    {e.code}
                  </span>
                  <span className='font-mono text-[color:var(--status-bad)] tabular-nums'>
                    × {fmtNum(e.count)}
                  </span>
                  <span className='font-mono text-muted-foreground tabular-nums'>
                    {fmtResetClock(e.last_at) ?? ''}
                  </span>
                </div>
              ))
            ) : (
              <div className='text-[11.5px] text-[color:var(--text-tertiary)]'>
                {s.req ? '该时段无失败请求' : '该时段无请求'}
              </div>
            )}
          </div>
        </>
      )}
    </section>
  )
}

function WindowsCard({ vm, now }: { vm: Vm; now: number }) {
  const hasToken = Boolean(vm.has_token)
  const windows = vmWindows(vm, now)
  const geminiUnprobeable =
    vm.gemini?.auth_method === 'oauth' && isGeminiQuotaUnprobeable(vm.gemini)
  const geminiGroups =
    vm.gemini?.auth_method === 'oauth' && !geminiUnprobeable
      ? (vm.gemini.account?.quota_groups ?? [])
      : []
  return (
    <section className={CARD} aria-label='用量窗口明细'>
      <div className={CARD_HEAD}>
        <span>用量窗口</span>
        <span className={CARD_NOTE}>
          {vm.gemini?.auth_method === 'api_key'
            ? 'API Key 按量计费'
            : geminiUnprobeable
              ? '额度未知，按实际请求判断'
              : '竖线 = 时间进度 · 节奏 = 用量% ÷ 时间%'}
        </span>
      </div>
      {vm.gemini?.auth_method === 'api_key' ? (
        <p className='text-xs text-muted-foreground'>
          Gemini API Key 不提供 Antigravity
          订阅额度窗口，费用与请求统计见右侧成本卡。
        </p>
      ) : geminiUnprobeable ? (
        <p className='text-xs text-muted-foreground'>
          当前计划（Business / Workspace Team
          等）不支持前置额度探测，额度可用性按实际请求上游返回（如
          429）判定，请求统计见右侧成本卡。
        </p>
      ) : (
        <div className='grid gap-3'>
          {windows.map((w) => {
            const t = windowTiming(w, now)
            const full = w.pct != null && w.pct >= 100
            return (
              <div key={w.key}>
                <div className='flex items-baseline justify-between gap-2 text-[11px] text-muted-foreground'>
                  <span>
                    <b className='text-foreground'>{w.label}</b>{' '}
                    {w.note ? (
                      <span className='text-[color:var(--status-warn)]'>
                        {w.note}
                      </span>
                    ) : (
                      <b
                        className={cn(
                          'font-mono tabular-nums',
                          w.pct == null
                            ? 'text-[color:var(--text-tertiary)]'
                            : riskFg(w.pct)
                        )}
                      >
                        {w.pct == null ? '未探测' : `${w.pct.toFixed(0)}%`}
                      </b>
                    )}
                  </span>
                  <span>
                    {full && hasToken ? (
                      <span className='text-[color:var(--status-bad)]'>
                        已满 · {resetCountdown(w.reset, now)}后恢复
                      </span>
                    ) : (
                      <>
                        {t.pace != null ? (
                          <>
                            节奏{' '}
                            <b
                              className={cn(
                                'font-mono tabular-nums',
                                t.pace >= 1.15 &&
                                  'text-[color:var(--status-warn)]'
                              )}
                            >
                              {t.pace.toFixed(2)}×
                            </b>
                          </>
                        ) : null}
                        {t.fullInMs != null ? (
                          <span className='text-[color:var(--status-warn)]'>
                            {' '}
                            · 约 {fmtDur(t.fullInMs)} 用满
                          </span>
                        ) : null}
                      </>
                    )}
                  </span>
                </div>
                {w.note ? null : (
                  <>
                    <div className='my-1.5'>
                      <WindowBar w={w} timing={t} size='md' />
                    </div>
                    <div className='flex justify-between gap-2 font-mono text-[10.5px] text-muted-foreground tabular-nums'>
                      <span>{fmtClock(t.startMs)}</span>
                      <span>
                        时间已过{' '}
                        {t.elapsedPct == null
                          ? '—'
                          : `${t.elapsedPct.toFixed(0)}%`}
                      </span>
                      <span>
                        {t.resetMs ? `${fmtClock(t.resetMs)} 重置` : '—'}
                      </span>
                    </div>
                  </>
                )}
              </div>
            )
          })}
          {geminiGroups.length > 1 ? (
            <div className='border-t pt-2 text-[11px] text-muted-foreground'>
              <div className='mb-1 font-medium'>共享额度分组明细</div>
              <div className='space-y-1'>
                {geminiGroups.map((group) => (
                  <div
                    key={group.windows[0]?.id ?? group.name}
                    className='flex flex-wrap items-baseline justify-between gap-2'
                  >
                    <span className='truncate text-foreground'>
                      {group.name}
                    </span>
                    <span className='font-mono tabular-nums'>
                      {group.windows
                        .map((win) => {
                          const label = win.period === '5h' ? '5H' : '7D'
                          const resetMs = expiresAtToMs(win.reset_at)
                          const expired = resetMs > 0 && resetMs <= now
                          if (expired || win.remaining_fraction == null) {
                            return `${label} 未探测`
                          }
                          const used = `${Math.round((1 - win.remaining_fraction) * 100)}%`
                          const left =
                            resetMs > now
                              ? resetCountdown(win.reset_at, now)
                              : null
                          return left
                            ? `${label} ${used} (${left})`
                            : `${label} ${used}`
                        })
                        .join(' · ')}
                    </span>
                  </div>
                ))}
              </div>
            </div>
          ) : null}
          {vm.gemini ? <GeminiRowDetailQuota vm={vm} now={now} /> : null}
        </div>
      )}
      <div className='mt-3 border-t pt-2.5'>
        <ClaudeQuotaObservations vm={vm} now={now} />
        <VmQuotaActions vm={vm} now={now} />
      </div>
    </section>
  )
}

function CostCard({ vm, accounts }: { vm: Vm; accounts?: UsageAccountRow[] }) {
  const acc = usageAccountForVm(vm, accounts) ?? vm
  const ledger = vmCostLedger(vm, accounts)
  const today = vmTodayStats(vm, accounts)
  const week = vmWeekOutcome(vm, accounts)
  const hit = vmCacheHitPct(vm, accounts)
  const rows: Array<{
    label: string
    req: number | null
    tokens: number
    cost: number
    total?: boolean
    note?: string
  }> = [
    {
      label: '今日 · 北京时间',
      req: today.req,
      tokens: today.tok,
      cost: today.today,
    },
    ...(codexWindowMode(vm) === 'weekly_only'
      ? []
      : [
          {
            label: '5H',
            req: Number(acc.window_5h_requests ?? 0) || null,
            tokens: ledger[0].tokens,
            cost: ledger[0].cost,
          },
        ]),
    {
      label: '7 天额度窗口',
      req: week.req || null,
      tokens: ledger[1].tokens,
      cost: ledger[1].cost,
    },
    {
      label: ledger[2].label,
      note: ledger[2].note,
      req:
        vm.credential_lifecycle != null ||
        vm.lifetime_usage?.requests != null ||
        vm.requests != null
          ? vmTotalRequests(vm, accounts)
          : null,
      tokens: ledger[2].tokens,
      cost: ledger[2].cost,
      total: true,
    },
  ]
  const perReq = week.req > 0 && week.cost > 0 ? week.cost / week.req : null
  return (
    <section className={CARD} aria-label='成本拆分'>
      <div className={CARD_HEAD}>
        <span>成本</span>
        <span className={CARD_NOTE}>官方价估算 · 网关外用量不计</span>
      </div>
      <table className='w-full text-xs'>
        <thead>
          <tr className='text-[11px] text-muted-foreground'>
            <th className='py-1 text-left font-medium' />
            <th className='py-1 text-right font-medium'>请求</th>
            <th className='py-1 text-right font-medium'>token</th>
            <th className='py-1 text-right font-medium'>花费</th>
          </tr>
        </thead>
        <tbody className='font-mono tabular-nums'>
          {rows.map((r) => (
            <tr
              key={r.label}
              className={cn(
                'border-t border-[color:var(--hairline)]',
                r.total && 'font-bold'
              )}
            >
              <td className='py-1 font-sans' title={r.note}>
                {r.label}
              </td>
              <td className='py-1 text-right'>
                {r.req == null ? '—' : fmtNum(r.req)}
              </td>
              <td className='py-1 text-right text-muted-foreground'>
                {r.tokens ? fmtNum(r.tokens) : '—'}
              </td>
              <td className='py-1 text-right'>
                {r.cost ? fmtUsd(r.cost, 2) : '—'}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      <div className='mt-3 grid grid-cols-3 gap-2 border-t pt-2.5'>
        <div>
          <span className={KV_LABEL}>7 天额度窗口 · 成功 / 失败</span>
          <b className={KV_VALUE}>
            <span className='text-[color:var(--status-ok)]'>
              {fmtNum(week.success)}
            </span>
            {' / '}
            <span
              className={
                week.fail ? 'text-[color:var(--status-bad)]' : undefined
              }
            >
              {week.known ? fmtNum(week.fail) : '—'}
            </span>
          </b>
        </div>
        <div>
          <span className={KV_LABEL}>每请求 · 7 天额度窗口</span>
          <b className={KV_VALUE}>
            {perReq == null ? '—' : `$${perReq.toFixed(3)}`}
          </b>
        </div>
        <div>
          <span className={KV_LABEL}>缓存命中 · 今日</span>
          <b className={KV_VALUE}>{hit == null ? '—' : `${hit.toFixed(0)}%`}</b>
        </div>
      </div>
      <CredentialLifecycleStrip
        lifecycle={vm.credential_lifecycle}
        className='mt-2.5'
      />
    </section>
  )
}

function RowDetailAccountStatus({ vm }: { vm: Vm }) {
  const code = slotCodeOf(vm)
  const email = slotRawEmail(vm)
  const statusTone = poolStatus(vm)
  const credTone = credentialStatus(vm)
  const showCred = Boolean(credTone.text && credTone.text !== statusTone.text)

  if (vm.gemini) {
    const env = vm.gemini
    const status = geminiAccountStatus(env, vm.unschedulable_text)
    const googleBadge = geminiGoogleAccountBadge(env)
    const notice = geminiEligibilityNotice(env.account, status.lastInference)
    const quotaLabel = geminiQuotaLabel(env)
    const failedLabel =
      status.lastInference?.state === 'failed'
        ? geminiInferenceErrorLabel(
            status.lastInference.error_code,
            status.lastInference.upstream_reason
          )
        : null
    const failedAction =
      status.lastInference?.state === 'failed'
        ? geminiInferenceErrorAction(
            status.lastInference.error_code,
            status.lastInference.upstream_reason
          )
        : null
    const reason =
      vm.restriction_text ||
      status.blocker ||
      notice?.label ||
      quotaLabel ||
      null
    return (
      <div
        data-row-detail-account-status=''
        className='flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground'
      >
        {code ? (
          <span className='rounded border border-border/70 bg-background/70 px-1 py-px font-mono text-[11px]'>
            {code}
          </span>
        ) : null}
        <span>{email || '未提供邮箱'}</span>
        <span>{geminiPlanLabel(env.account) || 'Gemini'}</span>
        <StatusMark tone={statusTone} />
        {googleBadge ? (
          <span
            data-google-account-badge={googleBadge.kind}
            className={cn(
              'inline-flex items-center gap-1 rounded-[4px] border px-1.5 py-px text-[11px] font-semibold',
              googleBadge.kind === 'verification_required'
                ? 'border-amber-500/40 bg-amber-500/12 text-amber-700 dark:text-amber-300'
                : 'border-red-500/40 bg-red-500/12 text-red-700 dark:text-red-300'
            )}
            title={googleBadge.title}
          >
            <span>{googleBadge.label}</span>
            {googleBadge.url && googleBadge.urlLabel ? (
              <a
                href={googleBadge.url}
                target='_blank'
                rel='noopener noreferrer'
                className='inline-flex items-center gap-0.5 underline underline-offset-2 hover:opacity-80'
              >
                {googleBadge.urlLabel}
                <ExternalLink className='size-3 shrink-0' aria-hidden />
              </a>
            ) : null}
          </span>
        ) : null}
        {showCred ? <span>{credTone.text}</span> : null}
        <span>
          {env.models_discovered
            ? `已发现 ${env.models.length} 个模型`
            : '尚未拉取模型'}
        </span>
        {reason && reason !== statusTone.text ? (
          <span
            className={
              status.blocker || notice
                ? 'text-[color:var(--status-caution)]'
                : undefined
            }
            title={notice ? `${notice.label}：${notice.action}` : reason}
          >
            {reason}
          </span>
        ) : null}
        {failedLabel && failedLabel !== reason ? (
          <span
            className='text-[color:var(--status-caution)]'
            title={failedAction ?? failedLabel}
          >
            最近推理：{failedLabel}
          </span>
        ) : null}
      </div>
    )
  }

  const detailReason =
    vm.restriction_text ||
    vm.unschedulable_text ||
    (vm.schedulable === false ? '已手动关闭调度' : null)
  return (
    <div
      data-row-detail-account-status=''
      className='flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground'
    >
      {code ? (
        <span className='rounded border border-border/70 bg-background/70 px-1 py-px font-mono text-[11px]'>
          {code}
        </span>
      ) : null}
      {email ? <span>{email}</span> : null}
      <StatusMark tone={statusTone} />
      {showCred ? <span>{credTone.text}</span> : null}
      {detailReason && detailReason !== statusTone.text ? (
        <span className='text-[color:var(--status-caution)]'>
          {detailReason}
        </span>
      ) : null}
    </div>
  )
}

function QuickLookScheduling({ vm }: { vm: Vm }) {
  const { data: me } = useQuery(meQueryOptions())
  const { label, used, max, unlimited } = listOccupancy(vm)
  const level = vm.schedule_level
  return (
    <div className='mb-3 flex flex-wrap items-center gap-x-4 gap-y-2 text-xs tabular-nums'>
      <span>在途 {vm.inflight ?? '—'}</span>
      <span>排队 {vm.queue_depth ?? '—'}</span>
      <span>
        调度等级{' '}
        {level != null && level >= 1 && level <= 10 ? `P${level}` : '—'}
      </span>
      <span>
        {label} {used ?? '—'} / {unlimited ? '不限' : (max ?? '—')}
      </span>
      {batchActionPermissions(me?.role).schedule && (
        <span className='inline-flex items-center gap-2'>
          调度
          <SchedulableSwitch {...vmSchedulableProps(vm)} />
        </span>
      )}
      {me?.role === 'admin' && (
        <>
          <VmRentedMark vm={vm} />
          {!vm.gemini && (
            <span className='inline-flex min-w-0 items-center gap-1'>
              出口
              <ProxyChip
                vm={vm}
                className='focus-visible:ring-2 focus-visible:ring-ring'
              />
            </span>
          )}
        </>
      )}
    </div>
  )
}

function GeminiQuickLookSummary({
  vm,
  onOpenDetail,
}: {
  vm: Vm
  onOpenDetail?: () => void
}) {
  const env = vm.gemini!
  const actions = useOptionalVmActions()
  const perms = useVmPerms(actions?.perms)
  const showReauth =
    actions &&
    !isReadOnlyActions(actions) &&
    typeof actions.openReauth === 'function' &&
    perms.credential &&
    env.auth_method !== 'api_key' &&
    env.auth_state !== 'disabled' &&
    (env.auth_state === 'reauth_required' ||
      env.auth_state === 'unverified' ||
      Boolean(env.oauth_imported))
  const reauthText = env.oauth_imported
    ? '完成官方 Google 授权'
    : env.auth_state === 'reauth_required'
      ? '重新授权'
      : '去授权'
  return (
    <div
      data-vm-quick-summary=''
      className='mb-3 flex flex-wrap items-center gap-x-5 gap-y-2 rounded-lg border bg-card px-3 py-2.5 text-xs tabular-nums'
    >
      <span>
        {env.auth_method === 'oauth'
          ? geminiPlanLabel(env.account) || 'Google OAuth'
          : 'API Key'}
      </span>
      <GeminiProjectChip projectId={env.account?.project_id} />
      <span>
        今日请求{' '}
        {env.usage?.today_requests == null
          ? '—'
          : fmtNum(env.usage.today_requests)}
      </span>
      {onOpenDetail ? (
        <div className='ms-auto flex items-center gap-2'>
          {showReauth ? (
            <Button
              type='button'
              size='sm'
              className='h-7 text-xs'
              onClick={(event) => actions.openReauth(vm, event.currentTarget)}
            >
              <KeyRound className='size-3.5' aria-hidden='true' />
              {reauthText}
            </Button>
          ) : null}
          <Button
            type='button'
            variant='link'
            size='sm'
            className='h-7 px-0 text-xs'
            onClick={onOpenDetail}
          >
            打开完整详情 →
          </Button>
        </div>
      ) : null}
    </div>
  )
}

function QuickLookSummary({
  vm,
  accounts,
  now,
  onOpenDetail,
}: {
  vm: Vm
  accounts?: UsageAccountRow[]
  now: number
  onOpenDetail?: () => void
}) {
  if (vm.gemini) {
    return <GeminiQuickLookSummary vm={vm} onOpenDetail={onOpenDetail} />
  }
  const quickWindows = summaryWindows(vm, now)
  const today = vmTodayStats(vm, accounts)
  const tier = claudeTier(vm)
  const statusTone = poolStatus(vm)

  const renderBar = ({ key, label, window }: (typeof quickWindows)[number]) => {
    const pct = window?.pct
    const reset = resetCountdown(window?.reset, now)
    const valid = pct != null && Number.isFinite(pct)
    const clamped = valid ? Math.max(0, Math.min(100, pct)) : 0
    const toneColor = !valid
      ? 'var(--track)'
      : clamped >= 100
        ? 'var(--status-bad)'
        : clamped >= 95
          ? 'var(--status-warn)'
          : clamped >= 85
            ? 'var(--status-caution)'
            : 'var(--status-ok)'
    return (
      <div key={key} className='min-w-0 space-y-1'>
        <div className='flex items-baseline justify-between gap-2 text-xs'>
          <span className='text-muted-foreground'>{label}</span>
          <b className='font-mono tabular-nums'>
            {valid ? `${Math.round(clamped)}%` : window?.note || '未提供'}
          </b>
        </div>
        <div
          className='h-1.5 overflow-hidden rounded-full bg-[color:var(--track)]'
          aria-hidden='true'
        >
          <div
            className='h-full rounded-full'
            style={{
              width: `${valid ? clamped : 0}%`,
              backgroundColor: toneColor,
            }}
          />
        </div>
        {reset ? (
          <p className='text-xs text-muted-foreground'>{reset}后重置</p>
        ) : null}
      </div>
    )
  }

  return (
    <div
      data-vm-quick-summary=''
      className='mb-3 flex flex-wrap items-center gap-x-5 gap-y-2.5 rounded-lg border bg-card px-3 py-2.5'
    >
      <StatusMark tone={statusTone} variant='pill' />
      <div
        className={cn(
          'grid min-w-[14rem] flex-1 gap-4 sm:max-w-xs',
          quickWindows.length === 1 ? 'grid-cols-1' : 'grid-cols-2'
        )}
      >
        {quickWindows.map(renderBar)}
      </div>
      <dl className='flex flex-wrap items-center gap-x-5 gap-y-1 text-xs'>
        <div className='flex items-center gap-1.5'>
          <dt className='text-muted-foreground'>平台</dt>
          <dd className='font-medium'>
            {tier.key !== 'none' ? tier.label || tier.text : platformLabel(vm)}
          </dd>
        </div>
        <div className='flex items-center gap-1.5'>
          <dt className='text-muted-foreground'>今日请求</dt>
          <dd className='font-mono font-medium tabular-nums'>
            {fmtNum(today.req)}
          </dd>
        </div>
      </dl>
      {onOpenDetail ? (
        <Button
          type='button'
          variant='link'
          size='sm'
          className='ms-auto h-7 px-0 text-xs'
          onClick={onOpenDetail}
        >
          打开完整详情 →
        </Button>
      ) : null}
    </div>
  )
}

/** 列表行展开区：快看概要 / 请求健康 / 用量窗口 / 成本。 */
export function VmRowDetail({
  vm,
  accounts,
  now,
  onOpenDetail,
  id,
}: {
  vm: Vm
  accounts?: UsageAccountRow[]
  now: number
  onOpenDetail?: () => void
  id: string
}) {
  const ctx = useOptionalVmActions()
  const perms = useVmPerms(ctx?.perms)
  // 只读客户：后端不对 viewer 开放 `/health` 与 `/vms/:id`，不发请求也不给入口（fail closed）。
  const readOnly = ctx ? isReadOnlyActions(ctx) : true
  return (
    <div
      id={id}
      role='region'
      aria-label={`${vm.id} 明细`}
      className={cn(
        'animate-vm-row-detail-in border-b py-3 pr-3 sm:pr-4',
        'border-border/40 bg-muted/40 pl-3 sm:pl-12'
      )}
    >
      <div className='mb-2 flex flex-wrap items-center justify-between gap-2'>
        <RowDetailAccountStatus vm={vm} />
        <div className='flex flex-wrap items-center gap-2 text-xs'>
          <SubscriptionExpiryBadge vm={vm} now={now} />
          {isCodexVm(vm) && (
            <span>
              可用重置卡{' '}
              {vm.reset_credits?.available_count == null
                ? '未查询'
                : `${vm.reset_credits.available_count} 张`}
            </span>
          )}
          {vm.openai_degradation && <OpenAiDegradationBadge vm={vm} compact />}
        </div>
      </div>
      <QuickLookScheduling vm={vm} />
      <QuickLookSummary
        vm={vm}
        accounts={accounts}
        now={now}
        onOpenDetail={readOnly ? undefined : onOpenDetail}
      />
      {vm.auto_stop?.state === 'pending' ||
      vm.auto_stop?.state === 'completed' ? (
        <div className='mb-3'>
          <AutoStopBadge
            vmId={vm.id}
            isGemini={Boolean(vm.gemini)}
            autoStop={vm.auto_stop}
            canCancel={Boolean(perms.power || perms.admin)}
          />
        </div>
      ) : null}
      <div className='grid min-w-0 gap-3 lg:grid-cols-[1.3fr_1fr_1.1fr]'>
        {readOnly ? null : <HealthCard vm={vm} />}
        <WindowsCard vm={vm} now={now} />
        <CostCard vm={vm} accounts={accounts} />
      </div>
    </div>
  )
}
