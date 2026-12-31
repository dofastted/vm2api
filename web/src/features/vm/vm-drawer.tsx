import { Fragment, useEffect, useRef, useState, type ReactNode } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import type { Vm } from '@/types/panel-vm'
import { ChevronDown, ChevronUp, ExternalLink } from 'lucide-react'
import { toast } from 'sonner'
import {
  credEndpointLabel,
  credEndpointOf,
  credTypeLabel,
  credTypeOf,
} from '@/lib/cred-type'
import { expiresAtToMs, fmtResetClock } from '@/lib/fable-status'
import { fmtAgo, fmtExpiresAt, fmtIn, fmtNum, fmtUsd } from '@/lib/format'
import {
  geminiAccountStatus,
  geminiEligibilityNotice,
  geminiEvidenceDetail,
  geminiGoogleAccountBadge,
  geminiInferenceErrorAction,
  geminiInferenceErrorLabel,
  geminiQuotaLabel,
} from '@/lib/gemini-account-status'
import { formatGeminiCredits } from '@/lib/gemini-quota-groups'
import { resolveSubscriptionExpiry } from '@/lib/subscription-expiry'
import { cn } from '@/lib/utils'
import {
  fmtHealthPct,
  healthBuckets,
  healthSummary,
  SLOT_LABEL,
  slotState,
} from '@/lib/vm-health'
import {
  isCodexVm,
  slotCodeOf,
  slotCustomName,
  slotListName,
  vmHasAccount,
} from '@/lib/vm-kind'
import {
  credExpiry,
  localProxyOptsFromProxy,
  proxyHostLabel,
  restrictionCopy,
  seatTitle,
  vmRequestingCount,
  vmSessionOccupancy,
} from '@/lib/vm-status'
import {
  fmtHitPct,
  usageAccountForVm,
  vmCostLedger,
  vmTodayStats,
  vmTotalRequests,
  vmWeekOutcome,
} from '@/lib/vm-usage'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import {
  Sheet,
  SheetContent,
  SheetDescription,
  SheetTitle,
} from '@/components/ui/sheet'
import { StatusMark } from '@/components/status-mark'
import { GeminiMockBadge, SupplierBadge } from '@/features/afo/supplier-badge'
import { usePanelCapabilities } from '@/features/auth/capabilities'
import { runPlugin } from '@/features/plugins/queries'
import { NodePoolBadges } from '@/features/pools/node-pool-badges'
import { ProxyChip } from '@/features/proxies/proxy-chip'
import { useLocalProxyLabelOpts } from '@/features/proxies/use-vps-ip'
import { usersQueryOptions } from '@/features/users/queries'
import { ActiveUsageAction } from './active-usage-action'
import { ActiveVmBadge } from './active-vm-badge'
import { AutoStopBadge } from './auto-stop-badge'
import { ClaudeResetActions } from './claude-reset-actions'
import { CredentialLifecycleStrip } from './credential-lifecycle-panel'
import { VmCycleComparisonCompact } from './detail-cycle-comparison'
import { GeminiRowDetailQuota } from './gemini-account-quota'
import { HealthScopePills } from './health-status-badges'
import { NodeChip } from './node-chip'
import { OpenAiDegradationBadge } from './openai-degradation-badge'
import {
  vmHealthQueryOptions,
  vmQueryOptions,
  vmsListQueryOptions,
  type VmHealthRange,
} from './queries'
import { RuntimeChip } from './runtime-chip'
import { SchedulableSwitch, vmSchedulableProps } from './schedulable-switch'
import {
  ClaudeQuotaObservations,
  hideEmptyFiveHourCost,
  VmQuotaActions,
} from './usage-windows'
import { PlatformMark, SlotCodeBadge } from './vm-account-identity'
import { slotMenuGroups } from './vm-action-menu'
import { useVmActions } from './vm-actions-context'
import {
  allowedAction,
  degradationOnly,
  quotaLevel,
  quotaReading,
  shortWait,
  slotQuota,
  slotReason,
} from './vm-brief-model'
import {
  HealthPulse,
  KernelTag,
  LeftTrack,
  RATE_FG,
  SlotActionButton,
  StateMark,
  TierBadge,
  UsageLegend,
  type OpenSlot,
  type SlotSection,
} from './vm-brief-parts'
import { VmMemoryBlock } from './vm-memory-block'
import { resolveOwnerUsername, vmOriginLabel } from './vm-owner'
import { useVmPerms } from './vm-perms'
import {
  VM_STATES,
  vmListState,
  vmWindows,
  type WindowReadout,
} from './vm-rack-model'
import { VmSchedulingBlock } from './vm-scheduling'
import { vmOpenButton } from './vm-tree-model'
import { useCloseGuard, useWriteBusy } from './vm-write-guard'
import { windowTiming } from './window-timing'

const DEGRADATION_PLUGIN = 'openai-degraded'

function fmtDur(ms: number): string {
  const min = Math.max(0, Math.round(ms / 60_000))
  if (min < 60) return `${min}m`
  const h = Math.floor(min / 60)
  if (h < 24) return min % 60 ? `${h}h${min % 60}m` : `${h}h`
  const d = Math.floor(h / 24)
  return h % 24 ? `${d}d${h % 24}h` : `${d}d`
}

/** `MM-DD HH:mm`，抽屉里用不到秒。 */
function fmtClock(ms: number | null): string {
  return ms
    ? (fmtResetClock(new Date(ms).toISOString())?.slice(0, -3) ?? '—')
    : '—'
}

