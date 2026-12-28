/**
 * 统计页（`/statistics`）的前后端契约。
 *
 * 数据由 `vm2-panel/src/handlers/statistics.rs` 从 `usage_logs` 及其预聚合表得出。
 * 所有接口带 `tz`（IANA，面板传 `Asia/Shanghai`），分桶与「今天 / 本月」边界按该时区计算。
 * 费用只有两个口径：`actualCost` / `totalActualCost` 是实扣，`totalCost` 是倍率前的基础价。
 */

export type StatsRange = 'today' | '7days' | '30days' | 'thisMonth'

export type StatsResolution = 'hour' | 'day'

/** 逐条日志已被清理到的时刻；非 null 表示所选窗口更早，此前的请求没有计入。 */
export type DetailSince = string | null

/** 面积图的一个横轴点。`date` 之外的键是 series 的 `dataKey`。 */
export type ChartDataItem = {
  /** 桶起点的 ISO-8601 瞬时（UTC `Z`）；前端按 tz 格式化。 */
  date: string
  [dataKey: string]: string | number
}

/** 一条序列。`dataKey` 是 ASCII 安全键（`s0`、`s1` …），可直接作对象键 / SVG id。 */
export type StatsSeries = {
  /** 维度实体 id；`__others__` = 前 N 之外的合并项，`__none__` = 维度值为空。 */
  id: string
  name: string
  dataKey: string
}

/** 聚合维度。user 角色允许 `key` / `model` / `vm`（只列出本人的槽，其余合并为 `__none__`）；`user` 回 400。 */
export type StatsDimension = 'user' | 'key' | 'model' | 'vm'

/** 指标页签。三个指标一次性下发，切页签不重新请求。 */
export type StatsMetric = 'actualCost' | 'requests' | 'tokens'

/** `GET /api/panel/statistics?range=&dimension=&tz=` 的 `data`。 */
export type StatisticsData = {
  range: StatsRange
  resolution: StatsResolution
  dimension: StatsDimension
  tz: string
  /** ISO-8601 窗口边界（`until` 不含）。 */
  since: string
  until: string
  /** 按窗口内实扣降序，最多 8 个 + 可选 `__others__`。 */
  series: StatsSeries[]
  /** 每个指标一张表，横轴点对齐、缺口补 0。 */
  metrics: Record<StatsMetric, ChartDataItem[]>
  /** 每条序列在窗口内的合计，给图例 / 列表用。 */
  seriesTotals: Record<string, Record<StatsMetric, number>>
  /** 窗口内合计。 */
  totals: {
    requests: number
    errors: number
    /** 实扣。 */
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

/** 排行榜范围，角色限制同 `StatsDimension`。 */
export type LeaderboardScope = 'user' | 'key' | 'model' | 'vm'

export type LeaderboardEntry = {
  id: string
  name: string
  totalRequests: number
  successRequests: number
  errorRequests: number
  /** 0-1。 */
  successRate: number
  totalTokens: number
  inputTokens: number
  outputTokens: number
  cacheReadTokens: number
  cacheCreationTokens: number
  cacheCreation5mTokens: number
  cacheCreation1hTokens: number
  /** cache_read / (input + cache_read + cache_creation)，0-1。 */
  cacheHitRate: number
  /** 倍率前的基础价，只作核对。 */
  totalCost: number
  /** 实扣。 */
  totalActualCost: number
  avgDurationMs: number | null
  avgTtftMs: number | null
}

/** `GET /api/panel/statistics/leaderboard?range=&scope=&limit=&tz=` 的 `data`，按 totalActualCost 降序。 */
export type LeaderboardData = {
  scope: LeaderboardScope
  range: StatsRange
  tz: string
  detailSince: DetailSince
  entries: LeaderboardEntry[]
}
