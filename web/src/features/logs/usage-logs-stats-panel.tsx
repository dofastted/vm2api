import { memo } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { UsageLogFilters } from '@/types/panel-usage-logs'
import { BarChart3 } from 'lucide-react'
import { formatCurrency, formatTokenAmount } from '@/lib/usage-format'
import { cn } from '@/lib/utils'
import { Skeleton } from '@/components/ui/skeleton'
import { usageLogsSummaryQueryOptions } from './queries'

function Tile({
  label,
  value,
  rows,
}: {
  label: string
  value: string
  rows?: [string, string][]
}) {
  return (
    <div className='min-w-0 rounded-lg border border-border/50 bg-card/20 p-3 sm:p-4'>
      <div className='mb-1 truncate text-xs text-muted-foreground sm:text-sm'>
        {label}
      </div>
      <div className='truncate font-mono text-lg font-semibold tabular-nums sm:text-2xl'>
        {value}
      </div>
      {rows ? (
        <div className='mt-2 space-y-1 text-xs text-muted-foreground'>
          {rows.map(([k, v]) => (
            <div key={k} className='flex justify-between gap-2'>
              <span className='shrink-0'>{k}:</span>
              <span className='truncate font-mono tabular-nums'>{v}</span>
            </div>
          ))}
        </div>
      ) : null}
    </div>
  )
}

/**
 * 当前筛选下的聚合（hub `UsageLogsStatsPanel`）。屏蔽非 auth 类或钻取错误类时
 * 后端只聚合最近 5000 条命中行，所以文案不宣称「全部」。
 */
export const UsageLogsStatsPanel = memo(function UsageLogsStatsPanel({
  filters,
}: {
  filters: UsageLogFilters
}) {
  const { data, isLoading, error, isPlaceholderData } = useQuery(
    usageLogsSummaryQueryOptions(filters)
  )
  return (
    <div className='relative overflow-hidden rounded-xl border border-border/50 bg-card/30 backdrop-blur-sm transition-all duration-200 hover:border-border'>
      <div className='pointer-events-none absolute inset-0 bg-gradient-to-br from-white/[0.02] to-transparent' />
      <div className='relative'>
        <div className='flex items-center gap-3 border-b border-border/30 px-4 py-3'>
          <div className='flex h-8 w-8 shrink-0 items-center justify-center rounded-lg bg-muted text-muted-foreground'>
            <BarChart3 className='h-4 w-4' />
          </div>
          <div className='space-y-1'>
            <div className='text-sm leading-none font-semibold text-foreground'>
              统计汇总
            </div>
            <p className='hidden text-xs leading-relaxed text-muted-foreground sm:block'>
              当前筛选条件下的聚合统计
            </p>
          </div>
        </div>
        <div className='px-3 py-3 sm:px-4 sm:py-4'>
          {isLoading ? (
            <div className='grid grid-cols-2 gap-2.5 sm:gap-4 md:grid-cols-4'>
              {[0, 1, 2, 3].map((i) => (
                <div
                  key={i}
                  className='space-y-2 rounded-lg border border-border/50 bg-card/20 p-3 sm:p-4'
                >
                  <Skeleton className='h-4 w-20 sm:w-24' />
                  <Skeleton className='h-7 w-24 sm:h-8 sm:w-32' />
                </div>
              ))}
            </div>
          ) : error || !data ? (
            <div className='py-4 text-center text-destructive'>
              {error instanceof Error ? error.message : '加载失败'}
            </div>
          ) : (
            <div
              data-placeholder={isPlaceholderData ? 'true' : undefined}
              className={cn(
                'grid grid-cols-2 gap-2.5 sm:gap-4 md:grid-cols-4',
                isPlaceholderData &&
                  'opacity-60 transition-opacity duration-150 motion-reduce:transition-none'
              )}
            >
              <Tile
                label='总请求数'
                value={data.totalRequests.toLocaleString()}
                rows={[
                  ['成功', data.successRequests.toLocaleString()],
                  ['失败', data.errorRequests.toLocaleString()],
                ]}
              />
              <Tile
                label='总消耗金额'
                value={formatCurrency(data.totalActualCost)}
                rows={[['官方价', formatCurrency(data.totalCost)]]}
              />
              <Tile
                label='总 Token 数'
                value={formatTokenAmount(data.totalTokens)}
                rows={[
                  ['输入', formatTokenAmount(data.totalInputTokens)],
                  ['输出', formatTokenAmount(data.totalOutputTokens)],
                ]}
              />
              <Tile
                label='缓存 Token'
                value={formatTokenAmount(
                  data.totalCacheCreationTokens + data.totalCacheReadTokens
                )}
                rows={[
                  ['写入', formatTokenAmount(data.totalCacheCreationTokens)],
                  ['读取', formatTokenAmount(data.totalCacheReadTokens)],
                ]}
              />
            </div>
          )}
        </div>
      </div>
    </div>
  )
})
