export type StatsRange = 'today' | '7days' | '30days' | 'thisMonth'

export type StatsResolution = 'hour' | 'day'

export type DetailSince = string | null

export type ChartDataItem = {
  date: string
  [dataKey: string]: string | number
}

export type StatsSeries = {
  id: string
  name: string
  dataKey: string
}

export type StatsDimension = 'user' | 'key' | 'model' | 'vm'

export type StatsMetric = 'actualCost' | 'requests' | 'tokens'

export type StatisticsData = {
  range: StatsRange
  resolution: StatsResolution
  dimension: StatsDimension
  tz: string
  since: string
  until: string
  series: StatsSeries[]
  metrics: Record<StatsMetric, ChartDataItem[]>
  seriesTotals: Record<string, Record<StatsMetric, number>>
  totals: {
    requests: number
    errors: number
    actualCost: number
    tokens: number
    inputTokens: number
    outputTokens: number
    cacheReadTokens: number
    cacheCreationTokens: number
    cacheCreation5mTokens: number
    cacheCreation1hTokens: number
    cacheHitRate: number
    avgDurationMs: number | null
    avgTtftMs: number | null
  }
  detailSince: DetailSince
}

export type LeaderboardScope = 'user' | 'key' | 'model' | 'vm'

export type LeaderboardEntry = {
  id: string
  name: string
  totalRequests: number
  successRequests: number
  errorRequests: number
  successRate: number
  totalTokens: number
  inputTokens: number
  outputTokens: number
  cacheReadTokens: number
  cacheCreationTokens: number
  cacheCreation5mTokens: number
  cacheCreation1hTokens: number
  cacheHitRate: number
  totalCost: number
  totalActualCost: number
  avgDurationMs: number | null
  avgTtftMs: number | null
}

export type LeaderboardData = {
  scope: LeaderboardScope
  range: StatsRange
  tz: string
  detailSince: DetailSince
  entries: LeaderboardEntry[]
}
