import { useMemo } from 'react'
import { useQuery } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { VIEW_DESCRIPTIONS, VIEW_TITLES } from '@/config/nav'
import type { OpsWindow } from '@/types/panel-overview'
import type { Vm } from '@/types/panel-vm'
import {
  Activity,
  ChevronRight,
  Gauge,
  Server,
  ShieldCheck,
} from 'lucide-react'
import { fmtNum, pct } from '@/lib/format'
import {
  MAIN_POOL_LABELS,
  MAIN_POOL_ORDER,
  accountUsable,
  healthScore,
  mainPoolCounts,
  vmBuckets,
  vmRunning,
} from '@/lib/vm-status'
import { cacheHitPct } from '@/lib/vm-usage'
import { useNow } from '@/hooks/use-now'
import { Card, CardContent } from '@/components/ui/card'
import { PageHeader } from '@/components/page-header'
import { QueryGate } from '@/components/query-gate'
import { meQueryOptions } from '@/features/auth/queries'
import { geminiInventoryOptions } from '@/features/import/gemini-operations'
import { JumpBar } from '@/features/mobile/jump-bar'
import { ErrorCollectionSummary } from '@/features/overview/error-collection-summary'
import {
  HealthBar,
  HealthDonut,
  HealthLegend,
} from '@/features/overview/health-gauge'
import { HostColumn } from '@/features/overview/host-column'
import { KpiCard } from '@/features/overview/kpi-card'
import { OverviewSkeleton } from '@/features/overview/overview-skeleton'
import { PoolQuota } from '@/features/overview/pool-quota'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { TrafficOps } from '@/features/overview/traffic-ops'
import { geminiSlot } from '@/features/vm/gemini-slot'

type AlertTone = 'caution' | 'warn' | 'bad'
type AlertTarget = '/import' | '/logs' | '/vm'

const EMPTY_VMS: Vm[] = []
const kpiSub = (text: React.ReactNode) => (
  <small className='ml-1 text-[13px] font-medium text-muted-foreground'>
    {text}
  </small>
)

const JUMPS = [
  { id: 'jump-ov-health', label: '健康' },
  { id: 'jump-ov-quota', label: '额度' },
  { id: 'jump-ov-traffic', label: '服务质量' },
  { id: 'jump-ov-errors', label: '错误' },
]

