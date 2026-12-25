import { useMemo, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type {
  AggregatedRiskCluster,
  AggregatedRiskSource,
} from '@/types/panel-routing'
import type { UsageLogRow } from '@/types/panel-usage-logs'
import {
  AlertTriangle,
  ExternalLink,
  Layers,
  List,
  RefreshCw,
  Search,
  ShieldBan,
  ShieldX,
  Sparkles,
  X,
} from 'lucide-react'
import { toast } from 'sonner'
import { handleServerError } from '@/lib/handle-server-error'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { CardGridSkeleton, TableSkeleton } from '@/components/page-skeletons'
import { QueryGate } from '@/components/query-gate'
import { RelativeTime } from '@/features/logs/relative-time'
import { EmptyNotice, Fold, Panel } from './blocks'
import { RiskFeed } from './feed'
import {
  AGGREGATED_SOURCE_OPTIONS,
  AGGREGATED_STAGE_META,
  DYNAMIC_RULE_STATUS_META,
  PASS_REASONS,
  countActiveBans,
  feedKindOf,
  filterAggregatedClusters,
  formatBanStatusBadge,
  matchesAggregatedSource,
  share,
} from './model'
import {
  aggregatedRiskLogsQueryOptions,
  blockRefusalDevice,
  blockRefusalSession,
  fetchUsageLogByRequestId,
  gateStatsQueryOptions,
  mutateDynamicRule,
  refusalGuardsQueryOptions,
  riskFeedQueryOptions,
  unblockRefusalDevice,
  unblockRefusalSession,
  upstream400QueryOptions,
} from './queries'
import { BanStatusPill, CopyIdButton, QuickBanActions } from './shared-controls'
import { formatBanReasonLabel } from './upstream-400'

type DisplayMode = 'aggregated' | 'detail'

export function RiskLogsView({
  onOpen,
  onNavigateBans,
}: {
  onOpen: (row: UsageLogRow) => void
  onNavigateBans: () => void
}) {
  const qc = useQueryClient()
  const [source, setSource] = useState<AggregatedRiskSource>('all')
  const [searchText, setSearchText] = useState('')
  const [mode, setMode] = useState<DisplayMode>('aggregated')

  const stats = useQuery(gateStatsQueryOptions())
  const guards = useQuery(refusalGuardsQueryOptions())
  // 后端 `/api/panel/risk/aggregated-logs` 仅支持 since/source/q/limit，不含 offset/cursor 分页，保持 150。
  const aggregated = useQuery({
    ...aggregatedRiskLogsQueryOptions({
      since: stats.data?.since,
      source,
      q: searchText,
      limit: 150,
    }),
    enabled: mode === 'aggregated',
  })
  const rawFeed = useQuery({
    ...riskFeedQueryOptions(stats.data?.since),
    enabled: mode === 'detail',
  })
  const rawUpstream400 = useQuery({
    ...upstream400QueryOptions(stats.data?.since),
    enabled: mode === 'detail',
  })

  const invalidateRiskData = async () => {
    await Promise.all([
      qc.invalidateQueries({ queryKey: refusalGuardsQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: ['panel', 'risk-aggregated-logs'] }),
      qc.invalidateQueries({ queryKey: gateStatsQueryOptions().queryKey }),
    ])
  }

  const openSource = useMutation({
    mutationFn: ({
      requestId,
      sessionId,
    }: {
      requestId: string
      sessionId?: string | null
    }) => fetchUsageLogByRequestId(requestId, sessionId),
    onSuccess: onOpen,
    onError: (error: Error) => toast.error(error.message),
  })

  const deviceBlockMutation = useMutation({
    mutationFn: blockRefusalDevice,
    onSuccess: async (_, vars) => {
      toast.success(
        vars.duration_minutes === 0
          ? `已永久封禁设备 ${vars.device_id}`
          : `已封禁设备 ${vars.device_id}（${vars.duration_minutes ?? 10} 分钟）`
      )
      await invalidateRiskData()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const deviceUnblockMutation = useMutation({
    mutationFn: unblockRefusalDevice,
    onSuccess: async () => {
      toast.success('已解除设备封禁')
      await invalidateRiskData()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const sessionBlockMutation = useMutation({
    mutationFn: blockRefusalSession,
    onSuccess: async (_, vars) => {
      toast.success(
        vars.duration_minutes === 0 || vars.duration_minutes == null
          ? `已永久封禁会话 ${vars.session_id}`
          : `已封禁会话 ${vars.session_id}（${vars.duration_minutes} 分钟）`
      )
      await invalidateRiskData()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const sessionUnblockMutation = useMutation({
    mutationFn: unblockRefusalSession,
    onSuccess: async () => {
      toast.success('已解除会话封禁')
      await invalidateRiskData()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const disableAutoRuleMutation = useMutation({
    mutationFn: (ruleId: string) =>
      mutateDynamicRule({
        op: 'set_status',
        rule_id: ruleId,
        status: 'disabled',
      }),
    onSuccess: async (_, ruleId) => {
      toast.success(`已停用自动规则 ${ruleId}`)
      await invalidateRiskData()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const clusters = useMemo(
    () =>
      filterAggregatedClusters(
        aggregated.data?.clusters ?? [],
        source,
        searchText
      ),
    [aggregated.data?.clusters, source, searchText]
  )

  const detailRows = useMemo(() => {
    const merged = new Map<string, UsageLogRow>()
    for (const row of rawFeed.data?.rows ?? []) merged.set(row.id, row)
    for (const row of rawUpstream400.data?.logs ?? []) merged.set(row.id, row)
    const needle = searchText.trim().toLowerCase()
    return [...merged.values()]
      .filter((row) => {
        const mappedStage = inferStageFromRow(row)
        if (!matchesAggregatedSource(mappedStage, source)) return false
        if (!needle) return true
        return [
          row.requestId,
          row.inboundDeviceId,
          row.sessionId,
          row.userName,
          row.keyName,
          row.model,
          row.errorMessage,
          row.blockedReason,
          row.upstream400Message,
        ].some((v) =>
          String(v || '')
            .toLowerCase()
            .includes(needle)
        )
      })
      .sort(
        (a, b) =>
          b.createdAt.localeCompare(a.createdAt) || b.id.localeCompare(a.id)
      )
  }, [rawFeed.data?.rows, rawUpstream400.data?.logs, searchText, source])

  const refreshing =
    stats.isFetching ||
    guards.isFetching ||
    (mode === 'aggregated' ? aggregated.isFetching : false) ||
    (mode === 'detail'
      ? rawFeed.isFetching || rawUpstream400.isFetching
      : false)

  const mutating =
    deviceBlockMutation.isPending ||
    deviceUnblockMutation.isPending ||
    sessionBlockMutation.isPending ||
    sessionUnblockMutation.isPending ||
    disableAutoRuleMutation.isPending
  const aggregatedStale = Boolean(aggregated.isPlaceholderData)
  const displayedClusters = aggregatedStale
    ? (aggregated.data?.clusters ?? [])
    : clusters

  const nowMs = Date.now()
  const dynamicRules = guards.data?.dynamic_rules ?? []
  const dynamicTotal = guards.data?.dynamic_rules_count ?? dynamicRules.length
  const activeDynamicCount = dynamicRules.filter(
    (rule) => rule.status === 'active'
  ).length
  const shadowDynamicCount = dynamicRules.filter(
    (rule) => rule.status === 'shadow'
  ).length
  const activeBansCount = countActiveBans(guards.data, nowMs)
  const blockedCount = stats.data?.blocked ?? 0
  const totalRequests = stats.data?.total ?? 0
  const upstreamRefusals = stats.data?.upstreamRefusals ?? 0
  const riskTotal = blockedCount + upstreamRefusals
  const catchPct =
    riskTotal > 0 ? Math.round((blockedCount / riskTotal) * 100) : null

  return (
    <div className='space-y-4'>
      <Panel
        title='今日风控概览'
        hint='北京时间 · 聚合观察优先过滤刷屏重试，行内直接完成处置闭环。'
        action={
          <Button
            type='button'
            variant='outline'
            size='sm'
            className='cursor-pointer'
            disabled={refreshing}
            onClick={async () => {
              const results = await Promise.all([
                stats.refetch(),
                guards.refetch(),
                ...(mode === 'aggregated'
                  ? [aggregated.refetch()]
                  : [rawFeed.refetch(), rawUpstream400.refetch()]),
              ])
              const failed = results.find((result) => result.error)
              if (failed?.error) handleServerError(failed.error)
            }}
          >
            <RefreshCw
              aria-hidden='true'
              className={cn(
                'size-3.5',
                refreshing && 'animate-spin motion-reduce:animate-none'
              )}
            />
            刷新
          </Button>
        }
      >
        {stats.error ? (
          <p className='px-4 py-2 text-xs text-destructive' role='alert'>
            今日统计读取失败：{stats.error.message}
          </p>
        ) : null}
        {stats.isLoading && !stats.data && guards.isLoading && !guards.data ? (
          <div className='p-4' aria-busy='true'>
            <CardGridSkeleton
              cards={4}
              className='grid-cols-2 lg:grid-cols-4 xl:grid-cols-4'
            />
          </div>
        ) : (
          <dl className='grid grid-cols-2 gap-px bg-[var(--hairline)] lg:grid-cols-4'>
            <div className='min-w-0 space-y-1.5 bg-card px-4 py-3.5'>
              <dt className='flex items-center gap-1.5 text-xs text-muted-foreground'>
                <ShieldX
                  className={cn(
                    'size-3.5 shrink-0',
                    blockedCount > 0 && 'text-[var(--status-warn)]'
                  )}
                  aria-hidden='true'
                />
                今日拦截 / 入站
              </dt>
              <dd className='space-y-1'>
                <span
                  className={cn(
                    'block text-2xl font-semibold tracking-[-0.02em] tabular-nums',
                    blockedCount > 0 && 'text-[var(--status-warn)]'
                  )}
                >
                  {stats.data ? blockedCount.toLocaleString() : '—'}
                </span>
                <span className='block text-xs text-muted-foreground tabular-nums'>
                  {stats.data
                    ? `总入站 ${totalRequests.toLocaleString()} · 占 ${share(blockedCount, totalRequests)}`
                    : '读取中…'}
                </span>
              </dd>
            </div>

            <div className='min-w-0 space-y-1.5 bg-card px-4 py-3.5'>
              <dt className='flex items-center gap-1.5 text-xs text-muted-foreground'>
                <AlertTriangle
                  className={cn(
                    'size-3.5 shrink-0',
                    upstreamRefusals > 0 && 'text-[var(--status-bad)]'
                  )}
                  aria-hidden='true'
                />
                上游漏放 (400/拒答)
              </dt>
              <dd className='space-y-1.5'>
                <span
                  className={cn(
                    'block text-2xl font-semibold tracking-[-0.02em] tabular-nums',
                    upstreamRefusals > 0 && 'text-[var(--status-bad)]'
                  )}
                >
                  {stats.data ? upstreamRefusals.toLocaleString() : '—'}
                </span>
                <span className='block text-xs text-muted-foreground tabular-nums'>
                  {stats.data
                    ? riskTotal > 0
                      ? `前置捕获率 ${share(blockedCount, riskTotal)}`
                      : '暂无风险命中'
                    : '读取中…'}
                </span>
                {catchPct != null ? (
                  <div
                    className='h-1.5 w-full overflow-hidden rounded-full bg-[var(--track)]'
                    aria-label={`前置捕获率 ${catchPct}%`}
                  >
                    <div
                      className='h-full rounded-full bg-[var(--status-ok-solid)] transition-[width] duration-300'
                      style={{ width: `${catchPct}%` }}
                    />
                  </div>
                ) : null}
              </dd>
            </div>

            <div className='min-w-0 space-y-1.5 bg-card px-4 py-3.5'>
              <dt className='flex items-center justify-between gap-2 text-xs text-muted-foreground'>
                <span className='flex items-center gap-1.5'>
                  <Sparkles
                    className='size-3.5 shrink-0 text-select-fg'
                    aria-hidden='true'
                  />
                  自动回填规则
                </span>
                <button
                  type='button'
                  onClick={onNavigateBans}
                  className='cursor-pointer text-[11px] text-select-fg hover:underline max-md:-my-3 max-md:-mr-2.5 max-md:shrink-0 max-md:px-2.5'
                >
                  管理
                </button>
              </dt>
              <dd className='space-y-1'>
                <span className='block text-2xl font-semibold tracking-[-0.02em] tabular-nums'>
                  {guards.data ? dynamicTotal.toLocaleString() : '—'}
                </span>
                <span className='block text-xs text-muted-foreground tabular-nums'>
                  {guards.data
                    ? `Active ${activeDynamicCount} · Shadow ${shadowDynamicCount}`
                    : '读取中…'}
                </span>
              </dd>
            </div>

            <div className='min-w-0 space-y-1.5 bg-card px-4 py-3.5'>
              <dt className='flex items-center justify-between gap-2 text-xs text-muted-foreground'>
                <span className='flex items-center gap-1.5'>
                  <ShieldBan
                    className={cn(
                      'size-3.5 shrink-0',
                      activeBansCount > 0 && 'text-[var(--status-bad)]'
                    )}
                    aria-hidden='true'
                  />
                  生效封禁数
                </span>
                <button
                  type='button'
                  onClick={onNavigateBans}
                  className='cursor-pointer text-[11px] text-select-fg hover:underline max-md:-my-3 max-md:-mr-2.5 max-md:shrink-0 max-md:px-2.5'
                >
                  管理
                </button>
              </dt>
              <dd className='space-y-1'>
                <span
                  className={cn(
                    'block text-2xl font-semibold tracking-[-0.02em] tabular-nums',
                    activeBansCount > 0 && 'text-[var(--status-bad)]'
                  )}
                >
                  {guards.data ? activeBansCount.toLocaleString() : '—'}
                </span>
                <span className='block text-xs text-muted-foreground tabular-nums'>
                  {guards.data
                    ? `设备 ${guards.data.device_count ?? guards.data.devices?.length ?? 0} · 根会话 ${guards.data.session_count ?? guards.data.sessions?.length ?? 0}`
                    : '读取中…'}
                </span>
              </dd>
            </div>
          </dl>
        )}
      </Panel>

      <Panel
        title={mode === 'aggregated' ? '聚合观察日志' : '逐条拦截与 4xx 明细'}
        hint={
          mode === 'aggregated'
            ? aggregatedStale
              ? '正在按新筛选条件加载，当前暂显上次筛选结果（已暂停处置操作）…'
              : aggregated.data
                ? `共 ${aggregated.data.total_events.toLocaleString()} 条原始事件，聚合为 ${clusters.length} 组${aggregated.data.truncated ? '（已截断展示前 300 组）' : ''}。`
                : '按层级、400 类型、规则与设备/会话聚合，避免重试刷屏。'
            : '按时间倒序展示每条触发风控或上游 4xx 的原始请求。'
        }
        action={
          <div
            role='group'
            aria-label='日志展示模式'
            className='flex items-center gap-0.5 rounded-lg border bg-muted/40 p-0.5'
          >
            <button
              type='button'
              aria-pressed={mode === 'aggregated'}
              onClick={() => setMode('aggregated')}
              className={cn(
                'inline-flex cursor-pointer items-center gap-1.5 rounded-md px-2.5 py-1 text-xs transition-colors duration-150',
                mode === 'aggregated'
                  ? 'bg-background font-medium text-foreground shadow-xs'
                  : 'text-muted-foreground hover:text-foreground'
              )}
            >
              <Layers className='size-3.5' aria-hidden='true' />
              聚合视图
            </button>
            <button
              type='button'
              aria-pressed={mode === 'detail'}
              onClick={() => setMode('detail')}
              className={cn(
                'inline-flex cursor-pointer items-center gap-1.5 rounded-md px-2.5 py-1 text-xs transition-colors duration-150',
                mode === 'detail'
                  ? 'bg-background font-medium text-foreground shadow-xs'
                  : 'text-muted-foreground hover:text-foreground'
              )}
            >
              <List className='size-3.5' aria-hidden='true' />
              逐条明细
            </button>
          </div>
        }
      >
        <div className='flex flex-wrap items-center justify-between gap-2 border-b border-[var(--hairline)] px-4 py-3'>
          <div
            role='tablist'
            aria-label='按风控来源筛选'
            className='flex flex-wrap items-center gap-1.5'
          >
            {AGGREGATED_SOURCE_OPTIONS.map((item) => {
              const active = source === item.id
              return (
                <button
                  key={item.id}
                  type='button'
                  role='tab'
                  aria-selected={active}
                  onClick={() => setSource(item.id)}
                  className={cn(
                    'cursor-pointer rounded-full border px-2.5 py-1 text-xs transition-colors duration-150 focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
                    active
                      ? 'border-select-border bg-select-surface font-medium text-foreground'
                      : 'border-border bg-card text-muted-foreground hover:border-select-border/50 hover:text-foreground'
                  )}
                >
                  {item.label}
                </button>
              )
            })}
          </div>

          <div className='relative w-full sm:w-64'>
            <Search
              aria-hidden='true'
              className='pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground'
            />
            <Input
              value={searchText}
              onChange={(e) => setSearchText(e.target.value)}
              placeholder='搜索设备、会话、规则或摘要…'
              aria-label='搜索观察日志'
              className='h-8 pr-7 pl-8 text-xs'
            />
            {searchText ? (
              <button
                type='button'
                aria-label='清空搜索'
                onClick={() => setSearchText('')}
                className='absolute top-1/2 right-2 -translate-y-1/2 cursor-pointer rounded p-0.5 text-muted-foreground hover:text-foreground'
              >
                <X className='size-3.5' aria-hidden='true' />
              </button>
            ) : null}
          </div>
        </div>

        {mode === 'aggregated' ? (
          <QueryGate
            loading={aggregated.isLoading && !aggregated.data}
            error={
              aggregated.error && !aggregated.data ? aggregated.error : null
            }
            staleError={
              aggregated.error && aggregated.data ? aggregated.error : undefined
            }
            isPlaceholderData={aggregatedStale}
            onRetry={() => void aggregated.refetch()}
            skeleton={
              <div className='p-4' aria-busy='true'>
                <TableSkeleton rows={6} columns={5} rowHeightClassName='h-8' />
              </div>
            }
          >
            {displayedClusters.length === 0 ? (
              aggregatedStale ? (
                <div
                  role='status'
                  data-stale='true'
                  className='px-4 py-8 text-center text-xs text-muted-foreground'
                >
                  正在按新筛选条件加载…
                </div>
              ) : (
                <EmptyNotice
                  icon={Layers}
                  message={
                    searchText || source !== 'all'
                      ? '没有匹配当前筛选条件的聚合事件。'
                      : '今日暂无风控拦截或上游 400 观察事件。'
                  }
                />
              )
            ) : (
              <ul
                data-stale={aggregatedStale ? 'true' : undefined}
                className='divide-y divide-[var(--hairline)]'
              >
                {displayedClusters.map((cluster) => (
                  <AggregatedClusterRow
                    key={cluster.cluster_id}
                    cluster={cluster}
                    nowMs={nowMs}
                    pending={
                      mutating || openSource.isPending || aggregatedStale
                    }
                    onOpenRequest={(requestId, sessionId) =>
                      openSource.mutate({ requestId, sessionId })
                    }
                    onBlockDevice={(deviceId, minutes) =>
                      deviceBlockMutation.mutate({
                        device_id: deviceId,
                        duration_minutes: minutes,
                        reason:
                          cluster.ban_reason ||
                          cluster.category_label ||
                          'manual_risk_block',
                      })
                    }
                    onUnblockDevice={(subjectKey) =>
                      deviceUnblockMutation.mutate(subjectKey)
                    }
                    onBlockSession={(sessionId, minutes) =>
                      sessionBlockMutation.mutate({
                        session_id: sessionId,
                        duration_minutes: minutes,
                        reason:
                          cluster.ban_reason ||
                          cluster.category_label ||
                          'manual_session_block',
                      })
                    }
                    onUnblockSession={(sessionId) =>
                      sessionUnblockMutation.mutate(sessionId)
                    }
                    onDisableAutoRule={(ruleId) =>
                      disableAutoRuleMutation.mutate(ruleId)
                    }
                  />
                ))}
              </ul>
            )}
          </QueryGate>
        ) : (
          <div className='max-h-[40rem] overflow-y-auto'>
            <RiskFeed
              rows={detailRows}
              loading={rawFeed.isLoading || rawUpstream400.isLoading}
              error={rawFeed.error || rawUpstream400.error}
              empty='没有匹配的逐条拦截或上游 4xx 明细。'
              onOpen={onOpen}
            />
          </div>
        )}
      </Panel>

      <Fold title='放行原因与降级路由统计'>
        <div className='grid gap-4 lg:grid-cols-2'>
          <div className='space-y-2'>
            <h4 className='text-xs font-semibold text-muted-foreground'>
              放行原因分布
            </h4>
            <PassReasonsSummary
              passes={stats.data?.passes}
              passed={stats.data?.passed ?? 0}
            />
          </div>
          <div className='space-y-2'>
            <h4 className='text-xs font-semibold text-muted-foreground'>
              降级出站路由
            </h4>
            {stats.data?.routes?.length ? (
              <ul className='divide-y divide-[var(--hairline)] rounded-lg border'>
                {stats.data.routes.map((route) => (
                  <li
                    key={`${route.kind}:${route.target}`}
                    className='flex items-baseline justify-between gap-3 px-3 py-2 text-xs'
                  >
                    <span className='min-w-0 break-all'>
                      {route.kind === 'pool'
                        ? '账号池'
                        : route.kind === 'endpoint'
                          ? 'API 渠道'
                          : '模型'}
                      {' · '}
                      <code className='font-mono'>{route.target}</code>
                    </span>
                    <span className='shrink-0 tabular-nums'>
                      {route.count.toLocaleString()} 次
                    </span>
                  </li>
                ))}
              </ul>
            ) : (
              <p className='text-xs text-muted-foreground'>
                今天暂无降级出站。
              </p>
            )}
          </div>
        </div>
      </Fold>
    </div>
  )
}

function AggregatedClusterRow({
  cluster,
  nowMs,
  pending,
  onOpenRequest,
  onBlockDevice,
  onUnblockDevice,
  onBlockSession,
  onUnblockSession,
  onDisableAutoRule,
}: {
  cluster: AggregatedRiskCluster
  nowMs: number
  pending: boolean
  onOpenRequest: (requestId: string, sessionId?: string | null) => void
  onBlockDevice: (deviceId: string, minutes: number) => void
  onUnblockDevice: (subjectKey: string) => void
  onBlockSession: (sessionId: string, minutes: number) => void
  onUnblockSession: (sessionId: string) => void
  onDisableAutoRule: (ruleId: string) => void
}) {
  const stageMeta = AGGREGATED_STAGE_META[cluster.stage] ?? {
    label: cluster.stage,
    badgeCls: 'bg-[var(--status-none-bg)] text-[var(--status-none)]',
  }
  const deviceBadge = formatBanStatusBadge(cluster.device_ban, nowMs)
  const sessionBadge = formatBanStatusBadge(cluster.session_ban, nowMs)
  const ruleMeta =
    cluster.auto_rule_status &&
    cluster.auto_rule_status in DYNAMIC_RULE_STATUS_META
      ? DYNAMIC_RULE_STATUS_META[
          cluster.auto_rule_status as keyof typeof DYNAMIC_RULE_STATUS_META
        ]
      : null
  const preview =
    cluster.upstream_error_message || cluster.content_preview || ''

  return (
    <li className='space-y-2.5 px-4 py-3.5 transition-colors duration-150 hover:bg-muted/25'>
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <div className='flex min-w-0 flex-wrap items-center gap-1.5'>
          <span
            className={cn(
              'rounded px-1.5 py-0.5 text-[11px] font-medium whitespace-nowrap',
              stageMeta.badgeCls
            )}
          >
            {stageMeta.label}
          </span>
          <span className='text-sm font-medium text-foreground'>
            {cluster.category_label || cluster.category || '未分类'}
          </span>
          <span
            className={cn(
              'rounded-md px-1.5 py-0.5 font-mono text-xs font-semibold tabular-nums',
              cluster.hit_count > 1
                ? 'bg-[var(--status-warn-bg)] text-[var(--status-warn)]'
                : 'bg-muted text-muted-foreground'
            )}
          >
            ×{cluster.hit_count}
          </span>
          {cluster.auto_rule_id ? (
            <span
              className={cn(
                'inline-flex items-center gap-1 rounded px-1.5 py-0.5 font-mono text-[11px]',
                ruleMeta?.badgeCls ||
                  'bg-[var(--status-none-bg)] text-[var(--status-none)]'
              )}
            >
              规则 {cluster.auto_rule_id}
              {ruleMeta ? ` · ${ruleMeta.label}` : ''}
            </span>
          ) : null}
        </div>

        <div className='flex shrink-0 items-center gap-2 text-xs text-[var(--text-tertiary)]'>
          {cluster.user_label || cluster.model ? (
            <span className='max-w-52 truncate'>
              {[cluster.user_label, cluster.model].filter(Boolean).join(' · ')}
            </span>
          ) : null}
          <RelativeTime date={cluster.last_seen_at} className='tabular-nums' />
        </div>
      </div>

      <div className='space-y-1'>
        {cluster.ban_reason ? (
          <p className='text-xs text-muted-foreground'>
            {formatBanReasonLabel(cluster.ban_reason)}
          </p>
        ) : null}
        {preview ? (
          <p
            className='line-clamp-2 rounded-md bg-muted/35 px-2.5 py-1.5 font-mono text-xs break-all text-foreground'
            title={preview}
          >
            {preview}
          </p>
        ) : null}
      </div>

      <div className='flex flex-wrap items-center justify-between gap-2 pt-0.5'>
        <div className='flex flex-wrap items-center gap-x-4 gap-y-2'>
          {cluster.device_id ? (
            <div className='flex flex-wrap items-center gap-1.5 text-xs'>
              <span className='text-[var(--text-tertiary)]'>设备</span>
              <code
                className='max-w-44 truncate font-mono text-foreground'
                title={cluster.device_id}
              >
                {cluster.device_id}
              </code>
              <CopyIdButton value={cluster.device_id} label='设备 ID' />
              <BanStatusPill
                ban={cluster.device_ban}
                tierLabel={cluster.device_ban?.tier_label}
                violations={cluster.device_ban?.violations}
                nowMs={nowMs}
              />
              <QuickBanActions
                subjectLabel='设备'
                active={deviceBadge.active}
                pending={pending}
                onBlock={(minutes) =>
                  onBlockDevice(cluster.device_id!, minutes)
                }
                onUnblock={() =>
                  onUnblockDevice(
                    cluster.device_ban?.subject_key || cluster.device_id!
                  )
                }
              />
            </div>
          ) : null}

          {cluster.session_id ? (
            <div className='flex flex-wrap items-center gap-1.5 text-xs'>
              <span className='text-[var(--text-tertiary)]'>会话</span>
              <code
                className='max-w-44 truncate font-mono text-foreground'
                title={cluster.session_id}
              >
                {cluster.session_id}
              </code>
              <CopyIdButton value={cluster.session_id} label='会话 ID' />
              <BanStatusPill ban={cluster.session_ban} nowMs={nowMs} />
              <QuickBanActions
                subjectLabel='会话'
                active={sessionBadge.active}
                pending={pending}
                onBlock={(minutes) =>
                  onBlockSession(cluster.session_id!, minutes)
                }
                onUnblock={() => onUnblockSession(cluster.session_id!)}
              />
            </div>
          ) : null}
        </div>

        <div className='flex shrink-0 items-center gap-1.5'>
          {cluster.auto_rule_id && cluster.auto_rule_status !== 'disabled' ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={pending}
              onClick={() => onDisableAutoRule(cluster.auto_rule_id!)}
              className='h-6 cursor-pointer px-2 text-[11px] text-[var(--status-warn)] hover:text-[var(--status-warn)]'
            >
              停用自动规则
            </Button>
          ) : null}
          {cluster.sample_request_id ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={pending}
              onClick={() =>
                onOpenRequest(cluster.sample_request_id!, cluster.session_id)
              }
              className='h-6 cursor-pointer px-2 text-[11px]'
            >
              <ExternalLink className='size-3' aria-hidden='true' />
              查看原请求
            </Button>
          ) : null}
        </div>
      </div>
    </li>
  )
}

function PassReasonsSummary({
  passes,
  passed,
}: {
  passes: Array<{ by: string; count: number }> | undefined
  passed: number
}) {
  const counts = new Map<string, number>()
  for (const row of passes ?? []) {
    counts.set(row.by, (counts.get(row.by) ?? 0) + row.count)
  }
  const reasons = Object.entries(PASS_REASONS).filter(([reason]) =>
    counts.has(reason)
  )
  if (!reasons.length) {
    return <p className='text-xs text-muted-foreground'>暂无放行原因统计。</p>
  }
  return (
    <ul className='divide-y divide-[var(--hairline)] rounded-lg border'>
      {reasons.map(([reason, { label }]) => {
        const count = counts.get(reason) ?? 0
        return (
          <li
            key={reason}
            className='flex items-center justify-between gap-2 px-3 py-2 text-xs'
          >
            <span className='text-foreground'>{label}</span>
            <span className='font-mono text-muted-foreground tabular-nums'>
              {count.toLocaleString()} ({share(count, passed)})
            </span>
          </li>
        )
      })}
    </ul>
  )
}

function inferStageFromRow(row: UsageLogRow): AggregatedRiskCluster['stage'] {
  if (
    row.upstreamStatus != null &&
    [400, 401, 403, 422].includes(row.upstreamStatus)
  ) {
    const action = row.errorDetails?.upstream_400_action
    return action === 'skipped' ? 'upstream_400_exempt' : 'upstream_400_refusal'
  }
  const kind = feedKindOf(row)
  if (kind === 'refusal') return 'tier1_refusal'
  if (kind === 'jev') return 'tier3_jev'
  if (kind === 'distill' || kind === 'hard-regex') {
    if (
      typeof row.errorDetails?.auto_rule_id === 'string' &&
      row.errorDetails.auto_rule_id
    ) {
      return 'tier2_auto'
    }
    return 'tier2_hard'
  }
  return 'upstream_400_refusal'
}
