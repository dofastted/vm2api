import { type ReactNode, useContext, useMemo, useRef, useState } from 'react'
import { QueryClientContext, useQuery } from '@tanstack/react-query'
import type {
  LeaderboardEntry,
  LeaderboardScope,
  StatsRange,
} from '@/types/panel-statistics'
import {
  ArrowDown,
  ArrowUp,
  ArrowUpDown,
  Award,
  Medal,
  Trophy,
  XCircle,
} from 'lucide-react'
import {
  formatCurrency,
  formatDuration,
  formatTokenAmount,
} from '@/lib/usage-format'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent } from '@/components/ui/card'
import { Skeleton } from '@/components/ui/skeleton'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { EntryName } from './leaderboard-card'
import { LEADERBOARD_DEFAULT_LIMIT, leaderboardQueryOptions } from './queries'
import {
  COARSE_TAP,
  STATS_RANGES,
  cacheHitClass,
  detailSinceNote,
  formatTtft,
} from './stats-format'

const PERIOD_EMPTY: Partial<Record<StatsRange, string>> = {
  today: '今日暂无数据',
  thisMonth: '本月暂无数据',
}

const SCOPE_LABELS: Record<LeaderboardScope, string> = {
  user: '用户',
  key: '密钥',
  vm: '虚拟机',
  model: '模型',
}

type SortKey =
  | 'totalRequests'
  | 'totalTokens'
  | 'inputTokens'
  | 'outputTokens'
  | 'cacheCreationTokens'
  | 'cacheReadTokens'
  | 'totalCost'
  | 'totalActualCost'
  | 'successRate'
  | 'avgDurationMs'
  | 'avgTtftMs'
  | 'cacheHitRate'

type Column = {
  key: SortKey
  header: string
  mono?: boolean
  /** 未排序时加粗，标记默认的排序口径（后端按 totalActualCost 降序）。 */
  defaultBold?: boolean
  value: (row: LeaderboardEntry) => number | null
  cell: (row: LeaderboardEntry) => ReactNode
}

const COLUMNS: Column[] = [
  {
    key: 'totalRequests',
    header: '请求数',
    value: (row) => row.totalRequests,
    cell: (row) => row.totalRequests.toLocaleString(),
  },
  {
    key: 'totalTokens',
    header: 'Token 数',
    value: (row) => row.totalTokens,
    cell: (row) => formatTokenAmount(row.totalTokens),
  },
  {
    key: 'inputTokens',
    header: '输入',
    value: (row) => row.inputTokens,
    cell: (row) => formatTokenAmount(row.inputTokens),
  },
  {
    key: 'outputTokens',
    header: '输出',
    value: (row) => row.outputTokens,
    cell: (row) => formatTokenAmount(row.outputTokens),
  },
  {
    key: 'cacheCreationTokens',
    header: '缓存写入',
    value: (row) => row.cacheCreationTokens,
    cell: (row) => formatTokenAmount(row.cacheCreationTokens),
  },
  {
    key: 'cacheReadTokens',
    header: '缓存读取',
    value: (row) => row.cacheReadTokens,
    cell: (row) => formatTokenAmount(row.cacheReadTokens),
  },
  {
    key: 'totalCost',
    header: '基础价',
    mono: true,
    value: (row) => row.totalCost,
    cell: (row) => formatCurrency(row.totalCost),
  },
  {
    key: 'totalActualCost',
    header: '实扣',
    defaultBold: true,
    mono: true,
    value: (row) => row.totalActualCost,
    cell: (row) => formatCurrency(row.totalActualCost),
  },
  {
    key: 'successRate',
    header: '成功率',
    value: (row) => (row.totalRequests > 0 ? row.successRate : null),
    cell: (row) =>
      row.totalRequests > 0 ? (
        `${(row.successRate * 100).toFixed(1)}%`
      ) : (
        <span className='text-muted-foreground'>-</span>
      ),
  },
  {
    key: 'avgDurationMs',
    header: '平均响应',
    value: (row) => row.avgDurationMs,
    cell: (row) => formatDuration(row.avgDurationMs),
  },
  {
    key: 'avgTtftMs',
    header: '平均 TTFT',
    value: (row) => row.avgTtftMs,
    cell: (row) => formatTtft(row.avgTtftMs),
  },
  {
    key: 'cacheHitRate',
    header: '缓存命中率',
    value: (row) => row.cacheHitRate,
    cell: (row) => {
      const pct = Number(row.cacheHitRate || 0) * 100
      return <span className={cacheHitClass(pct)}>{pct.toFixed(1)}%</span>
    },
  },
]

