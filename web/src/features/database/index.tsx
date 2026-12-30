import { useMemo, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { VIEW_TITLES } from '@/config/nav'
import { opsSince } from '@/lib/ops-window'
import { PageHeader } from '@/components/page-header'
import { CardGridSkeleton, SectionSkeleton } from '@/components/page-skeletons'
import { QueryGate } from '@/components/query-gate'
import { logStatsQueryOptions } from '@/features/logs/queries'
import { PanelCard, StatCell } from '@/features/overview/panel-card'
import { DatabaseOverview } from './database-overview'
import {
  formatMetricBytes,
  formatMetricNumber,
  formatMetricTime,
} from './metrics'
import {
  PromptCacheMetricsPanel,
  type PromptCacheWindow,
} from './prompt-cache-metrics'
import {
  DATABASE_METRICS_REFETCH_MS,
  databaseMetricsQueryOptions,
} from './queries'
import { UsageCacheMetricsPanel } from './usage-cache-metrics'

function DatabasePageSkeleton() {
  return (
    <div className='space-y-3'>
      <CardGridSkeleton
        cards={6}
        className='grid-cols-2 sm:grid-cols-3 xl:grid-cols-6'
      />
      <SectionSkeleton rows={4} />
      <SectionSkeleton rows={5} showActions />
    </div>
  )
}

export function DatabasePage() {
  const [window, setWindow] = useState<PromptCacheWindow>('1h')
  const since = useMemo(() => opsSince(window), [window])
  const metrics = useQuery(databaseMetricsQueryOptions())
  const prompt = useQuery(
    logStatsQueryOptions(since, DATABASE_METRICS_REFETCH_MS)
  )

  return (
    <PageHeader title={VIEW_TITLES.database}>
      <QueryGate
        loading={metrics.isLoading}
        error={metrics.error}
        onRetry={() => void metrics.refetch()}
        skeleton={<DatabasePageSkeleton />}
      >
        {metrics.data ? (
          <div className='space-y-3'>
            <DatabaseOverview
              metrics={metrics.data.database}
              cache={metrics.data.cache}
              sampledAt={metrics.data.sampled_at}
            />
            {metrics.data.retention ? (
              <PanelCard
                title='日志分层与清理水位'
                meta={
                  typeof metrics.data.retention.last_run?.ran_at === 'string'
                    ? `最近清理 ${formatMetricTime(metrics.data.retention.last_run.ran_at)}`
                    : '10 分钟定时清理'
                }
              >
                <div className='grid grid-cols-2 gap-px bg-border/60 sm:grid-cols-4'>
                  <StatCell
                    label='热日志已清理至'
                    value={formatMetricTime(
                      metrics.data.retention.pruned_through
                    )}
                    hint='usage_logs_pruned_through'
                  />
                  <StatCell
                    label='冷归档已清洗至'
                    value={formatMetricTime(
                      metrics.data.retention.compacted_through
                    )}
                    hint='usage_logs_compacted_through'
                  />
                  <StatCell
                    label='最近清洗入冷表'
                    value={formatMetricNumber(
                      Number(
                        metrics.data.retention.last_run
                          ?.archive_compacted_rows ?? 0
                      )
                    )}
                    hint={`裁剪 ${formatMetricNumber(Number(metrics.data.retention.last_run?.archive_trimmed ?? 0))} · 过期 ${formatMetricNumber(Number(metrics.data.retention.last_run?.archive_expired ?? 0))}`}
                  />
                  <StatCell
                    label='计费幂等键清理'
                    value={formatMetricNumber(
                      Number(
                        metrics.data.retention.last_run?.billing_ops_pruned ?? 0
                      )
                    )}
                    hint='billing_applied_ops (>30d)'
                  />
                </div>
                {metrics.data.retention.tables?.length ? (
                  <div className='grid grid-cols-2 gap-x-5 gap-y-2.5 border-t px-4 py-3 sm:grid-cols-4'>
                    {metrics.data.retention.tables.map((t) => (
                      <div key={t.table_name} className='min-w-0'>
                        <div className='truncate font-mono text-[11px] text-muted-foreground'>
                          {t.table_name}
                        </div>
                        <div className='mt-0.5 truncate text-xs font-medium tabular-nums'>
                          {formatMetricBytes(t.total_bytes)} · 约{' '}
                          {formatMetricNumber(t.est_rows ?? 0)} 行
                        </div>
                      </div>
                    ))}
                  </div>
                ) : null}
              </PanelCard>
            ) : null}
            <UsageCacheMetricsPanel metrics={metrics.data.usage_cache} />
            <PromptCacheMetricsPanel
              stats={prompt.data}
              loading={prompt.isLoading}
              error={prompt.error}
              retrying={prompt.isFetching}
              onRetry={() => void prompt.refetch()}
              window={window}
              onWindowChange={setWindow}
            />
          </div>
        ) : null}
      </QueryGate>
    </PageHeader>
  )
}