function Section({
  title,
  note,
  extra,
  name,
  children,
}: {
  title: string
  note?: ReactNode
  extra?: ReactNode
  /** 供「查看占位」这类入口定位。 */
  name?: SlotSection
  children: ReactNode
}) {
  return (
    <section aria-label={title} data-section={name}>
      <div className='ve-sh'>
        <h3>{title}</h3>
        {extra ?? (note ? <span>{note}</span> : null)}
      </div>
      {children}
    </section>
  )
}

function Item({
  label,
  title,
  wide,
  children,
}: {
  label: string
  title?: string
  wide?: boolean
  children: ReactNode
}) {
  return (
    <div className={wide ? 'wide' : undefined} title={title}>
      <dt>{label}</dt>
      <dd>{children}</dd>
    </div>
  )
}

// ---------- 请求健康 ----------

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
    <div className='ve-3 relative mt-1 h-4 text-[11.5px]'>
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

function HealthSection({ vm }: { vm: Vm }) {
  const [range, setRange] = useState<VmHealthRange>('24h')
  const q = useQuery(vmHealthQueryOptions(vm.id, range, Boolean(vm.gemini)))
  // 切换范围时先留着上一段数据，刻度要跟着数据走，不能跟着按钮走。
  const shown = q.data?.range ?? range
  const length = shown === '7d' ? 84 : 48
  const slotMin = q.data?.slot_min ?? (shown === '7d' ? 120 : 30)
  const buckets = healthBuckets(q.data?.buckets, length)
  const s = healthSummary(q.data?.buckets, length)
  const startMs = q.data ? Date.parse(q.data.start) : null
  return (
    <Section
      title='请求健康'
      extra={
        <div role='group' aria-label='健康时间范围' className='ve-seg sm'>
          {(['24h', '7d'] as const).map((r) => (
            <button
              key={r}
              type='button'
              aria-pressed={range === r}
              onClick={() => setRange(r)}
            >
              {r === '24h' ? '24h' : '近 7 天'}
            </button>
          ))}
        </div>
      }
    >
      {q.isPending ? (
        <div className='h-12 animate-pulse rounded bg-muted' />
      ) : q.isError ? (
        <p role='alert' className='text-[13px] text-[color:var(--status-bad)]'>
          加载失败：{(q.error as Error).message}
        </p>
      ) : (
        <>
          <div className='relative' aria-label='请求健康时间线' role='img'>
            <HealthPulse
              raw={q.data?.buckets}
              length={length}
              height={shown === '7d' ? 84 : 48}
            />
            <div className='absolute inset-0 flex'>
              {buckets.map((bucket, i) => {
                const n = bucket[0] + bucket[1]
                return (
                  <span
                    key={i}
                    className='flex-1'
                    title={[
                      startMs ? fmtClock(startMs + i * slotMin * 60_000) : null,
                      SLOT_LABEL[slotState(bucket)],
                      n ? `${fmtNum(n)} 次，失败 ${fmtNum(bucket[1])}` : null,
                    ]
                      .filter(Boolean)
                      .join(' · ')}
                  />
                )
              })}
            </div>
          </div>
          <HealthAxis range={shown} />
          <div className='ve-lg mt-2'>
            <span>
              <i style={{ background: 'var(--ve-ok-soft)' }} />
              正常
            </span>
            <span>
              <i className='ve-fill restricted' />
              错误率 5%–30%
            </span>
            <span>
              <i className='ve-fill unavailable' />
              超过 30%
            </span>
          </div>
          <dl className='ve-kv mt-3.5'>
            <Item label='成功率'>
              <span className={RATE_FG[s.tone]}>{fmtHealthPct(s.pct)}</span>
            </Item>
            <Item label='请求'>{fmtNum(s.req)}</Item>
            <Item label='失败'>
              <span
                className={cn(s.err > 0 && 'text-[color:var(--status-bad)]')}
              >
                {fmtNum(s.err)}
              </span>
            </Item>
            <Item label='有请求的时间段'>
              <small className='whitespace-nowrap'>
                {fmtNum(s.active)} 段 · 每段{' '}
                {slotMin >= 60 ? `${slotMin / 60} 小时` : `${slotMin} 分钟`}
              </small>
            </Item>
          </dl>
          <div className='mt-3'>
            {q.data?.top_errors?.length ? (
              <ul aria-label='主要错误'>
                {q.data.top_errors.map((e) => (
                  <li key={e.code} className='ve-er'>
                    <span className='ve-ell font-mono'>
                      {e.status && String(e.status) !== e.code
                        ? `${e.status} `
                        : ''}
                      {e.code}
                    </span>
                    <span className='text-[color:var(--status-bad)]'>
                      {fmtNum(e.count)} 次
                    </span>
                    <span className='ve-3'>
                      {fmtClock(expiresAtToMs(e.last_at) || null)}
                    </span>
                  </li>
                ))}
              </ul>
            ) : (
              <p className='ve-note'>
                {s.req ? '该时段无失败请求' : '该时段无请求'}
              </p>
            )}
          </div>
        </>
      )}
    </Section>
  )
}

// ---------- 额度窗口 ----------

