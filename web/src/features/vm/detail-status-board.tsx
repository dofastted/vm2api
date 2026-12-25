import type {
  CredentialLifecycleSummary,
  Vm,
  VmClosedWindow,
  VmDetailPayload,
  VmKernelSnapshot,
  VmProxySnap,
} from '@/types/panel-vm'
import type { StatusTone } from '@/types/status'
import {
  fableCardInfo,
  type ConcurrencyInfo,
  type RpmInfo,
  type VmCostSummary,
  type WeeklySplitSummary,
} from '@/lib/fable-status'
import { fmtNum, fmtUsd } from '@/lib/format'
import { isCodexVm } from '@/lib/vm-kind'
import {
  accountStatus,
  accountUsable,
  poolStatus,
  proxyNamedLabel,
  restrictionBadgeText,
  restrictionCopy,
  restrictionUntilOf,
  scheduleStateLabel,
  vmRunning,
} from '@/lib/vm-status'
import { closedWindowHint, formatWindowSpend } from '@/lib/vm-usage'
import {
  kernelHopReady,
  kernelProcessUp,
  wrapHealthLabel,
} from '@/lib/wrap-health'
import { StatusMark } from '@/components/status-mark'
import { ActiveUsageAction } from '@/features/vm/active-usage-action'
import { ClaudeResetActions } from '@/features/vm/claude-reset-actions'
import { CodexKernelHealthFields } from '@/features/vm/codex-kernel-health-card'
import { kernelRouteLabel } from '@/features/vm/dataplane-contract'
import { CircuitField } from '@/features/vm/detail-circuit-field'
import {
  Field,
  Meter,
  quotaWindowHint,
  ResetAt,
  VmLifetimeMetric,
} from '@/features/vm/detail-section-primitives'
import type { VmTodayCounts } from '@/features/vm/detail-today'
import { HealthScopePills } from '@/features/vm/health-status-badges'
import { KernelFeatTags } from '@/features/vm/kernel-feat-tags'
import { OpenaiPlanBadge } from '@/features/vm/openai-plan-badge'
import { OpenaiQuotaPanel } from '@/features/vm/openai-quota-panel'
import { proxyHealthOf } from '@/features/vm/proxy-health'
import { RuntimeChip } from '@/features/vm/runtime-chip'
import { ClaudeQuotaObservations } from '@/features/vm/usage-windows'
import { slotReason } from '@/features/vm/vm-brief-model'
import { VmMemoryBlock } from '@/features/vm/vm-memory-block'
import { useVmPerms } from '@/features/vm/vm-perms'
import {
  codexWindowMode,
  vmListState,
  vmWindows,
} from '@/features/vm/vm-rack-model'
import { VmSchedulingBlock } from '@/features/vm/vm-scheduling'
import { telemetryEnabled } from './telemetry-policy'
import { telemetryStatusLabel } from './telemetry-status'

type Props = {
  vm: Vm
  lifecycle?: CredentialLifecycleSummary | null
  kernel?: VmKernelSnapshot | null
  acc: Record<string, unknown>
  proxy: VmProxySnap
  now: number
  cost: VmCostSummary
  split: WeeklySplitSummary | null
  conc: ConcurrencyInfo
  rpm: RpmInfo | null
  today: VmTodayCounts
  billing?: VmDetailPayload['billing']
}

/** 上一个 5H 窗口结束时的已用比例与花费；窗口翻转前没有记录。 */
function PrevWindowMeter({ w }: { w: VmClosedWindow | null | undefined }) {
  if (!w) {
    return (
      <div className='flex items-baseline justify-between gap-2'>
        <span className='text-xs text-muted-foreground'>上个 5H 已用</span>
        <span className='text-[11px] text-muted-foreground'>
          暂无记录 · 窗口翻转后开始记录
        </span>
      </div>
    )
  }
  return (
    <Meter
      label='上个 5H 已用'
      value={w.used_ratio * 100}
      hint={closedWindowHint(w)}
    />
  )
}

type Verdict = {
  tone: StatusTone
  notes: string[]
}

/**
 * 可服务跟账号 `availability` / 凭证死活走。
 * wrap `rust_health.reachable` 是 hop 就绪（process_up 且 ready_slots>=1），
 * 不能当成槽不可用。
 */