const RANK_STYLES = [
  [
    Trophy,
    'text-yellow-500',
    'default',
    'bg-yellow-500 hover:bg-yellow-600 max-md:text-black',
  ],
  [
    Medal,
    'text-gray-400',
    'secondary',
    'bg-gray-400 text-white hover:bg-gray-500 max-md:text-black',
  ],
  [
    Award,
    'text-orange-600',
    'secondary',
    'bg-orange-600 text-white hover:bg-orange-700 max-md:bg-orange-700',
  ],
] as const

function RankCell({ rank }: { rank: number }) {
  const style = RANK_STYLES[rank - 1]
  const Icon = style?.[0]
  return (
    <div className='flex items-center gap-1.5'>
      {Icon ? (
        <Icon className={cn('h-4 w-4', style[1])} />
      ) : (
        <div className='h-4 w-4' />
      )}
      <Badge
        variant={style?.[2] ?? 'outline'}
        className={cn('min-w-[32px] justify-center', style?.[3])}
      >
        #{rank}
      </Badge>
    </div>
  )
}

export function LeaderboardSection({
  scopes,
  tz,
  scope,
  onScopeChange,
  scopeLabels,
  entryLimit = LEADERBOARD_DEFAULT_LIMIT,
}: {
  scopes: LeaderboardScope[]
  tz: string
  scope: LeaderboardScope
  onScopeChange: (scope: LeaderboardScope) => void
  scopeLabels?: Partial<Record<LeaderboardScope, string>>
  entryLimit?: number
}) {
  const queryClient = useContext(QueryClientContext)
  const [period, setPeriod] = useState<StatsRange>('today')
  const [sortKey, setSortKey] = useState<SortKey | null>(null)
  const [sortDir, setSortDir] = useState<'asc' | 'desc'>('asc')
  const sortSelectRef = useRef<HTMLSelectElement>(null)
  const board = useQuery(leaderboardQueryOptions(period, scope, entryLimit, tz))
  const entries = board.data?.entries

  const prefetchBoard = (
    nextPeriod: StatsRange,
    nextScope: LeaderboardScope
  ) => {
    if (!queryClient || (nextPeriod === period && nextScope === scope)) return
    void queryClient.prefetchQuery(
      leaderboardQueryOptions(nextPeriod, nextScope, entryLimit, tz)
    )
  }

  const sorted = useMemo(() => {
    const rows = entries ?? []
    const column = COLUMNS.find((col) => col.key === sortKey)
    if (!column) return rows
    return [...rows].sort((a, b) => {
      const va = column.value(a)
      const vb = column.value(b)
      // 空值永远排在实值之后，不随方向翻转。
      if (va == null && vb == null) return 0
      if (va == null) return 1
      if (vb == null) return -1
      return sortDir === 'asc' ? va - vb : vb - va
    })
  }, [entries, sortKey, sortDir])

  // hub 的三态循环：升序 → 降序 → 取消。
  const handleSort = (key: SortKey) => {
    if (sortKey !== key) {
      setSortKey(key)
      setSortDir('asc')
    } else if (sortDir === 'asc') {
      setSortDir('desc')
    } else {
      setSortKey(null)
    }
  }

  const isBold = (col: Column) =>
    sortKey === col.key || (sortKey === null && col.defaultBold)
  const colTextCls = (col: Column) =>
    cn('tabular-nums', col.mono && 'font-mono', isBold(col) && 'font-bold')
  const loading = board.isLoading || board.isPlaceholderData
  const err = Boolean(board.error && !board.data)
  const empty = PERIOD_EMPTY[period] ?? '暂无数据'
  const partialNote = loading
    ? null
    : detailSinceNote(board.data?.detailSince, tz)

  const boardBody = (
    <>
      <div
        role='group'
        aria-label='时间范围'
        className='mb-6 flex flex-wrap items-center gap-1'
      >
        {STATS_RANGES.map((item) => (
          <Button
            key={item.id}
            variant={period === item.id ? 'default' : 'outline'}
            size='sm'
            aria-pressed={period === item.id}
            onClick={() => setPeriod(item.id)}
            onMouseEnter={() => prefetchBoard(item.id, scope)}
            onFocus={() => prefetchBoard(item.id, scope)}
          >
            {item.label}
          </Button>
        ))}
      </div>

      {partialNote ? (
        <p className='mb-3 text-xs text-muted-foreground'>{partialNote}</p>
      ) : null}
      {loading || err || sorted.length === 0 ? (
        <Card
          role={loading ? 'status' : undefined}
          aria-busy={loading || undefined}
          aria-label={loading ? '加载排行榜' : undefined}
        >
          <CardContent
            className={cn(
              loading ? 'space-y-2 py-6' : 'py-8 text-center',
              !loading && (err ? 'text-destructive' : 'text-muted-foreground')
            )}
          >
            {loading ? (
              <>
                <Skeleton aria-hidden='true' className='h-16 w-full' />
                <p className='text-center text-xs text-muted-foreground'>
                  加载中...
                </p>
              </>
            ) : err ? (
              '获取排行榜数据失败'
            ) : (
              empty
            )}
          </CardContent>
        </Card>
      ) : (
        <Card className='py-0'>
          <CardContent className='p-0'>
            <div className='divide-y rounded-md border sm:hidden'>
              <div className='flex flex-wrap items-center gap-1.5 px-3 py-2 text-xs'>
                <label
                  htmlFor='leaderboard-mobile-sort'
                  className='text-muted-foreground'
                >
                  排序
                </label>
                <select
                  ref={sortSelectRef}
                  id='leaderboard-mobile-sort'
                  aria-label='排序字段'
                  value={sortKey ?? ''}
                  onChange={(e) => {
                    const next = e.target.value as SortKey | ''
                    setSortKey(next || null)
                    if (next) setSortDir('asc')
                  }}
                  className='min-h-8 rounded-md border bg-background px-2 text-xs pointer-coarse:min-h-11'
                >
                  <option value=''>默认排名</option>
                  {COLUMNS.map((col) => (
                    <option key={col.key} value={col.key}>
                      {col.header}
                    </option>
                  ))}
                </select>
                {sortKey ? (
                  <>
                    <Button
                      type='button'
                      variant='outline'
                      size='sm'
                      className='text-xs'
                      onClick={() =>
                        setSortDir((d) => (d === 'asc' ? 'desc' : 'asc'))
                      }
                    >
                      {sortDir === 'asc' ? '升序' : '降序'}
                    </Button>
                    <Button
                      type='button'
                      variant='outline'
                      size='sm'
                      className='text-xs'
                      onClick={() => {
                        setSortKey(null)
                        sortSelectRef.current?.focus({ preventScroll: true })
                      }}
                    >
                      <XCircle className='size-3.5' aria-hidden='true' />
                      取消排序
                    </Button>
                  </>
                ) : null}
              </div>
              {sorted.map((row, index) => (
                <div
                  key={row.id}
                  className={cn('space-y-2 p-3', index < 3 && 'bg-muted/50')}
                >
                  <div className='flex items-center justify-between gap-2'>
                    <RankCell rank={index + 1} />
                    <EntryName
                      entry={row}
                      scope={scope}
                      className={cn(
                        'min-w-0 flex-1',
                        scope === 'model' && 'font-mono text-sm'
                      )}
                    />
                  </div>
                  <dl className='grid grid-cols-2 gap-x-3 gap-y-1 text-xs'>
                    {COLUMNS.map((col) => (
                      <div
                        key={col.key}
                        className='flex items-baseline justify-between gap-1'
                      >
                        <dt className='text-muted-foreground'>{col.header}</dt>
                        <dd className={colTextCls(col)}>{col.cell(row)}</dd>
                      </div>
                    ))}
                  </dl>
                </div>
              ))}
            </div>
            <div className='hidden rounded-md border sm:block'>
              <Table>
                <caption className='sr-only'>
                  {`${scopeLabels?.[scope] ?? SCOPE_LABELS[scope]}排行`}
                </caption>
                <TableHeader>
                  <TableRow>
                    <TableHead scope='col' className='w-24'>
                      排名
                    </TableHead>
                    <TableHead scope='col'>
                      {scopeLabels?.[scope] ?? SCOPE_LABELS[scope]}
                    </TableHead>
                    {COLUMNS.map((col) => {
                      const SortIcon =
                        sortKey !== col.key
                          ? ArrowUpDown
                          : sortDir === 'asc'
                            ? ArrowUp
                            : ArrowDown
                      return (
                        <TableHead
                          key={col.key}
                          scope='col'
                          className={cn('text-right', col.mono && 'font-mono')}
                          aria-sort={
                            sortKey === col.key
                              ? sortDir === 'asc'
                                ? 'ascending'
                                : 'descending'
                              : undefined
                          }
                        >
                          <button
                            type='button'
                            onClick={() => handleSort(col.key)}
                            className={cn(
                              COARSE_TAP,
                              'inline-flex w-full cursor-pointer items-center justify-end gap-1 rounded px-1 py-1 transition-colors select-none hover:bg-muted/50 focus-visible:outline-2 focus-visible:outline-ring',
                              isBold(col) && 'font-bold'
                            )}
                          >
                            {col.header}
                            <SortIcon
                              aria-hidden='true'
                              className={cn(
                                'ml-1 h-3 w-3',
                                sortKey !== col.key &&
                                  'text-muted-foreground/50'
                              )}
                            />
                          </button>
                        </TableHead>
                      )
                    })}
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {sorted.map((row, index) => (
                    <TableRow
                      key={row.id}
                      className={cn(index < 3 && 'bg-muted/50')}
                    >
                      <TableCell>
                        <RankCell rank={index + 1} />
                      </TableCell>
                      <TableCell
                        className={cn(
                          'max-w-[280px]',
                          scope === 'model' && 'font-mono text-sm'
                        )}
                      >
                        <EntryName entry={row} scope={scope} />
                      </TableCell>
                      {COLUMNS.map((col) => (
                        <TableCell
                          key={col.key}
                          className={cn('text-right', colTextCls(col))}
                        >
                          {col.cell(row)}
                        </TableCell>
                      ))}
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            </div>
          </CardContent>
        </Card>
      )}
    </>
  )

  return (
    <section className='w-full'>
      <h2 className='mb-3 text-base font-semibold'>排行榜</h2>
      <Tabs
        value={scope}
        onValueChange={(value) => onScopeChange(value as LeaderboardScope)}
      >
        <TabsList
          aria-label='排行榜维度'
          className='mb-4 grid w-full'
          style={{
            gridTemplateColumns: `repeat(${scopes.length}, minmax(0, 1fr))`,
          }}
        >
          {scopes.map((item) => (
            <TabsTrigger
              key={item}
              value={item}
              onMouseEnter={() => prefetchBoard(period, item)}
              onFocus={() => prefetchBoard(period, item)}
            >
              {scopeLabels?.[item] ?? SCOPE_LABELS[item]}
            </TabsTrigger>
          ))}
        </TabsList>

        {scopes.map((item) => (
          <TabsContent
            key={item}
            value={item}
            forceMount
            className='mt-0 data-[state=inactive]:hidden'
          >
            {item === scope ? boardBody : null}
          </TabsContent>
        ))}
      </Tabs>
    </section>
  )
}
