import type { ReactNode } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { StatisticsPage } from './index'

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: (options: { queryKey: readonly unknown[] }) => {
      if (
        options.queryKey[1] === 'statistics' &&
        options.queryKey[2] === 'overview'
      ) {
        return {
          isLoading: false,
          error: null,
          data: { todayActualCost: 18.75, yesterdayActualCost: 10 },
        }
      }
      return { isLoading: false, error: null, data: { role: 'admin' } }
    },
  }
})

vi.mock('@/components/page-header', () => ({
  PageHeader: ({ children }: { children: ReactNode }) => <div>{children}</div>,
}))
vi.mock('@/components/query-gate', () => ({
  QueryGate: ({ children }: { children: ReactNode }) => <>{children}</>,
}))
vi.mock('./bento', () => ({
  BentoGrid: ({ children }: { children: ReactNode }) => <div>{children}</div>,
}))
vi.mock('./metric-card', () => ({
  BentoMetricCard: ({
    title,
    value,
    comparisons,
  }: {
    title: string
    value: number
    comparisons?: { value: number }[]
  }) => (
    <div>
      {title}:{value}:{comparisons?.[0]?.value}
    </div>
  ),
}))
vi.mock('./leaderboard-card', () => ({ LeaderboardCard: () => null }))
vi.mock('./leaderboard-section', () => ({ LeaderboardSection: () => null }))
vi.mock('./live-sessions-panel', () => ({ LiveSessionsPanel: () => null }))
vi.mock('./statistics-chart-card', () => ({ StatisticsChartCard: () => null }))
vi.mock('./tenant-usage', () => ({ TenantUsage: () => null }))

describe('statistics today cost basis', () => {
  it('compares what was charged today with what was charged yesterday', () => {
    const html = renderToStaticMarkup(<StatisticsPage />)
    expect(html).toContain('今日实扣:18.75:88')
  })
})