function slotVerdict(
  vm: Vm,
  kernel: VmKernelSnapshot | null | undefined,
  proxy: VmProxySnap,
  now: number
): Verdict {
  const acc = accountStatus(vm)
  const proxyH = proxyHealthOf(vm, proxy)
  const hop = kernel?.rust_health
  const notes: string[] = []
  const proxyFailClosed =
    !!vm.has_token && proxyH.score === 0 && proxyH.tone.cls === 'bad'

  if (acc.cls === 'none') {
    return {
      tone: {
        key: 'none',
        text: '无凭证',
        cls: 'none',
        label: acc.text,
      },
      notes: [acc.text],
    }
  }
  if (acc.cls === 'bad' || proxyFailClosed) {
    const why = acc.cls === 'bad' ? acc.text : proxyH.tone.text
    return {
      tone: {
        key: 'bad',
        text: '不可服务',
        cls: 'bad',
        label: why,
      },
      notes: [why],
    }
  }
  if (acc.cls === 'off') {
    return {
      tone: {
        key: 'off',
        text: '未调度',
        cls: 'off',
        label: acc.text,
      },
      notes: [acc.text],
    }
  }
  if (acc.cls === 'warn' || acc.cls === 'caution') notes.push(acc.text)
  // 降智账号调度侧可能没有受限标记，原因和色调跟列表保持一致。
  const degraded = !notes.length && vmListState(vm) === 'restricted'
  if (degraded) notes.push(slotReason(vm, now))
  if (hop && kernelProcessUp(hop) && !kernelHopReady(hop)) {
    notes.push('CLI 未就绪')
  }
  return {
    tone: {
      key: 'ok',
      text: accountUsable(vm) ? '可服务' : acc.text,
      cls: degraded ? 'warn' : acc.cls,
      label: notes.join(' · ') || '凭证有效',
    },
    notes,
  }
}

function workerLabel(value: unknown) {
  const raw = String(value || '').trim()
  if (raw === 'rust') return 'Rust'
  return raw || '—'
}

function topologyLabel(
  topology: VmKernelSnapshot['process_topology'] | undefined
) {
  if (topology?.rust_pid1) return 'kernel PID1'
  return '未知'
}

function money(value: unknown): number {
  const n = Number(value)
  return Number.isFinite(n) ? n : 0
}

