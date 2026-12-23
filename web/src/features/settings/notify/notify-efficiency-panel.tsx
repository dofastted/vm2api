import { Suspense, lazy } from 'react'
import type {
  NotifyEfficiencyPayload,
  NotifyOperationalSnapshot,
} from '@/types/panel-routing'
import { RefreshCw } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { StatusMark } from '@/components/status-mark'

const NotifyEfficiencyChart = lazy(() => import('./notify-efficiency-chart'))

type RangeKey = '24h' | '7d' | '30d'

type Props = {
  range: RangeKey
  onRangeChange: (next: RangeKey) => void
  efficiency: NotifyEfficiencyPayload | undefined
  isLoading: boolean
  isError: boolean
  errorMessage?: string
  onRetry: () => void
  snapshot: NotifyOperationalSnapshot | null | undefined
}

const DECISION_META: Record<string, { label: string; color: string }> = {
  suppressed_debounce: {
    label: '很快恢复，没有发',
    color: 'var(--status-none)',
  },
  suppressed_dedup: { label: '重复，没有发', color: 'var(--status-none)' },
  suppressed_cooldown: {
    label: '间隔太短，没有发',
    color: 'var(--status-warn)',
  },
  suppressed_quiet_hours: {
    label: '免打扰，没有发',
    color: 'var(--status-warn)',
  },
  merged: { label: '合并到一条', color: 'var(--status-caution)' },
  skipped_healthy: { label: '一切正常，没有发', color: 'var(--status-none)' },
  sent: { label: '已发送', color: 'var(--status-ok)' },
  failed: { label: '发送失败', color: 'var(--status-bad)' },
}

const PLATFORM_ROWS = [
  { key: 'anthropic', label: 'Anthropic' },
  { key: 'openai', label: 'OpenAI' },
  { key: 'google', label: 'Google' },
] as const

function fmtUsd(v: number | undefined): string {
  const n = Number(v || 0)
  return Number.isFinite(n) ? `$${n.toFixed(2)}` : '$0.00'
}

function NotifyEfficiencyChartPlaceholder({ label }: { label: string }) {
  return (
    <div
      role='status'
      aria-busy='true'
      aria-label={label}
      data-slot='skeleton'
      className='h-[252px] rounded-md bg-muted/50'
    />
  )
}

