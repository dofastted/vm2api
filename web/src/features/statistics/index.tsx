import { useRef, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { VIEW_DESCRIPTIONS, VIEW_TITLES } from '@/config/nav'
import type { LeaderboardScope, StatsDimension } from '@/types/panel-statistics'
import { Activity, Clock, DollarSign, TrendingUp } from 'lucide-react'
import {
  BILLING_TIME_ZONE,
  formatCurrency,
  formatDuration,
} from '@/lib/usage-format'
import { Card, CardContent } from '@/components/ui/card'
import { Skeleton } from '@/components/ui/skeleton'
import { PageHeader } from '@/components/page-header'
import {
  CardGridSkeleton,
  ChartSkeleton,
  TableSkeleton,
} from '@/components/page-skeletons'
import { QueryGate } from '@/components/query-gate'
import { meQueryOptions } from '@/features/auth/queries'
import { JumpBar } from '@/features/mobile/jump-bar'
import { BentoCard, BentoGrid } from './bento'
import { LeaderboardCard } from './leaderboard-card'
import { LeaderboardSection } from './leaderboard-section'
import { LiveSessionsPanel } from './live-sessions-panel'
import { BentoMetricCard } from './metric-card'
import { LEADERBOARD_DEFAULT_LIMIT, usageOverviewQueryOptions } from './queries'
import { StatisticsChartCard } from './statistics-chart-card'
import { percentChange } from './stats-format'
import { TenantUsage } from './tenant-usage'

const ADMIN_DIMENSIONS: StatsDimension[] = ['user', 'key', 'model', 'vm']
const USER_DIMENSIONS: StatsDimension[] = ['vm', 'key', 'model']

const ADMIN_CARDS: { scope: LeaderboardScope; title: string }[] = [
  { scope: 'user', title: '用户排行' },
  { scope: 'vm', title: '虚拟机排行' },
  { scope: 'model', title: '模型排行' },
]
const USER_CARDS: { scope: LeaderboardScope; title: string }[] = [
  { scope: 'vm', title: '可用 VM' },
  { scope: 'key', title: '密钥排行' },
  { scope: 'model', title: '模型排行' },
]
const TENANT_SCOPE_LABELS = { vm: '可用 VM' } as const
const CARD_ACCENTS = ['primary', 'purple', 'blue'] as const

const JUMPS = [
  { id: 'jump-stats-today', label: '今日' },
  { id: 'jump-stats-chart', label: '图表' },
  { id: 'jump-stats-top', label: '前三名' },
  { id: 'jump-stats-live', label: '活跃会话' },
  { id: 'jump-stats-board', label: '排行榜' },
]

export function StatisticsPage() {
  const me = useQuery(meQueryOptions())
  const meLoading = Boolean(me.isLoading) && !me.data
  return (
    <PageHeader
      title={VIEW_TITLES.statistics}
      description={VIEW_DESCRIPTIONS.statistics}
    >
      <QueryGate
        loading={false}
        error={me.error && !me.data ? me.error : null}
        onRetry={() => void me.refetch()}
      >
        <StatisticsDashboard
          meLoading={meLoading}
          isUser={me.data?.role === 'user'}
        />
      </QueryGate>
    </PageHeader>
  )
}

function StatisticsDashboard({
  meLoading,
  isUser,
}: {
  meLoading: boolean
  isUser: boolean
}) {
  const tz = BILLING_TIME_ZONE
  const dimensions = isUser ? USER_DIMENSIONS : ADMIN_DIMENSIONS
  const cards = isUser ? USER_CARDS : ADMIN_CARDS
  const boardScopes = cards.map((card) => card.scope)
  const sectionLimit = isUser ? 100 : LEADERBOARD_DEFAULT_LIMIT
  const [boardScope, setBoardScope] = useState<LeaderboardScope>(boardScopes[0])
  const effectiveBoardScope = boardScopes.includes(boardScope)
    ? boardScope
    : boardScopes[0]
  const boardRef = useRef<HTMLDivElement>(null)
  const overviewQuery = useQuery(usageOverviewQueryOptions(tz))
  const overview = overviewQuery.data
  const overviewLoading = Boolean(overviewQuery.isLoading) && !overview

  const openBoard = (scope: LeaderboardScope) => {
    setBoardScope(scope)
    boardRef.current?.scrollIntoView({ behavior: 'smooth', block: 'start' })
  }

  const fmtInt = (v: number) => Math.round(v).toLocaleString()
  const vsYesterday = (cur?: number | null, prev?: number | null) => {
    const value = percentChange(cur, prev)
    return value == null ? undefined : [{ value, label: '较昨日同期' }]
  }

  return (
    <>
      <JumpBar items={JUMPS} />
      <div id='jump-stats-today' className='space-y-6'>
        {overviewLoading ? (
          <CardGridSkeleton
            cards={4}
            aria-busy='true'
            className='auto-rows-[minmax(140px,auto)] grid-cols-1 gap-4 sm:grid-cols-2 md:gap-6 lg:grid-cols-4 xl:grid-cols-4'
          />
        ) : (
          <BentoGrid>
            <BentoMetricCard
              title='活跃 Session'
              value={overview ? overview.activeSessions : null}
              formatter={fmtInt}
              icon={Activity}
              accentColor='emerald'
              className='min-h-[120px]'
              comparisons={
                overview?.rpm == null
                  ? undefined
                  : [{ value: overview.rpm, label: 'RPM', isPercentage: false }]
              }
            />
            <BentoMetricCard
              title='今日请求'
              value={overview ? overview.todayRequests : null}
              formatter={fmtInt}
              icon={TrendingUp}
              accentColor='blue'
              className='min-h-[120px]'
              comparisons={vsYesterday(
                overview?.todayRequests,
                overview?.yesterdayRequests
              )}
            />
            <BentoMetricCard
              title='今日实扣'
              value={overview ? overview.todayActualCost : null}
              formatter={(v) => formatCurrency(v)}
              icon={DollarSign}
              accentColor='amber'
              className='min-h-[120px]'
              comparisons={vsYesterday(
                overview?.todayActualCost,
                overview?.yesterdayActualCost
              )}
            />
            <BentoMetricCard
              title='平均响应时间'
              value={overview?.todayAvgDurationMs ?? null}
              formatter={(v) => formatDuration(Math.round(v))}
              icon={Clock}
              accentColor='purple'
              className='min-h-[120px]'
              // 响应时间变短是好事：保留下降箭头，只把颜色反过来。
              comparisons={vsYesterday(
                overview?.todayAvgDurationMs,
                overview?.yesterdayAvgDurationMs
              )}
              invertSentiment
            />
          </BentoGrid>
        )}

        {!meLoading && isUser ? <TenantUsage tz={tz} /> : null}

        <div id='jump-stats-chart'>
          {meLoading ? (
            <BentoCard className='min-h-[300px] p-4' aria-busy='true'>
              <ChartSkeleton height={280} showTabs />
            </BentoCard>
          ) : (
            <StatisticsChartCard
              dimensions={dimensions}
              dimensionLabels={isUser ? TENANT_SCOPE_LABELS : undefined}
              tz={tz}
            />
          )}
        </div>

        <div
          id='jump-stats-top'
          className='grid grid-cols-1 gap-6 sm:grid-cols-2 lg:grid-cols-[1fr_1fr_1fr_280px]'
        >
          {meLoading
            ? CARD_ACCENTS.map((accent) => (
                <BentoCard
                  key={accent}
                  className='min-h-[280px] space-y-3'
                  aria-busy='true'
                >
                  <Skeleton className='h-4 w-24' />
                  <Skeleton className='h-14 w-full' />
                  <Skeleton className='h-14 w-full' />
                  <Skeleton className='h-14 w-full' />
                </BentoCard>
              ))
            : cards.map((card, index) => (
                <LeaderboardCard
                  key={card.scope}
                  title={card.title}
                  scope={card.scope}
                  tz={tz}
                  queryLimit={index === 0 ? sectionLimit : undefined}
                  accentColor={CARD_ACCENTS[index]}
                  onViewAll={() => openBoard(card.scope)}
                />
              ))}
          <div id='jump-stats-live' className='grid'>
            <LiveSessionsPanel className='min-h-[280px]' />
          </div>
        </div>

        <div id='jump-stats-board' ref={boardRef} className='scroll-mt-20'>
          {meLoading ? (
            <Card aria-busy='true'>
              <CardContent className='py-6'>
                <TableSkeleton rows={6} columns={6} />
              </CardContent>
            </Card>
          ) : (
            <LeaderboardSection
              scopes={boardScopes}
              tz={tz}
              scope={effectiveBoardScope}
              onScopeChange={setBoardScope}
              scopeLabels={isUser ? TENANT_SCOPE_LABELS : undefined}
              entryLimit={sectionLimit}
            />
          )}
        </div>
      </div>
    </>
  )
}
