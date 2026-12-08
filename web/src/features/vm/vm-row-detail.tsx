import { useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { UsageAccountRow } from '@/types/panel-usage'
import type { Vm } from '@/types/panel-vm'
import { ExternalLink } from 'lucide-react'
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
import { slotCodeOf, slotRawEmail } from '@/lib/vm-kind'
import { credentialStatus, poolStatus } from '@/lib/vm-status'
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
import {
  classifyGeoSource,
  formatGeminiGeoLocation,
  formatGeminiPlatform,
  shortFingerprintValue,
} from '@/features/import/gemini-identity-section'
import { AutoStopBadge } from './auto-stop-badge'
import { CredentialLifecycleStrip } from './credential-lifecycle-panel'
import { GeminiRowDetailQuota } from './gemini-account-quota'
import { vmHealthQueryOptions, type VmHealthRange } from './queries'
import { riskFg } from './usage-meter'
import {
  ClaudeQuotaObservations,
  VmQuotaActions,
  WindowBar,
} from './usage-windows'
import type { VmPageTheme } from './vm-page-theme'
import { useVmPerms } from './vm-perms'
import { vmWindows } from './vm-rack-model'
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
  const slots = range === '7d' ? 84 : 48
  const slotMin = q.data?.slot_min ?? (range === '7d' ? 120 : 30)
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
          <HealthAxis range={range} />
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

function WindowsCard({
  vm,
  now,
  theme = 'default',
}: {
  vm: Vm
  now: number
  theme?: VmPageTheme
}) {
  const hasToken = Boolean(vm.has_token)
  const windows = vmWindows(vm)
  const geminiGroups =
    vm.gemini?.auth_method === 'oauth'
      ? (vm.gemini.account?.quota_groups ?? [])
      : []
  return (
    <section className={CARD} aria-label='用量窗口明细'>
      <div className={CARD_HEAD}>
        <span>用量窗口</span>
        <span className={CARD_NOTE}>
          {vm.gemini?.auth_method === 'api_key'
            ? 'API Key 按量计费'
            : '竖线 = 时间进度 · 节奏 = 用量% ÷ 时间%'}
        </span>
      </div>
      {vm.gemini?.auth_method === 'api_key' ? (
        <p className='text-xs text-muted-foreground'>
          Gemini API Key 不提供 Antigravity
          订阅额度窗口，费用与请求统计见右侧成本卡。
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
          {vm.gemini ? (
            <GeminiRowDetailQuota vm={vm} now={now} theme={theme} />
          ) : null}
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
    {
      label: '5H',
      req: Number(acc.window_5h_requests ?? 0) || null,
      tokens: ledger[0].tokens,
      cost: ledger[0].cost,
    },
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

const DETAIL_VAL =
  'mt-0.5 block truncate font-mono text-xs font-medium text-foreground tabular-nums'

function geminiTelemetrySummary(env: NonNullable<Vm['gemini']>) {
  const effective =
    typeof env.effective_telemetry_enabled === 'boolean'
      ? env.effective_telemetry_enabled
      : null
  const overrideLabel =
    env.telemetry_enabled === true
      ? '手动开启'
      : env.telemetry_enabled === false
        ? '手动关闭'
        : '跟随全局'
  const stateLabel =
    effective === true ? '开' : effective === false ? '关' : '未上报'
  return { effective, overrideLabel, stateLabel }
}

function GeminiComputerProfileSection({ vm }: { vm: Vm }) {
  const env = vm.gemini
  if (!env) return null
  const profile = env.computer_profile ?? null
  const device = profile?.device ?? null
  const egress = profile?.egress ?? null
  const geo = egress?.geo ?? null
  const accountProfile = profile?.account ?? null
  const telemetry = geminiTelemetrySummary(env)

  const platformLabel = profile
    ? `${formatGeminiPlatform(profile.platform)}${
        typeof profile.fingerprint_rev === 'number'
          ? ` · v${profile.fingerprint_rev}`
          : ''
      }`
    : null

  const requestIp = String(egress?.request_ip_address || '').trim()
  const boundIp = String(egress?.bound_ip || '').trim()
  const primaryIp =
    requestIp || boundIp || String(vm.proxy?.geo?.ip || '').trim()
  const diffBoundIp =
    boundIp && primaryIp && boundIp !== primaryIp ? boundIp : null

  const geoText = formatGeminiGeoLocation(geo)
  const geoSource =
    classifyGeoSource(geo?.source) ??
    (geo && (geo.city || geo.region || geo.country || geo.iso3166)
      ? ({ kind: 'measured', label: '实测' } as const)
      : null)
  const timezone = String(geo?.timezone || device?.timezone || '').trim() || '—'

  const principalEmail =
    String(accountProfile?.principal_email || '').trim() ||
    slotRawEmail(vm) ||
    '—'
  const oauthClientId = String(accountProfile?.oauth_client_id || '').trim()
  const oauthClientShort = oauthClientId
    ? shortFingerprintValue(oauthClientId, 8, 6)
    : '—'
  const tosLabel =
    accountProfile?.tos_accepted === true
      ? '已接受'
      : accountProfile?.tos_accepted === false
        ? '未接受'
        : '未上报'

  const installationId = String(device?.installation_id || '').trim()
  const deviceFingerprint = String(device?.device_fingerprint || '').trim()

  return (
    <section
      className={cn(CARD, 'mt-3')}
      aria-label='原生电脑画像与 Clearcut 遥测'
    >
      <div className={CARD_HEAD}>
        <span className='flex flex-wrap items-center gap-2'>
          <span>原生电脑画像与遥测</span>
          {platformLabel ? (
            <span className='rounded-[3px] border border-border/60 bg-muted/50 px-1.5 py-0.5 font-mono text-[10.5px] font-medium text-foreground'>
              {platformLabel}
            </span>
          ) : null}
          <span
            className={cn(
              'rounded-[3px] px-1.5 py-0.5 text-[10.5px] font-medium',
              telemetry.effective === true
                ? 'bg-[color:var(--status-ok-bg)] text-[color:var(--status-ok)]'
                : telemetry.effective === false
                  ? 'bg-muted text-muted-foreground'
                  : 'border border-dashed border-border/70 text-[color:var(--text-tertiary)]'
            )}
          >
            遥测{telemetry.stateLabel}
          </span>
        </span>
        <span className={CARD_NOTE}>
          Clearcut 策略：{telemetry.overrideLabel}
        </span>
      </div>

      {!profile ? (
        <div className='space-y-2'>
          <p className='text-xs text-muted-foreground'>
            尚未生成原生电脑画像（可在导入页重置硬件指纹生成）
          </p>
          <dl className='grid gap-x-4 gap-y-2 border-t border-[color:var(--hairline)] pt-2.5 sm:grid-cols-3'>
            <div className='min-w-0'>
              <dt className={KV_LABEL}>Clearcut 遥测</dt>
              <dd className={DETAIL_VAL}>
                {telemetry.stateLabel}（{telemetry.overrideLabel}）
              </dd>
            </div>
            <div className='min-w-0'>
              <dt className={KV_LABEL}>主账号邮箱</dt>
              <dd className={DETAIL_VAL} title={principalEmail}>
                {principalEmail}
              </dd>
            </div>
          </dl>
        </div>
      ) : (
        <div className='space-y-2.5'>
          <dl className='grid grid-cols-2 gap-x-4 gap-y-2 sm:grid-cols-3 lg:grid-cols-6'>
            <div className='min-w-0'>
              <dt className={KV_LABEL}>平台与指纹版本</dt>
              <dd className={DETAIL_VAL}>{platformLabel}</dd>
            </div>
            <div className='min-w-0'>
              <dt className={KV_LABEL}>主机名</dt>
              <dd className={DETAIL_VAL} title={device?.hostname || undefined}>
                {device?.hostname || '—'}
              </dd>
            </div>
            <div className='min-w-0'>
              <dt className={KV_LABEL}>MAC 地址</dt>
              <dd
                className={DETAIL_VAL}
                title={device?.mac_address || undefined}
              >
                {device?.mac_address || '—'}
              </dd>
            </div>
            <div className='min-w-0'>
              <dt className={KV_LABEL}>Installation ID</dt>
              <dd className={DETAIL_VAL} title={installationId || undefined}>
                {shortFingerprintValue(installationId)}
              </dd>
            </div>
            <div className='min-w-0'>
              <dt className={KV_LABEL}>设备指纹</dt>
              <dd className={DETAIL_VAL} title={deviceFingerprint || undefined}>
                {shortFingerprintValue(deviceFingerprint)}
              </dd>
            </div>
            <div className='min-w-0'>
              <dt className={KV_LABEL}>机型画像</dt>
              <dd
                className={DETAIL_VAL}
                title={device?.source_profile || undefined}
              >
                {device?.source_profile || '—'}
              </dd>
            </div>
          </dl>

          <dl className='grid grid-cols-1 gap-x-4 gap-y-2 border-t border-[color:var(--hairline)] pt-2.5 sm:grid-cols-3'>
            <div className='min-w-0'>
              <dt className={KV_LABEL}>出口 IP</dt>
              <dd className={DETAIL_VAL} title={primaryIp || undefined}>
                {primaryIp || '—'}
                {diffBoundIp ? (
                  <span className='ml-1.5 font-sans text-[11px] font-normal text-muted-foreground'>
                    绑定 {diffBoundIp}
                  </span>
                ) : null}
              </dd>
            </div>
            <div className='min-w-0'>
              <dt className='flex items-center gap-1.5 text-[11px] text-muted-foreground'>
                <span>地理地址</span>
                {geoSource ? (
                  <span
                    className={cn(
                      'rounded-[3px] px-1 text-[10px] leading-[1.4] font-medium',
                      geoSource.kind === 'measured'
                        ? 'bg-[color:var(--status-ok-bg)] text-[color:var(--status-ok)]'
                        : geoSource.kind === 'explicit'
                          ? 'bg-muted text-foreground'
                          : 'border border-dashed border-border/70 text-muted-foreground'
                    )}
                  >
                    {geoSource.label}
                  </span>
                ) : null}
              </dt>
              <dd
                className='mt-0.5 block truncate text-xs font-medium text-foreground'
                title={geoText}
              >
                {geoText}
              </dd>
            </div>
            <div className='min-w-0'>
              <dt className={KV_LABEL}>时区</dt>
              <dd className={DETAIL_VAL} title={timezone}>
                {timezone}
              </dd>
            </div>
          </dl>

          <dl className='grid grid-cols-2 gap-x-4 gap-y-2 border-t border-[color:var(--hairline)] pt-2.5 sm:grid-cols-4'>
            <div className='min-w-0'>
              <dt className={KV_LABEL}>Clearcut 遥测</dt>
              <dd className='mt-0.5 block truncate text-xs font-medium text-foreground'>
                <span
                  className={cn(
                    telemetry.effective === true
                      ? 'text-[color:var(--status-ok)]'
                      : telemetry.effective === false
                        ? 'text-muted-foreground'
                        : 'text-[color:var(--text-tertiary)]'
                  )}
                >
                  {telemetry.stateLabel}
                </span>
                <span className='ml-1 text-[11px] font-normal text-muted-foreground'>
                  · {telemetry.overrideLabel}
                </span>
              </dd>
            </div>
            <div className='min-w-0'>
              <dt className={KV_LABEL}>主账号邮箱</dt>
              <dd
                className='mt-0.5 block truncate text-xs font-medium text-foreground'
                title={principalEmail}
              >
                {principalEmail}
              </dd>
            </div>
            <div className='min-w-0'>
              <dt className={KV_LABEL}>OAuth Client ID</dt>
              <dd
                className={DETAIL_VAL}
                title={oauthClientId ? '已脱敏 OAuth Client ID' : undefined}
              >
                {oauthClientShort}
              </dd>
            </div>
            <div className='min-w-0'>
              <dt className={KV_LABEL}>ToS 状态</dt>
              <dd className='mt-0.5 block truncate text-xs font-medium text-foreground'>
                {tosLabel}
              </dd>
            </div>
          </dl>
        </div>
      )}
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

/** 列表行展开区：请求健康 / 用量窗口 / 成本（Gemini 附原生电脑画像与遥测）。 */
export function VmRowDetail({
  vm,
  accounts,
  now,
  onOpenDetail,
  id,
  theme = 'default',
}: {
  vm: Vm
  accounts?: UsageAccountRow[]
  now: number
  onOpenDetail: () => void
  id: string
  theme?: VmPageTheme
}) {
  const isOps = theme === 'ops'
  const perms = useVmPerms()
  return (
    <div
      id={id}
      role='region'
      aria-label={`${vm.id} 明细`}
      className={cn(
        'border-b py-3 pr-3 sm:pr-4',
        isOps
          ? 'border-border bg-[color:var(--ops-drawer-bg)] pl-3 sm:pl-4'
          : 'border-border/40 bg-muted/40 pl-3 sm:pl-12'
      )}
    >
      <div className='mb-2 flex flex-wrap items-center justify-between gap-2'>
        <RowDetailAccountStatus vm={vm} />
        <Button
          type='button'
          variant='link'
          size='sm'
          className='h-6 px-0 text-xs'
          onClick={onOpenDetail}
        >
          打开完整详情 →
        </Button>
      </div>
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
        <HealthCard vm={vm} />
        <WindowsCard vm={vm} now={now} theme={theme} />
        <CostCard vm={vm} accounts={accounts} />
      </div>
      {vm.gemini ? <GeminiComputerProfileSection vm={vm} /> : null}
    </div>
  )
}