function WindowRow({ w, now }: { w: WindowReadout; now: number }) {
  const { left, note } = quotaReading(w)
  const t = windowTiming(w, now)
  const wait = t.resetMs ? shortWait(w.reset, now) : null
  return (
    <div className='ve-wd'>
      <div className='a'>
        <span>{w.label} 剩余</span>
        {left == null ? (
          <span>{note}</span>
        ) : (
          <b data-level={quotaLevel(left)}>{Math.round(left)}%</b>
        )}
      </div>
      <div className='bar'>
        <LeftTrack left={left} week={w.key === '7d'} />
        {left != null && t.elapsedPct != null ? (
          <em
            style={{ left: `${100 - t.elapsedPct}%` }}
            title={`窗口剩余时间 ${Math.round(100 - t.elapsedPct)}%。条比竖线短，说明用得比时间快`}
          />
        ) : null}
      </div>
      {left == null ? null : (
        <div className='z'>
          {left <= 0 ? (
            <span className='text-[color:var(--status-bad)]'>
              已用完{wait ? `，${wait}后恢复` : ''}
            </span>
          ) : t.pace != null ? (
            <span
              className={cn(
                t.fullInMs != null && 'text-[color:var(--status-warn)]'
              )}
            >
              消耗节奏 {t.pace.toFixed(2)}×
              {t.fullInMs != null ? `，约 ${fmtDur(t.fullInMs)} 后用完` : ''}
            </span>
          ) : (
            <span />
          )}
          {t.resetMs ? (
            <span>
              {fmtClock(t.resetMs)} 重置{wait ? `，${wait}后` : ''}
            </span>
          ) : null}
        </div>
      )}
    </div>
  )
}

function GeminiGroups({ vm, now }: { vm: Vm; now: number }) {
  const groups = vm.gemini?.account?.quota_groups ?? []
  if (groups.length < 2) return null
  return (
    <div className='ve-split'>
      <div className='ve-note mb-1'>共享额度分组明细（剩余）</div>
      <ul>
        {groups.map((group) => (
          <li key={group.windows[0]?.id ?? group.name} className='ve-er'>
            <span className='ve-ell'>{group.name}</span>
            <span>
              {group.windows
                .map((win) => {
                  const label = win.period === '5h' ? '5H' : '7D'
                  const reset = expiresAtToMs(win.reset_at)
                  if (
                    win.remaining_fraction == null ||
                    (reset > 0 && reset <= now)
                  )
                    return `${label} 未探测`
                  const left = `${label} ${Math.round(Math.max(0, Math.min(1, win.remaining_fraction)) * 100)}%`
                  return reset > now
                    ? `${left}（${shortWait(win.reset_at, now)}）`
                    : left
                })
                .join(' · ')}
            </span>
          </li>
        ))}
      </ul>
    </div>
  )
}

function QuotaSection({ vm, now }: { vm: Vm; now: number }) {
  const quota = slotQuota(vm, now)
  const all = vmWindows(vm, now)
  const detailQ = useQuery({
    ...vmQueryOptions(vm.id),
    enabled: Boolean(vm.id && vm.has_token && !vm.gemini && !vm.siwc),
    staleTime: 30_000,
    retry: false,
  })
  // Gemini 有模型系列读数时，没探测到的 5H/7D 窗口不再单列。
  const byFamily =
    quota.kind === 'readings' &&
    quota.items.some((item) => !all.some((w) => w.key === item.key))
  const windows = byFamily
    ? all.filter((w) => w.pct != null || w.note != null)
    : all
  return (
    <Section title='额度窗口' note='竖线是窗口剩余时间'>
      {quota.kind === 'text' ? (
        <p className='ve-note'>
          <b>{quota.title}</b>
          {quota.detail}
        </p>
      ) : (
        <>
          {windows.map((w) => (
            <WindowRow key={w.key} w={w} now={now} />
          ))}
          {windows.length ? <UsageLegend /> : null}
          {quota.weeklyOnly ? (
            <p className='ve-note mt-1'>仅周额度：该账号没有 5H 窗口。</p>
          ) : null}
          {vm.gemini ? (
            <>
              <GeminiGroups vm={vm} now={now} />
              <GeminiRowDetailQuota vm={vm} now={now} />
            </>
          ) : null}
        </>
      )}
      {!vm.gemini && !vm.siwc && vm.has_token ? (
        <VmCycleComparisonCompact
          vm={detailQ.data?.vm ?? vm}
          billing={detailQ.data?.billing}
          now={now}
          loading={detailQ.isLoading}
        />
      ) : null}
      <div className='mt-3 grid gap-2'>
        <ClaudeQuotaObservations vm={vm} now={now} />
        {vm.gemini || isCodexVm(vm) ? (
          <VmQuotaActions vm={vm} now={now} />
        ) : (
          <div>
            <ActiveUsageAction vm={vm} />
          </div>
        )}
      </div>
    </Section>
  )
}

// ---------- 平台专属 ----------

function ClaudeSection({ vm, now }: { vm: Vm; now: number }) {
  const perms = useVmPerms(useVmActions().perms)
  if (!perms.credential) return null
  const metered = credTypeOf(vm) === 'apikey'
  const windows = vmWindows(vm, now)
  const used = (key: string) => windows.find((w) => w.key === key)?.pct ?? null
  return (
    <Section title='限额重置卡'>
      {metered ? (
        <p className='ve-note'>Console API Key 按量计费，没有重置卡。</p>
      ) : (
        <ClaudeResetActions
          vm={vm}
          now={now}
          usage={{
            fiveHour: used('5h'),
            sevenDay: used('7d'),
            fable: used('fable'),
            sevenDayGate: vm.quota_policy
              ? vm.quota_policy.limit_7d * 100
              : null,
          }}
        />
      )}
    </Section>
  )
}

const PROBE_SOURCE: Record<string, string> = {
  passive: '被动流量检测',
  audio_probe: '音频探针',
  manual_recover: '手动恢复',
}