export function VmStatusBoard(props: Props) {
  const perms = useVmPerms()
  const {
    vm,
    lifecycle,
    kernel,
    acc,
    proxy,
    now,
    cost,
    split,
    conc,
    rpm,
    today,
    billing,
  } = props
  const verdict = slotVerdict(vm, kernel, proxy, now)
  const proxyH = proxyHealthOf(vm, proxy)
  const fable = fableCardInfo(vm)
  const windows = vmWindows(vm, now)
  const weeklyOnly = codexWindowMode(vm) === 'weekly_only'
  const five = windows.find((w) => w.key === '5h')
  const seven = windows.find((w) => w.key === '7d')
  const u5 = five?.pct ?? null
  const u7 = seven?.pct ?? null
  const cost5 = money(vm.window_5h_cost ?? acc.window_5h_cost ?? cost.w)
  const cost7 = money(vm.window_7d_cost ?? acc.window_7d_cost)
  const fableCost = money(acc.window_fable_cost ?? vm.window_fable_cost)
  const live5 = formatWindowSpend(cost5, vm.estimate_5h)
  const proj5 = billing?.window_5h_projection
  // 本窗口用量太低算不出时，总额度借上个窗口的「花费 ÷ 结束时已用」。
  const spend5 =
    proj5?.source === 'previous' &&
    proj5.total_usd != null &&
    proj5.remaining_usd != null
      ? {
          costText: `${fmtUsd(cost5, 2)} / ≈${fmtUsd(proj5.total_usd, 2)}`,
          remainText: `余 ${fmtUsd(proj5.remaining_usd, 2)}（按上个窗口）`,
        }
      : live5
  const spend7 = formatWindowSpend(cost7, vm.estimate_7d)
  const spendFable = formatWindowSpend(fableCost, vm.estimate_fable)
  const telemetry = kernel?.telemetry
  const topology = kernel?.process_topology
  const route = kernelRouteLabel(
    vm.resolved_dataplane,
    vm.resolved_crag_kernel_version
  )
  const rust = wrapHealthLabel(
    kernel?.rust_health,
    vm.resolved_dataplane === 'crag' ? route : 'cli-hop'
  )

  return (
    <section className='rounded-lg border bg-card'>
      <div className='grid xl:grid-cols-[minmax(0,1.05fr)_minmax(0,1.15fr)_minmax(0,0.95fr)]'>
        <div className='min-w-0 p-3 sm:p-4 xl:pr-5'>
          <div className='flex items-start justify-between gap-3'>
            <div className='min-w-0'>
              <h2 className='text-lg leading-none font-semibold'>现状</h2>
              <p className='mt-1.5 text-xs text-muted-foreground'>
                {verdict.notes.length
                  ? verdict.notes.join(' · ')
                  : '这槽现在可以接推理'}
              </p>
            </div>
            <StatusMark tone={verdict.tone} variant='pill' />
          </div>
          <div className='mt-4 flex flex-wrap items-center gap-1.5'>
            {isCodexVm(vm) ? <OpenaiPlanBadge vm={vm} size='sm' /> : null}
            <StatusMark tone={accountStatus(vm)} variant='pill' />
            <StatusMark tone={poolStatus(vm)} variant='pill' />
            <StatusMark tone={proxyH.tone} variant='pill' />
            <StatusMark
              tone={{
                key: vmRunning(vm) ? 'ok' : 'off',
                text: vmRunning(vm) ? '运行' : '停止',
                cls: vmRunning(vm) ? 'ok' : 'off',
              }}
              variant='pill'
            />
            <HealthScopePills
              vm={vm}
              now={now}
              canRecover={Boolean(perms.power || perms.admin)}
              canUnban={Boolean(perms.admin)}
            />
          </div>
          <div className='mt-4 divide-y'>
            <Field label='邮箱' compact>
              {/* 详情面管理员审阅用：完整邮箱直出，不做脱敏 */}
              <span
                className='text-xs break-all'
                title={
                  String(vm.email || '').trim() ||
                  (typeof acc.email === 'string' ? acc.email : '') ||
                  undefined
                }
              >
                {String(vm.email || '').trim() ||
                  (typeof acc.email === 'string' ? acc.email : '') ||
                  '未绑定邮箱'}
              </span>
            </Field>
            {isCodexVm(vm) ? (
              <Field label='平台' compact>
                <div className='flex flex-wrap items-center gap-1.5'>
                  <span>OpenAI / Codex</span>
                  <RuntimeChip vm={vm} />
                </div>
              </Field>
            ) : (
              <>
                <Field label='镜像' compact>
                  <div className='space-y-1'>
                    <div className='flex flex-wrap items-center gap-1.5'>
                      <span>{String(vm.kernel || '—')}</span>
                      <RuntimeChip vm={vm} />
                    </div>
                    <KernelFeatTags kernel={vm.kernel} />
                  </div>
                </Field>
                <Field label='Worker' compact>
                  {workerLabel(
                    (vm.runtime as Record<string, unknown> | undefined)?.worker
                  )}
                </Field>
              </>
            )}
            <Field label='调度状态' compact>
              <span className='inline-flex flex-wrap items-center gap-1.5'>
                <span>{scheduleStateLabel(vm)}</span>
                {vmListState(vm) === 'restricted' ? (
                  <span className='rounded bg-[color:var(--status-caution-bg)] px-1.5 py-0.5 text-[11px] font-medium text-[color:var(--status-caution)]'>
                    受限 · {restrictionBadgeText(vm) ?? slotReason(vm, now)}
                  </span>
                ) : null}
              </span>
            </Field>
            <Field label='限制至' compact>
              {restrictionUntilOf(vm) ? (
                <ResetAt value={restrictionUntilOf(vm)} now={now} />
              ) : (
                '—'
              )}
            </Field>
            <Field label='冷却' compact>
              {restrictionCopy(vm)}
            </Field>
            <CircuitField vm={vm} now={now} />
          </div>
        </div>

        <div className='min-w-0 border-t p-3 sm:p-4 xl:border-t-0 xl:border-l xl:px-5'>
          <h3 className='text-sm font-medium'>额度</h3>
          <div className='mt-3 grid gap-3'>
            {vm.siwc ? (
              <p className='text-sm text-muted-foreground'>
                SIWC 账号不参与调度，不读取额度。
              </p>
            ) : isCodexVm(vm) ? (
              <>
                <OpenaiQuotaPanel
                  vm={vm}
                  now={now}
                  cost5={cost5}
                  cost7={cost7}
                />
                {five || billing?.prev_window_5h ? (
                  <PrevWindowMeter w={billing?.prev_window_5h} />
                ) : null}
              </>
            ) : (
              <>
                <Meter
                  label='本窗口 5H 已用'
                  value={u5}
                  gate={
                    vm.quota_policy ? vm.quota_policy.limit_5h * 100 : undefined
                  }
                  hint={[
                    u5 == null
                      ? (five?.note ?? '未探测')
                      : quotaWindowHint(u5, five?.reset, now),
                    spend5.costText,
                    spend5.remainText,
                  ]
                    .filter(Boolean)
                    .join(' · ')}
                />
                <PrevWindowMeter w={billing?.prev_window_5h} />
                <Meter
                  label='7 天已用'
                  value={u7}
                  gate={
                    vm.quota_policy ? vm.quota_policy.limit_7d * 100 : undefined
                  }
                  hint={[
                    u7 == null
                      ? (seven?.note ?? '未探测')
                      : quotaWindowHint(u7, seven?.reset, now),
                    spend7.costText,
                    spend7.remainText,
                  ]
                    .filter(Boolean)
                    .join(' · ')}
                />
                {fable.usedPct != null ? (
                  <Meter
                    label='Fable 已用'
                    value={fable.usedPct}
                    hint={[
                      ...fable.bits,
                      spendFable.costText,
                      spendFable.remainText,
                    ]
                      .filter(Boolean)
                      .join(' · ')}
                  />
                ) : (
                  <div className='flex items-center justify-between gap-2 text-sm'>
                    <span className='text-xs text-muted-foreground'>Fable</span>
                    <span>{fable.badgeText}</span>
                  </div>
                )}
                {split ? (
                  <div className='grid min-w-0 grid-cols-1 gap-3 sm:grid-cols-2'>
                    <Meter
                      label='常规周额度'
                      value={Math.min(100, split.regularFill)}
                      hint={`周限 ${(split.regularUsed * 100).toFixed(1)}%`}
                    />
                    <Meter
                      label='Fable 周额度'
                      value={Math.min(100, split.fableFill)}
                      hint={`周限 ${(split.fableUsed * 100).toFixed(1)}%`}
                    />
                  </div>
                ) : null}
                <ClaudeQuotaObservations vm={vm} now={now} />
                <ActiveUsageAction vm={vm} />
                <ClaudeResetActions
                  vm={vm}
                  now={now}
                  usage={{
                    fiveHour: u5,
                    sevenDay: u7,
                    fable: fable.usedPct,
                    sevenDayGate: vm.quota_policy
                      ? vm.quota_policy.limit_7d * 100
                      : null,
                  }}
                />
              </>
            )}
          </div>
        </div>

        <div className='min-w-0 border-t p-3 sm:p-4 xl:border-t-0 xl:border-l xl:pl-5'>
          <h3 className='text-sm font-medium'>运行</h3>
          <div className='mt-3 grid min-w-0 grid-cols-2 gap-3'>
            <div className='min-w-0'>
              <div className='text-xs text-muted-foreground'>
                今日 · 北京时间
              </div>
              <div className='mt-0.5 text-lg font-semibold tabular-nums'>
                {fmtUsd(
                  Number(acc.today_cost ?? vm.today_cost ?? cost.today),
                  2
                )}
              </div>
              <div className='text-[11px] text-muted-foreground'>
                {fmtNum(today.requests)} req
              </div>
            </div>
            <div className='min-w-0'>
              <div className='text-xs text-muted-foreground'>
                {weeklyOnly ? '7d' : '5h'} 窗口
              </div>
              <div className='mt-0.5 text-lg font-semibold tabular-nums'>
                {fmtUsd(weeklyOnly ? cost7 : cost.w, 2)}
              </div>
              <div className='text-[11px] text-muted-foreground'>
                {fmtNum(
                  weeklyOnly
                    ? (vm.window_7d_tokens ?? acc.window_7d_tokens)
                    : cost.tok
                )}{' '}
                tok
              </div>
            </div>
            <VmLifetimeMetric
              vm={vm}
              lifecycle={lifecycle}
              className='col-span-2'
            />
          </div>
          <div className='mt-3 divide-y'>
            <Field label='代理' compact>
              <span className='font-mono text-xs'>
                {proxyNamedLabel(proxy)}
              </span>
            </Field>
            <div className='space-y-2 py-2'>
              <VmSchedulingBlock vm={vm} conc={conc} rpm={rpm} />
              <VmMemoryBlock vm={vm} />
            </div>
            {isCodexVm(vm) ? null : (
              <>
                {vm.daily_sessions &&
                vm.daily_sessions.source !== 'unsupported' ? (
                  <Field label='今日新会话' compact>
                    <div className='space-y-0.5 tabular-nums'>
                      <div
                        className={
                          vm.daily_sessions.blocked
                            ? 'font-medium text-[color:var(--status-caution)]'
                            : undefined
                        }
                      >
                        {vm.daily_sessions.used} /{' '}
                        {vm.daily_sessions.limit > 0
                          ? vm.daily_sessions.limit
                          : '不限'}
                        {vm.daily_sessions.pending > 0
                          ? `（在途 ${vm.daily_sessions.pending}）`
                          : ''}
                      </div>
                      <div className='text-[11px] text-muted-foreground'>
                        {vm.daily_sessions.timezone}
                        {vm.daily_sessions.active ||
                        vm.daily_sessions.blocked ? (
                          <>
                            {' · '}
                            <ResetAt
                              value={
                                vm.daily_sessions.reset_at_ms ||
                                vm.daily_sessions.reset_at
                              }
                              now={now}
                            />
                            {' 重置'}
                          </>
                        ) : !vm.daily_sessions.enabled ? (
                          ' · 已关闭'
                        ) : null}
                      </div>
                    </div>
                  </Field>
                ) : null}
                {vm.daily_sessions?.hourly_active ? (
                  <Field label='近 1 小时新会话' compact>
                    <div className='space-y-0.5 tabular-nums'>
                      <div
                        className={
                          vm.daily_sessions.hourly_blocked
                            ? 'font-medium text-[color:var(--status-caution)]'
                            : undefined
                        }
                      >
                        {vm.daily_sessions.hourly_used ?? 0} /{' '}
                        {vm.daily_sessions.hourly_limit}
                      </div>
                      <div className='text-[11px] text-muted-foreground'>
                        {vm.daily_sessions.hourly_blocked &&
                        vm.daily_sessions.hourly_release_at_ms ? (
                          <>
                            <ResetAt
                              value={vm.daily_sessions.hourly_release_at_ms}
                              now={now}
                            />
                            {' 释放 1 个'}
                          </>
                        ) : (
                          '滚动 60 分钟'
                        )}
                      </div>
                    </div>
                  </Field>
                ) : null}
                <Field label='5h 重置' compact>
                  <ResetAt value={five?.reset} now={now} />
                </Field>
                <Field label='7d 重置' compact>
                  <ResetAt value={seven?.reset} now={now} />
                </Field>
              </>
            )}
            {isCodexVm(vm) ? (
              <CodexKernelHealthFields health={kernel?.codex_health} />
            ) : (
              <>
                <Field
                  label={vm.resolved_dataplane === 'crag' ? route : 'cli-hop'}
                  compact
                >
                  {rust}
                </Field>
                <Field label='内核' compact>
                  {kernelRouteLabel(
                    vm.resolved_dataplane,
                    vm.resolved_crag_kernel_version
                  )}
                </Field>
                <Field label='拓扑' compact>
                  {topologyLabel(topology)}
                </Field>
                <Field label='遥测' compact>
                  {telemetryStatusLabel(
                    telemetry,
                    telemetryEnabled(vm.seed_policy)
                  )}
                </Field>
              </>
            )}
          </div>
        </div>
      </div>
    </section>
  )
}