export function OverviewPage() {
  const dash = useQuery(dashboardQueryOptions())
  const me = useQuery(meQueryOptions())
  const isAdmin = me.data?.role === 'admin'
  const gemini = useQuery({
    ...geminiInventoryOptions(),
    enabled: isAdmin,
    // 总览页只需与 dashboard 一致的 staleTime 驱动，无需 1.5s/5s 高频轮询。
    refetchInterval: false,
  })
  const d = dash.data || {}
  const vms: Vm[] = d.vms ?? EMPTY_VMS
  const summary = (d.summary || {}) as Record<string, unknown>
  const gstat = (d.gateway_stats || {}) as Record<string, unknown>
  const { running, withToken } = useMemo(() => {
    let running = 0
    let withToken = 0
    for (const v of vms) {
      if (vmRunning(v)) running += 1
      if (v.has_token) withToken += 1
    }
    return { running, withToken }
  }, [vms])
  const available = vms.filter((v) => v.has_token && accountUsable(v)).length
  const tokensIn = Number(summary.tokens_in ?? 0)
  const tokensOut = Number(summary.tokens_out ?? 0)
  const reqs = Number(summary.requests ?? 0)
  const peak5 = pct(summary.peak_5h)
  const errs = Number(gstat.errors || 0)
  const buckets = vmBuckets(vms)
  const geminiSlots: Vm[] =
    isAdmin && gemini.data?.available
      ? gemini.data.environments.map((environment) =>
          geminiSlot(environment, gemini.data)
        )
      : EMPTY_VMS
  const poolCounts = mainPoolCounts([...vms, ...geminiSlots])
  const now = useNow()
  const score = healthScore(vms)
  const fableCool = vms.filter(
    (v) => v.fable_cooldown_until && Number(v.fable_cooldown_until) > now
  ).length
  const cachePct =
    summary.cache_hit_rate != null
      ? Number(summary.cache_hit_rate) * 100
      : cacheHitPct(
          tokensIn,
          summary.cache_read_tokens,
          summary.cache_creation_tokens
        )

  // `/api/panel/dashboard` 已返回近 1 小时 `ops` 与 `muted_error_classes`，避免重复拉取 `/request-logs/stats`。
  const ops: OpsWindow | undefined = d.ops
  const serverMuted = d.muted_error_classes

  const alerts: {
    t: string
    to: AlertTarget
    tone: AlertTone
  }[] = []
  if (available === 0 && withToken)
    alerts.push({ t: '无可用账号', to: '/import', tone: 'bad' })
  if (vms.length > 0 && withToken === 0)
    alerts.push({ t: '无凭证', to: '/import', tone: 'bad' })
  if (fableCool > 0)
    alerts.push({
      t: `Fable 冷却 ${fableCool}`,
      to: '/vm',
      tone: 'caution',
    })
  if (errs > 0) alerts.push({ t: `错误 ${errs}`, to: '/logs', tone: 'bad' })

  return (
    <PageHeader
      title={VIEW_TITLES.overview}
      description={VIEW_DESCRIPTIONS.overview}
    >
      <QueryGate
        loading={dash.isLoading}
        error={dash.error || (d.error ? new Error(d.error) : null)}
        onRetry={() => void dash.refetch()}
        skeleton={<OverviewSkeleton />}
      >
        <JumpBar items={JUMPS} />
        <div className='space-y-3'>
          <Card id='jump-ov-health' className='shadow-none'>
            <CardContent className='flex flex-wrap items-center gap-6 pt-6'>
              <HealthDonut score={score} label='健康' />
              <div className='min-w-[min(100%,15rem)] flex-1 space-y-2.5'>
                <HealthBar buckets={buckets} total={vms.length} />
                <HealthLegend buckets={buckets} />
                <div
                  className='flex flex-wrap items-center gap-2 text-[11.5px] text-muted-foreground'
                  aria-label='三主池二态汇总'
                >
                  {MAIN_POOL_ORDER.map((pool) => {
                    const pc = poolCounts[pool]
                    return (
                      <span
                        key={pool}
                        className='inline-flex items-center gap-1.5 rounded-md border bg-muted/30 px-2 py-0.5 tabular-nums'
                      >
                        <span className='font-medium text-foreground'>
                          {MAIN_POOL_LABELS[pool]}
                        </span>
                        <span className='text-[color:var(--status-ok)]'>
                          可用 {pc.available}
                          {pc.restricted > 0
                            ? `（含受限 ${pc.restricted}）`
                            : ''}
                        </span>
                        <span>·</span>
                        <span>不可用 {pc.unavailable}</span>
                      </span>
                    )
                  })}
                </div>
                <div className='flex flex-wrap items-center gap-2'>
                  <span className='inline-flex items-center gap-1.5 rounded-full border bg-card px-3 py-1.5 text-[11.5px] text-muted-foreground'>
                    <span
                      className='block size-1.5 rounded-full'
                      style={{
                        background: summary.active_vm
                          ? 'var(--status-ok)'
                          : 'var(--status-none)',
                      }}
                    />
                    活跃{' '}
                    <span className='font-medium text-foreground'>
                      {String(summary.active_vm || '未指定')}
                    </span>
                  </span>
                  {alerts.map((a) => (
                    <Link
                      key={a.t}
                      to={a.to}
                      search={a.to === '/logs' ? { kind: 'error' } : undefined}
                      className='inline-flex items-center gap-1 rounded-full border px-2.5 py-1.5 text-xs font-medium transition-opacity hover:opacity-80 max-md:min-h-11 max-md:px-4'
                      style={{
                        color: `var(--status-${a.tone})`,
                        backgroundColor: `var(--status-${a.tone}-bg)`,
                        borderColor: `var(--status-${a.tone})`,
                      }}
                    >
                      {a.t}
                      <ChevronRight className='size-3 opacity-70' aria-hidden />
                    </Link>
                  ))}
                </div>
              </div>
              <HostColumn host={d.host} />
            </CardContent>
          </Card>

          <div id='jump-ov-quota'>
            <PoolQuota vms={vms} />
          </div>

          <div className='grid grid-cols-2 gap-3 max-[359px]:grid-cols-1 xl:grid-cols-4'>
            <KpiCard
              icon={ShieldCheck}
              label='可用账号'
              value={
                <>
                  {available}
                  {kpiSub(`/ ${withToken}`)}
                </>
              }
              hint='分母：有凭证的账号'
              ringPct={withToken ? (available / withToken) * 100 : 0}
              tone='good'
            />
            <KpiCard
              icon={Server}
              label='判定为运行的虚拟机'
              value={
                <>
                  {running}
                  {kpiSub(`/ ${vms.length}`)}
                </>
              }
              hint='分母：全部虚拟机'
              ringPct={vms.length ? (running / vms.length) * 100 : 0}
              tone='good'
            />
            <KpiCard
              icon={Gauge}
              label='5h 额度使用率'
              hint='取账号最高值'
              value={
                <>
                  {peak5.toFixed(0)}
                  {kpiSub('%')}
                </>
              }
              ringPct={peak5}
            />
            <KpiCard
              icon={Activity}
              label={`请求 · 缓存命中率 ${cachePct == null ? '—' : `${cachePct.toFixed(0)}%`}`}
              value={fmtNum(reqs)}
              hint={`输入 ${fmtNum(tokensIn)} / 输出 ${fmtNum(tokensOut)} Token`}
              ringPct={cachePct}
              tone='good'
            />
          </div>

          <div id='jump-ov-traffic'>
            <TrafficOps ops={ops} showModels />
          </div>

          <div id='jump-ov-errors'>
            <ErrorCollectionSummary
              collection={ops?.error_collection}
              serverMuted={serverMuted}
            />
          </div>
        </div>
      </QueryGate>
    </PageHeader>
  )
}