function OpenAiSection({ vm, now }: { vm: Vm; now: number }) {
  const qc = useQueryClient()
  const perms = useVmPerms(useVmActions().perms)
  const deg = vm.openai_degradation ?? null
  const probe = useMutation({
    mutationFn: () => runPlugin(DEGRADATION_PLUGIN, vm.id),
    onSuccess: async ({ run }) => {
      await Promise.all([
        qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
        qc.invalidateQueries({ queryKey: ['panel', 'plugins'] }),
      ])
      const switched = run.switched_count > 0 ? '，已切换代理' : ''
      if (run.error_count > 0) toast.error(`检测没有完成${switched}`)
      else if (run.degraded_count > 0)
        toast.warning(`检测到降智信号${switched}`)
      else toast.success(`检测正常${switched}`)
    },
    onError: (error: Error) => toast.error(error.message || '触发检测失败'),
  })
  const threshold = deg?.degraded_threshold ?? 0
  return (
    <Section
      title='OpenAI 降级检测'
      extra={
        perms.admin ? (
          <Button
            type='button'
            size='sm'
            variant='outline'
            loading={probe.isPending}
            disabled={probe.isPending}
            title='与插件页的「立即测试」相同；连续降智时可能自动切换代理'
            onClick={() => probe.mutate()}
          >
            立即检测
          </Button>
        ) : undefined
      }
    >
      <dl className='ve-defs'>
        <Item label='状态' wide>
          <OpenAiDegradationBadge vm={vm} />
        </Item>
        <Item label='连续降智信号'>
          {deg && threshold ? (
            <>
              <span aria-hidden className='ve-steps'>
                {Array.from({ length: threshold }, (_, i) => (
                  <i
                    key={i}
                    data-on={i < deg.consecutive_degraded ? '' : undefined}
                  />
                ))}
              </span>
              {deg.consecutive_degraded}/{threshold}
            </>
          ) : (
            '—'
          )}
        </Item>
        <Item label='最近检测'>
          {deg?.last_probe_at
            ? [
                fmtAgo(deg.last_probe_at, now),
                PROBE_SOURCE[deg.detection_source ?? ''],
              ]
                .filter(Boolean)
                .join('，')
            : '尚未检测'}
        </Item>
        <Item label='下次定时检测'>
          {deg?.scheduled_eligible === false
            ? '正常账号不参与定时'
            : deg?.next_scheduled_probe_at
              ? fmtIn(deg.next_scheduled_probe_at, now)
              : deg?.scheduled_eligible
                ? '定时已停用'
                : '—'}
        </Item>
        {deg?.last_probe_detail ? (
          <Item label='最近结果'>{deg.last_probe_detail}</Item>
        ) : null}
        {deg?.last_error ? (
          <Item label='最近瞬时错误' wide>
            {deg.last_error}
            {deg.last_error_at ? `（${fmtAgo(deg.last_error_at, now)}）` : ''}
          </Item>
        ) : null}
      </dl>
      {deg?.restricted ? (
        <p className='ve-note mt-3'>
          受限期间常规密钥不再调度这台；定时检测测到正常会自动解除，也可以手动解除。
        </p>
      ) : null}
    </Section>
  )
}

function GeminiSection({ vm, now }: { vm: Vm; now: number }) {
  const readOnly = useVmActions().readOnly === true
  const env = vm.gemini
  if (!env) return null
  const status = geminiAccountStatus(env, vm.unschedulable_text)
  const badge = geminiGoogleAccountBadge(env)
  const notice = geminiEligibilityNotice(
    env.account_health,
    env.account?.validation_url
  )
  const failed =
    status.lastInference?.state === 'failed' ? status.lastInference : null
  const failedAction = failed
    ? geminiInferenceErrorAction(failed.error_code, failed.upstream_reason)
    : null
  const run = status.lastInference
  const ranAt = run?.finished_at ?? run?.started_at
  const tested = run
    ? [run.model, ranAt ? fmtAgo(ranAt, now) || ranAt : null]
        .filter(Boolean)
        .join('，')
    : null
  const business = env.last_business_success
  const license = env.auth_method === 'oauth' ? env.crag_license : null
  const licenseCode = license?.code ?? 'license_required'
  const quotaLabel = geminiQuotaLabel(env)
  const credits =
    slotQuota(vm, now).kind === 'text'
      ? formatGeminiCredits(env.account?.credits)
      : null
  return (
    <Section title='模型与账号'>
      <dl className='ve-defs'>
        <Item label='Google 账号'>
          {badge ? (
            <span
              data-google-account-badge={badge.kind}
              className='text-[color:var(--status-bad)]'
              title={badge.title}
            >
              {badge.label}
            </span>
          ) : (
            status.authorization.text
          )}
          {!readOnly && badge?.url && badge.urlLabel ? (
            <a
              href={badge.url}
              target='_blank'
              rel='noopener noreferrer'
              className='inline-flex items-center gap-1 underline underline-offset-2'
            >
              {badge.urlLabel}
              <ExternalLink className='size-3' aria-hidden />
            </a>
          ) : null}
        </Item>
        <Item label='可调用模型'>
          {env.models_discovered
            ? `已发现 ${env.models.length} 个模型`
            : '尚未拉取模型'}
        </Item>
        <Item label='认证方式'>
          {env.auth_method === 'api_key'
            ? 'API Key（已停用，请改用 API 渠道）'
            : 'OAuth'}
        </Item>
        <Item label='最近测试'>
          {status.inference.text}
          {tested ? <span className='ve-3'>{tested}</span> : null}
        </Item>
        {status.runtimeFault ? (
          <Item label='运行故障'>{status.runtimeFault}</Item>
        ) : null}
        <Item
          label='最近业务成功'
          title={geminiEvidenceDetail(env) ?? undefined}
        >
          {business ? (
            <>
              {fmtAgo(business.finished_at, now) || business.finished_at}
              <span className='ve-3'>
                {business.model}
                {business.valid && Date.parse(business.expires_at) > now
                  ? ''
                  : '（证据已过期）'}
              </span>
            </>
          ) : (
            '暂无记录'
          )}
        </Item>
        {license ? (
          <Item
            label='CRAGGemini 授权名额'
            title={
              license.valid
                ? undefined
                : (geminiInferenceErrorAction(licenseCode) ?? undefined)
            }
          >
            {license.valid ? (
              license.seat ? (
                `已绑定 #${license.seat}`
              ) : (
                '许可有效'
              )
            ) : (
              <span className='text-[color:var(--status-bad)]'>
                {geminiInferenceErrorLabel(licenseCode)}
              </span>
            )}
            {license.sync_pending ? (
              <span className='text-[color:var(--status-warn)]'>
                同步待处理
              </span>
            ) : null}
          </Item>
        ) : null}
        {quotaLabel ? <Item label='额度'>{quotaLabel}</Item> : null}
        {credits ? <Item label='AI 积分'>{credits.display}</Item> : null}
      </dl>
      {/* 只有核验链接的提示不代表账号有问题，不在这里当警告；链接在环境弹窗里 */}
      {notice && !notice.advisory ? (
        <p className='ve-note mt-3'>
          <b>{notice.label}</b>
          {notice.action}
        </p>
      ) : null}
      {failed ? (
        <p className='ve-note mt-3'>
          <b>
            最近推理：
            {geminiInferenceErrorLabel(
              failed.error_code,
              failed.upstream_reason
            )}
          </b>
          {failedAction}
        </p>
      ) : null}
    </Section>
  )
}