export function NotifyEfficiencyPanel({
  range,
  onRangeChange,
  efficiency,
  isLoading,
  isError,
  errorMessage,
  onRetry,
  snapshot,
}: Props) {
  const kpi = efficiency?.kpi
  const totalEvaluated = kpi?.total_evaluated ?? 0
  const byDecision = (efficiency?.by_decision || []).filter(
    (d) => d.count > 0 && d.decision !== 'sent'
  )

  const daily = snapshot?.periods?.daily
  const rpm = snapshot?.rpm
  const a400 = daily?.anthropic_400
  const a400Recent = snapshot?.anthropic_400_recent
  const nodes = snapshot?.servers?.nodes || []

  return (
    <div className='space-y-4'>
      {isError && (
        <div
          role='alert'
          className='flex flex-wrap items-center justify-between gap-2 rounded-lg border border-destructive/40 bg-destructive/5 px-3.5 py-2.5 text-xs text-destructive'
        >
          <span>发送情况没有读到：{errorMessage || '请稍后重试'}</span>
          <Button type='button' size='sm' variant='outline' onClick={onRetry}>
            <RefreshCw className='mr-1.5 h-3.5 w-3.5' />
            重试
          </Button>
        </div>
      )}

      <div className='grid gap-4 xl:grid-cols-12'>
        {/* Left: Trend Chart */}
        <Card className='xl:col-span-7'>
          <CardHeader className='flex flex-row flex-wrap items-center justify-between gap-2 pb-3'>
            <div>
              <CardTitle className='text-sm font-medium'>发送趋势</CardTitle>
            </div>
            <div
              className='inline-flex rounded-md border bg-muted/40 p-0.5'
              role='group'
              aria-label='统计时间'
            >
              {(['24h', '7d', '30d'] as const).map((r) => (
                <button
                  key={r}
                  type='button'
                  aria-pressed={range === r}
                  onClick={() => onRangeChange(r)}
                  className={`min-h-7 rounded-xs px-2.5 py-1 text-xs font-medium tabular-nums transition-colors focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring pointer-coarse:min-h-11 ${
                    range === r
                      ? 'bg-background text-foreground shadow-xs'
                      : 'text-muted-foreground hover:text-foreground'
                  }`}
                >
                  {r}
                </button>
              ))}
            </div>
          </CardHeader>
          <CardContent>
            {isLoading ? (
              <NotifyEfficiencyChartPlaceholder label='正在加载发送趋势' />
            ) : (
              <Suspense
                fallback={
                  <NotifyEfficiencyChartPlaceholder label='正在加载发送趋势' />
                }
              >
                <NotifyEfficiencyChart series={efficiency?.series || []} />
              </Suspense>
            )}
          </CardContent>
        </Card>

        {/* Right: Interception Breakdown */}
        <Card className='xl:col-span-5'>
          <CardHeader className='pb-3'>
            <CardTitle className='text-sm font-medium'>为什么没有发</CardTitle>
            <p className='mt-0.5 text-xs text-muted-foreground'>
              共检查{' '}
              <span className='font-medium text-foreground tabular-nums'>
                {totalEvaluated}
              </span>{' '}
              次
            </p>
          </CardHeader>
          <CardContent className='space-y-3'>
            {isLoading ? (
              <div
                role='status'
                aria-busy='true'
                aria-label='正在加载未发送原因'
                className='space-y-2.5'
              >
                {[1, 2, 3, 4].map((i) => (
                  <div
                    key={i}
                    data-slot='skeleton'
                    className='h-8 rounded bg-muted/50'
                  />
                ))}
              </div>
            ) : byDecision.length === 0 ? (
              <div className='rounded-md border border-dashed px-3 py-8 text-center text-xs text-muted-foreground'>
                这段时间没有
              </div>
            ) : (
              byDecision.map((row) => {
                const meta = DECISION_META[row.decision] || {
                  label: row.decision,
                  color: 'var(--status-none)',
                }
                const pct = Math.round(row.pct * 1000) / 10
                return (
                  <div key={row.decision} className='space-y-1'>
                    <div className='flex items-center justify-between text-xs'>
                      <span className='text-foreground'>{meta.label}</span>
                      <span className='text-muted-foreground tabular-nums'>
                        <strong className='font-medium text-foreground'>
                          {row.count}
                        </strong>{' '}
                        ({pct.toFixed(1)}%)
                      </span>
                    </div>
                    <div className='h-1.5 w-full overflow-hidden rounded-full bg-muted'>
                      <div
                        className='h-full rounded-full transition-all'
                        style={{
                          width: `${Math.min(100, Math.max(2, pct))}%`,
                          backgroundColor: meta.color,
                        }}
                      />
                    </div>
                  </div>
                )
              })
            )}
          </CardContent>
        </Card>
      </div>

      {/* Live Operational Snapshot Matrix */}
      <Card>
        <CardHeader className='pb-3'>
          <CardTitle className='text-sm font-medium'>当前状态</CardTitle>
        </CardHeader>
        <CardContent className='grid gap-4 lg:grid-cols-12'>
          {/* 3-Pool 2-State Account Matrix */}
          <div className='lg:col-span-6'>
            <div className='mb-2 text-xs font-medium text-muted-foreground'>
              账号
            </div>
            <div className='overflow-x-auto rounded-md border'>
              <table className='w-full text-xs'>
                <caption className='sr-only'>各厂牌账号</caption>
                <thead>
                  <tr className='border-b bg-muted/35 text-muted-foreground'>
                    <th
                      scope='col'
                      className='px-2.5 py-2 text-left font-medium'
                    >
                      厂牌
                    </th>
                    <th
                      scope='col'
                      className='px-2 py-2 text-right font-medium'
                    >
                      可用
                    </th>
                    <th
                      scope='col'
                      className='px-2 py-2 text-right font-medium'
                    >
                      不可用
                    </th>
                    <th
                      scope='col'
                      className='px-2 py-2 text-right font-medium'
                    >
                      今天被封
                    </th>
                    <th
                      scope='col'
                      className='px-2.5 py-2 text-right font-medium'
                    >
                      可恢复
                    </th>
                  </tr>
                </thead>
                <tbody className='divide-y tabular-nums'>
                  {PLATFORM_ROWS.map((row) => {
                    const p = snapshot?.platforms?.[row.key]
                    const available =
                      p?.available ?? (p?.valid ?? 0) + (p?.limited ?? 0)
                    const restricted = p?.restricted ?? p?.limited ?? 0
                    const unavailable = p?.unavailable ?? p?.invalid ?? 0
                    return (
                      <tr key={row.key}>
                        <td className='px-2.5 py-2 font-medium'>{row.label}</td>
                        <td
                          className='px-2 py-2 text-right font-medium'
                          style={{ color: 'var(--status-ok)' }}
                        >
                          {available}
                          {restricted > 0 ? (
                            <span className='ml-1 text-[10px] font-normal text-muted-foreground'>
                              (受限 {restricted})
                            </span>
                          ) : null}
                        </td>
                        <td
                          className='px-2 py-2 text-right'
                          style={{ color: 'var(--status-bad)' }}
                        >
                          {unavailable}
                        </td>
                        <td className='px-2 py-2 text-right text-muted-foreground'>
                          {p?.today_revoked ?? 0}
                        </td>
                        <td className='px-2.5 py-2 text-right text-muted-foreground'>
                          {p?.recoverable ?? 0}
                        </td>
                      </tr>
                    )
                  })}
                </tbody>
              </table>
            </div>
          </div>

          {/* Spend, RPM, Anthropic 400 Dual Metrics, and Servers */}
          <div className='grid gap-3 sm:grid-cols-2 lg:col-span-6'>
            <div className='rounded-md border p-3'>
              <div className='text-xs text-muted-foreground'>
                今天花费和每分钟请求
              </div>
              <div className='mt-1.5 flex items-baseline justify-between gap-2 tabular-nums'>
                <span className='text-base font-semibold'>
                  {fmtUsd(daily?.cost_total)}
                </span>
                <span className='text-xs text-muted-foreground'>
                  每分钟{' '}
                  <strong className='text-foreground'>{rpm?.total ?? 0}</strong>
                </span>
              </div>
              <div className='mt-1.5 text-[11px] text-muted-foreground tabular-nums'>
                Anthropic {fmtUsd(daily?.cost_by_platform?.anthropic)} · OpenAI{' '}
                {fmtUsd(daily?.cost_by_platform?.openai)} · Google{' '}
                {fmtUsd(daily?.cost_by_platform?.google)}
              </div>
            </div>

            <div className='rounded-md border p-3'>
              <div className='text-xs text-muted-foreground'>
                Anthropic 400 错误
              </div>
              <div className='mt-1.5 flex items-baseline justify-between gap-2 tabular-nums'>
                <span className='text-base font-semibold'>
                  {a400?.upstream_total ?? 0}
                  <span className='ml-1 text-[11px] font-normal text-muted-foreground'>
                    次
                  </span>
                </span>
                <span className='text-xs text-muted-foreground'>
                  审核记录{' '}
                  <strong className='text-foreground'>
                    {a400?.risk_audit ?? 0}
                  </strong>
                </span>
              </div>
              <div className='mt-1.5 text-[11px] text-muted-foreground tabular-nums'>
                最近 {a400Recent?.upstream_total ?? 0} · 今天全部错误{' '}
                {daily?.errors_total ?? 0} · 成功率{' '}
                {daily?.sla_pct == null ? '—' : `${daily.sla_pct.toFixed(1)}%`}
              </div>
            </div>

            <div className='rounded-md border p-3 sm:col-span-2'>
              <div className='mb-1.5 flex items-center justify-between text-xs text-muted-foreground'>
                <span>服务器 {nodes.length} 个</span>
                {snapshot?.servers?.offline_count ? (
                  <span style={{ color: 'var(--status-bad)' }}>
                    {snapshot.servers.offline_count} 离线
                  </span>
                ) : null}
              </div>
              {nodes.length === 0 ? (
                <div className='text-xs text-muted-foreground'>
                  还没有节点数据，点「立即检查」获取。
                </div>
              ) : (
                <div className='flex flex-wrap gap-2'>
                  {nodes.slice(0, 6).map((n) => (
                    <div
                      key={n.id}
                      className='inline-flex items-center gap-2 rounded-md border bg-muted/25 px-2.5 py-1 text-[11px] tabular-nums'
                    >
                      <StatusMark
                        tone={{
                          key: `node-${n.id}`,
                          cls: n.online === false ? 'bad' : 'ok',
                          text: n.name,
                        }}
                      />
                      <span className='text-muted-foreground'>
                        CPU {Math.round(n.cpu_pct)}% · 内存{' '}
                        {Math.round(n.mem_pct)}% · 磁盘{' '}
                        {Array.isArray(n.disks) && n.disks.length > 0
                          ? n.disks
                              .map((d) => `${d.mount} ${Math.round(d.pct)}%`)
                              .join(' · ')
                          : `${Math.round(n.disk_pct)}%`}
                      </span>
                    </div>
                  ))}
                </div>
              )}
            </div>
          </div>
        </CardContent>
      </Card>
    </div>
  )
}