// ---------- 调度与占位 ----------

function LoadSection({ vm }: { vm: Vm }) {
  const actions = useVmActions()
  const occ = vmSessionOccupancy(vm)
  const requesting = vmRequestingCount(vm)
  const queued = Number(vm.queue_depth) || 0
  const note = (
    <span title={seatTitle(vm)}>
      {[
        occ
          ? `${occ.kind === 'gemini' ? '在途' : occ.label} ${occ.used ?? '—'}/${occ.max ?? '不限'}`
          : null,
        requesting && occ?.kind !== 'gemini' ? `请求中 ${requesting}` : null,
        queued ? `排队 ${queued}` : null,
      ]
        .filter(Boolean)
        .join(' · ')}
    </span>
  )
  return (
    <Section title='调度与占位' name='load' extra={note}>
      {vm.gemini ? (
        <>
          <dl className='ve-kv'>
            <Item label='调度等级'>
              {vm.schedule_level}{' '}
              <small>
                {vm.schedule_level_mode === 'manual' ? '手动' : '自动'}
              </small>
            </Item>
            <Item label='同级权重'>{vm.weight}</Item>
            <Item label='近一分钟请求'>{vm.rpm ?? '—'}</Item>
            <Item label='活跃会话'>{vm.session_active ?? '—'}</Item>
          </dl>
          <p className='ve-note mt-3'>
            在途只统计经过控制面的请求，不含直连分流。
          </p>
          {actions.isAdmin ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='mt-3'
              onClick={() => actions.openDetail(vm)}
            >
              配置并发与等级
            </Button>
          ) : null}
        </>
      ) : (
        <div className='ve-sched grid gap-3'>
          <VmSchedulingBlock vm={vm} />
          <VmMemoryBlock vm={vm} />
        </div>
      )}
      {vm.gemini && vm.pools?.length ? (
        <div className='mt-3'>
          <NodePoolBadges pools={vm.pools} maxVisible={5} />
        </div>
      ) : null}
    </Section>
  )
}

// ---------- 出口代理 ----------

type Geo = NonNullable<NonNullable<Vm['proxy']>['geo']>

function geoText(geo: Geo | null | undefined): string | null {
  if (!geo?.ip || geo.error) return null
  const where = [geo.country, geo.region, geo.city]
    .filter((part, i, all) => part && all.indexOf(part) === i)
    .join(' ')
  return [where, geo.ip, geo.isp].filter(Boolean).join(' · ')
}

function ProxySection({ vm }: { vm: Vm }) {
  const actions = useVmActions()
  const perms = useVmPerms(actions.perms)
  const { revealNode } = usePanelCapabilities()
  const fallback = useLocalProxyLabelOpts(vm.node_id, perms.proxy)
  const proxy = vm.proxy
  const host = proxyHostLabel(proxy, localProxyOptsFromProxy(proxy, fallback))
  const fails = Number(proxy?.consecutive_failures) || 0
  const reach = proxy?.anthropic
  const v6 = geoText(proxy?.geo_v6)
  const change = !perms.proxy ? null : vm.gemini ? (
    actions.openProxy ? (
      <Button
        type='button'
        size='sm'
        variant='outline'
        onClick={() => actions.openProxy?.(vm)}
      >
        更换
      </Button>
    ) : null
  ) : (
    <Button asChild size='sm' variant='outline'>
      <Link to='/vm/$id' params={{ id: vm.id }}>
        去管理页更换
      </Link>
    </Button>
  )
  return (
    <Section title='出口代理' extra={change ?? undefined}>
      <dl className='ve-defs'>
        <Item label='代理'>
          <ProxyChip vm={vm} perms={perms} />
        </Item>
        <Item label='地址'>
          <span className='font-mono text-[12.5px]'>{host}</span>
        </Item>
        <Item label='出口地区'>{geoText(proxy?.geo) ?? '未检测'}</Item>
        <Item label='延迟'>
          {fails > 0 ? (
            <span
              className='text-[color:var(--status-bad)]'
              title={proxy?.last_error}
            >
              连续失败 {fails} 次
            </span>
          ) : proxy?.latency_ms != null ? (
            `${Math.round(proxy.latency_ms)} ms`
          ) : (
            '未测'
          )}
        </Item>
        {v6 ? <Item label='IPv6 出口'>{v6}</Item> : null}
        {revealNode ? (
          <Item label='所在节点'>
            {vm.node_name || <NodeChip nodeId={vm.node_id} />}
          </Item>
        ) : null}
        {vm.gemini || isCodexVm(vm) ? null : (
          <Item label='Anthropic 连通' title={reach?.error ?? undefined}>
            {!reach ? (
              '未检测'
            ) : reach.ok ? (
              <>
                <span className='text-[color:var(--status-ok)]'>可达</span>
                {reach.latency_ms != null ? `${reach.latency_ms} ms` : ''}
              </>
            ) : (
              <>
                <span className='text-[color:var(--status-bad)]'>不可达</span>
                <span className='ve-3 font-mono text-xs'>{reach.code}</span>
              </>
            )}
          </Item>
        )}
      </dl>
    </Section>
  )
}

// ---------- 成本 ----------

function CostSection({ vm }: { vm: Vm }) {
  const acc = usageAccountForVm(vm, undefined) ?? vm
  const ledger = vmCostLedger(vm)
  const today = vmTodayStats(vm)
  const week = vmWeekOutcome(vm)
  const total = ledger[2]
  const rows = [
    {
      label: '今日 · 北京时间',
      note: undefined as string | undefined,
      req: today.req as number | null,
      tokens: today.tok,
      cost: today.today,
    },
    {
      label: '5H',
      note: undefined,
      req: Number(acc.window_5h_requests ?? 0) || null,
      tokens: ledger[0].tokens,
      cost: ledger[0].cost,
    },
    {
      label: '7 天额度窗口',
      note: undefined,
      req: week.req || null,
      tokens: ledger[1].tokens,
      cost: ledger[1].cost,
    },
    {
      label: total.label,
      note: total.note,
      req:
        vm.credential_lifecycle != null ||
        vm.lifetime_usage?.requests != null ||
        vm.requests != null
          ? vmTotalRequests(vm)
          : null,
      tokens: total.tokens,
      cost: total.cost,
    },
  ]
  if (!acc.window_5h_requests && hideEmptyFiveHourCost(vm, ledger[0]))
    rows.splice(1, 1)
  const perReq = week.req > 0 && week.cost > 0 ? week.cost / week.req : null
  return (
    <Section title='成本' note='实扣 · 网关外用量不计'>
      <table className='ve-ct'>
        <thead>
          <tr>
            <th scope='col'>
              <span className='sr-only'>时段</span>
            </th>
            <th scope='col'>请求</th>
            <th scope='col'>Token</th>
            <th scope='col'>花费</th>
          </tr>
        </thead>
        <tbody>
          {rows.map((r) => (
            <tr key={r.label}>
              <td title={r.note}>{r.label}</td>
              <td>{r.req == null ? '—' : fmtNum(r.req)}</td>
              <td>{r.tokens ? fmtNum(r.tokens) : '—'}</td>
              <td>{r.cost ? fmtUsd(r.cost, 2) : '—'}</td>
            </tr>
          ))}
        </tbody>
      </table>
      <p className='ve-note mt-2'>
        今日 Token：入 {fmtNum(today.inn)} · 出 {fmtNum(today.out)} · 缓存读{' '}
        {fmtNum(today.read)} · 缓存写 {fmtNum(today.write)}
      </p>
      <dl className='ve-kv mt-3.5'>
        <Item label='7 天额度窗口 · 成功 / 失败'>
          {week.known ? fmtNum(week.success) : '—'}
          {' / '}
          <span className={cn(week.fail && 'text-[color:var(--status-bad)]')}>
            {week.known ? fmtNum(week.fail) : '—'}
          </span>
        </Item>
        <Item label='每请求 · 7 天额度窗口'>
          {perReq == null ? '—' : `$${perReq.toFixed(3)}`}
        </Item>
        <Item label='缓存命中 · 今日'>{fmtHitPct(today.hit)}</Item>
      </dl>
      <CredentialLifecycleStrip
        lifecycle={vm.credential_lifecycle}
        className='mt-3'
      />
    </Section>
  )
}

// ---------- 账号与实例 ----------

function AccountSection({ vm, now }: { vm: Vm; now: number }) {
  const actions = useVmActions()
  const admin = Boolean(actions.isAdmin)
  const users = useQuery({
    ...usersQueryOptions(),
    enabled: admin,
    staleTime: 60_000,
  })
  const type = credTypeOf(vm)
  const expiry = resolveSubscriptionExpiry(vm, now)
  return (
    <Section title='账号与实例'>
      <dl className='ve-defs'>
        <Item label='名称'>{slotCustomName(vm) || '—'}</Item>
        <Item label='ID'>
          <span className='font-mono text-[12.5px]'>{vm.id}</span>
        </Item>
        {vm.gemini ? null : (
          <>
            <Item label='凭证'>
              {type === 'none'
                ? '无凭证'
                : [
                    credEndpointLabel(credEndpointOf(vm)),
                    type === 'apikey'
                      ? 'API Key'
                      : type === 'oauth' || type === 'siwc'
                        ? null
                        : credTypeLabel(type),
                  ]
                    .filter(Boolean)
                    .join(' · ')}
            </Item>
            <Item label='令牌'>
              Access {vmHasAccount(vm) ? '已写入' : '-'} · Refresh{' '}
              {vm.has_refresh || vm.siwc ? '已绑定' : '-'}
            </Item>
            <Item label='凭证过期'>
              <StatusMark tone={credExpiry(vm)} />
              <span className='ve-3'>
                {fmtExpiresAt(vm.siwc ? vm.siwc.expires_at : vm.expires_at)}
              </span>
            </Item>
          </>
        )}
        <Item label='订阅到期' title={expiry?.title}>
          {expiry ? expiry.detailText : '—'}
          {admin && actions.openSubscriptionExpiry ? (
            <button
              type='button'
              className='underline underline-offset-2'
              onClick={() => actions.openSubscriptionExpiry?.(vm)}
            >
              {expiry ? '修改' : '设置'}
            </button>
          ) : null}
        </Item>
        {admin ? (
          <Item label='租户'>
            {resolveOwnerUsername(vm.owner_user_id, users.data?.items)}
            <span className='ve-3'>{vmOriginLabel(vm.origin)}</span>
          </Item>
        ) : null}
      </dl>
    </Section>
  )
}

// ---------- 全部操作 ----------

/** 正在处理的那一项要转圈并挡住重复点击。 */
const BUSY = {
  refresh: 'refreshingId',
  usage: 'probingUsageId',
  models: 'pullingModelsId',
  json: 'downloadingJsonId',
  disable: 'disablingId',
  enable: 'enablingId',
  recover: 'recoveringId',
  active: 'activatingId',
} as const

/** Gemini 环境没有 `/vm/$id` 页，完整管理在环境弹窗里。 */
function FullPageButton({ vm }: { vm: Vm }) {
  const actions = useVmActions()
  if (vm.gemini) {
    return actions.isAdmin ? (
      <Button
        type='button'
        size='sm'
        variant='outline'
        onClick={() => actions.openDetail(vm)}
      >
        打开完整管理
      </Button>
    ) : null
  }
  return (
    <Button asChild size='sm' variant='outline'>
      <Link to='/vm/$id' params={{ id: vm.id }}>
        打开完整管理页
      </Link>
    </Button>
  )
}

function ActionsSection({ vm }: { vm: Vm }) {
  const actions = useVmActions()
  const perms = useVmPerms(actions.perms)
  const items = slotMenuGroups(vm, actions, perms).flat()
  return (
    <Section title='全部操作' name='actions' extra={<FullPageButton vm={vm} />}>
      {[false, true].map((destructive) => (
        <div key={String(destructive)} className='ve-acts'>
          {items
            .filter((item) => Boolean(item.destructive) === destructive)
            .map((item) => {
              const busyKey = BUSY[item.key as keyof typeof BUSY]
              return (
                <Button
                  key={item.key}
                  type='button'
                  variant={destructive ? 'destructive-outline' : 'outline'}
                  disabled={item.disabled}
                  loading={busyKey ? actions[busyKey] === vm.id : false}
                  title={item.title}
                  data-slot-menu={item.key}
                  onClick={(e) => item.run(e.currentTarget)}
                >
                  <item.icon className={item.iconClass} />
                  {item.label}
                </Button>
              )
            })}
        </div>
      ))}
    </Section>
  )
}

// ---------- 抽屉 ----------

/** 身份、状态和眼下该做的一步。 */
export function VmDrawerHead({
  vm,
  now,
  onOpen,
  actionInFoot = false,
}: {
  vm: Vm
  now: number
  onOpen: OpenSlot
  /** 手机面板把该做的那一步固定在底部，这里就不再放。 */
  actionInFoot?: boolean
}) {
  const actions = useVmActions()
  const perms = useVmPerms(actions.perms)
  const state = vmListState(vm)
  const reason = slotReason(vm, now)
  const readOnly = actions.readOnly === true
  const { revealNode } = usePanelCapabilities()
  const action = allowedAction(vm, perms, readOnly)
  const canRecover = !readOnly && (perms.power || perms.admin)
  const code = slotCodeOf(vm)
  const detail =
    state === 'normal' || vm.gemini || degradationOnly(vm)
      ? ''
      : restrictionCopy(vm).trim()
  return (
    <>
      <div className='mt-1.5 flex flex-wrap items-center gap-1.5 text-[12.5px] text-muted-foreground'>
        {code ? <SlotCodeBadge code={code} /> : null}
        <TierBadge vm={vm} />
        <ActiveVmBadge vm={vm} />
        {vm.gemini ? null : <RuntimeChip vm={vm} />}
        {revealNode ? <NodeChip nodeId={vm.node_id} /> : null}
        {readOnly ? null : (
          <>
            <GeminiMockBadge vm={vm} compact />
            <SupplierBadge
              vm={vm}
              compact
              showUntagged={Boolean(actions.openSupplierTag)}
              onClick={
                actions.openSupplierTag
                  ? () => actions.openSupplierTag?.(vm)
                  : undefined
              }
            />
          </>
        )}
      </div>
      <div className='ve-banner' data-state={state}>
        <StateMark state={state} />
        <span className='min-w-0 flex-1'>
          {VM_STATES[state].label}
          {reason === VM_STATES[state].label ? '，正在参与调度' : `：${reason}`}
          {detail && detail !== '无限制' && !reason.includes(detail) ? (
            <small>{detail}</small>
          ) : null}
        </span>
        <KernelTag vm={vm} />
        {actionInFoot ||
        action.kind === 'switch' ||
        action.kind === 'occupancy' ? null : (
          <SlotActionButton vm={vm} action={action} onOpen={onOpen} />
        )}
      </div>
      <div className='mt-2 flex flex-wrap items-center gap-1.5 empty:hidden'>
        {vm.auto_stop?.state === 'pending' ||
        vm.auto_stop?.state === 'completed' ? (
          <AutoStopBadge
            vmId={vm.id}
            isGemini={Boolean(vm.gemini)}
            autoStop={vm.auto_stop}
            canCancel={canRecover}
          />
        ) : null}
        <HealthScopePills
          vm={vm}
          now={now}
          canRecover={canRecover}
          canUnban={!readOnly && perms.admin}
        />
      </div>
    </>
  )
}

export function VmDrawerBody({
  vm,
  now,
  section,
  lead,
}: {
  vm: Vm
  now: number
  /** 打开后直接停在这一段。 */
  section?: SlotSection
  /** 手机面板跟着正文一起滚动的开头；传了就把额度提到健康前面。 */
  lead?: ReactNode
}) {
  // 只读视图只看额度、平台诊断和成本，其余各段都是运维信息和写操作。
  const readOnly = useVmActions().readOnly === true
  const ref = useRef<HTMLDivElement>(null)
  useEffect(() => {
    if (section)
      ref.current
        ?.querySelector(`[data-section="${section}"]`)
        ?.scrollIntoView({ block: 'start' })
  }, [section])
  return (
    <div ref={ref} className='ve-body'>
      {lead}
      {readOnly || lead ? null : <HealthSection vm={vm} />}
      <QuotaSection vm={vm} now={now} />
      {!readOnly && lead ? <HealthSection vm={vm} /> : null}
      {vm.gemini ? (
        <GeminiSection vm={vm} now={now} />
      ) : vm.siwc ? null : isCodexVm(vm) ? (
        <OpenAiSection vm={vm} now={now} />
      ) : (
        <ClaudeSection vm={vm} now={now} />
      )}
      {readOnly ? (
        <CostSection vm={vm} />
      ) : (
        <>
          <LoadSection vm={vm} />
          <ProxySection vm={vm} />
          <CostSection vm={vm} />
          <AccountSection vm={vm} now={now} />
          <ActionsSection vm={vm} />
        </>
      )}
    </div>
  )
}

function VmDrawerFoot({ vm }: { vm: Vm }) {
  const actions = useVmActions()
  const perms = useVmPerms(actions.perms)
  if (actions.readOnly === true) return null
  const items = slotMenuGroups(vm, actions, perms).flat()
  const refresh = items.find((item) => item.key === 'refresh')
  const test = items.find((item) => item.key === 'test')
  return (
    <footer className='ve-foot'>
      <span className='me-auto flex items-center gap-2 text-[13px]'>
        <SchedulableSwitch {...vmSchedulableProps(vm)} />
        {vmListState(vm) === 'unavailable' ? '未参与调度' : '参与调度'}
      </span>
      {refresh ? (
        <Button
          type='button'
          size='sm'
          variant='outline'
          disabled={refresh.disabled}
          loading={actions.refreshingId === vm.id}
          title={refresh.title}
          onClick={(e) => refresh.run(e.currentTarget)}
        >
          {refresh.label}
        </Button>
      ) : null}
      {test ? (
        <Button
          type='button'
          size='sm'
          onClick={(e) => test.run(e.currentTarget)}
        >
          {test.label}
        </Button>
      ) : null}
    </footer>
  )
}

/** 右侧单槽运维抽屉，简明巡检和详细运维共用。 */
export function VmDrawer({
  vm,
  section,
  order,
  onOpen,
  onClose,
}: {
  vm: Vm | null
  section?: SlotSection
  /** 当前列表里看得见的顺序，用来翻上一台、下一台。 */
  order: string[]
  onOpen: (id: string, section?: SlotSection) => void
  onClose: () => void
}) {
  const now = useNow()
  // 关闭动画期间还要画着最后那台，否则抽屉会先变空再滑走。
  const [last, setLast] = useState(vm)
  if (vm && vm !== last) setLast(vm)
  const shown = vm ?? last
  const contentRef = useRef<HTMLDivElement>(null)
  const guard = useCloseGuard((open) => {
    if (!open) onClose()
  })
  const busy = useWriteBusy()
  const at = shown ? order.indexOf(shown.id) : -1
  const step = (to: number) => {
    const id = order[to]
    if (id == null || busy('切换')) return
    onOpen(id)
    document
      .querySelector(`[data-vm-row="${CSS.escape(id)}"]`)
      ?.scrollIntoView({ block: 'nearest' })
  }
  return (
    <Sheet open={vm != null} onOpenChange={guard}>
      <SheetContent
        ref={contentRef}
        className='vm-ed ve-drawer sm:max-w-none'
        // 第一个可聚焦元素是「上一台」，打开就聚焦它容易误触；聚焦抽屉本身。
        onOpenAutoFocus={(e) => {
          e.preventDefault()
          contentRef.current?.focus()
        }}
        onCloseAutoFocus={(e) => {
          e.preventDefault()
          if (!shown) return
          vmOpenButton(shown.id)?.focus({ preventScroll: true })
        }}
      >
        {shown ? (
          <>
            <header>
              <div className='flex items-center gap-2.5'>
                <PlatformMark vm={shown} />
                <SheetTitle className='ve-ell flex-1 text-[18px]'>
                  {slotListName(shown)}
                </SheetTitle>
                <Button
                  type='button'
                  size='icon'
                  variant='ghost'
                  className='size-7'
                  aria-label='上一台'
                  disabled={at <= 0}
                  onClick={() => step(at - 1)}
                >
                  <ChevronUp />
                </Button>
                <Button
                  type='button'
                  size='icon'
                  variant='ghost'
                  className='size-7'
                  aria-label='下一台'
                  disabled={at < 0 || at >= order.length - 1}
                  onClick={() => step(at + 1)}
                >
                  <ChevronDown />
                </Button>
              </div>
              <SheetDescription className='sr-only'>
                {shown.id} 的状态、额度、调度和全部操作
              </SheetDescription>
              {/* 每台单独挂载，进行中的状态不带到下一台；翻页按钮留在外面，焦点不丢。 */}
              <VmDrawerHead
                key={shown.id}
                vm={shown}
                now={now}
                onOpen={(next, to) => onOpen(next.id, to)}
              />
            </header>
            <Fragment key={shown.id}>
              <VmDrawerBody vm={shown} now={now} section={section} />
              <VmDrawerFoot vm={shown} />
            </Fragment>
          </>
        ) : null}
      </SheetContent>
    </Sheet>
  )
}
