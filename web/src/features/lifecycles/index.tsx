import { useMemo, useState, type ReactNode } from 'react'
import { useQuery } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import type {
  CredentialLifecycleEvent,
  CredentialLifecycleOverviewSummary,
  CredentialLifecycleProvider,
  CredentialLifecycleSummary,
} from '@/types/panel-vm'
import {
  Activity,
  ArrowLeftRight,
  ChevronLeft,
  ChevronRight,
  Clock,
  DollarSign,
  Eye,
  Import,
  RefreshCw,
  RotateCcw,
  Search,
  ShieldAlert,
  UserMinus,
} from 'lucide-react'
import { fmtAgo, fmtExpiresAt, fmtNum, fmtUsd } from '@/lib/format'
import { cn } from '@/lib/utils'
import { formatLifecycleDuration } from '@/lib/vm-usage'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { PageHeader } from '@/components/page-header'
import { PlatformChip } from '@/components/platform-chip'
import { meQueryOptions } from '@/features/auth/queries'
import { CardMore } from '@/features/mobile/card-more'
import { BentoCard } from '@/features/statistics/bento'
import {
  EVENT_TYPE_FILTER_OPTIONS,
  lifecycleActorLabel,
  lifecycleEndReasonLabel,
  lifecycleEventTypeMeta,
  lifecycleLoadSourceLabel,
  lifecycleProviderKind,
  lifecycleProviderLabel,
  lifecycleStatusMeta,
  lifecycleVmRouteId,
  resolveActiveLifecycleHealth,
} from './labels'
import { LifecycleDetailSheet } from './lifecycle-detail-sheet'
import {
  credentialLifecycleEventsQueryOptions,
  credentialLifecyclesQueryOptions,
  lifecycleRefreshOptions,
} from './queries'

export type LifecycleViewTab = 'ledger' | 'events'
export type LifecycleTimeRange = 'today' | '7d' | '30d' | 'all'
export type LifecycleProviderFilter = '' | CredentialLifecycleProvider
export type LifecycleSortOption =
  'loaded_at_desc' | 'ended_at_desc' | 'total_cost_desc' | 'requests_desc'

const TIME_RANGES: ReadonlyArray<{ value: LifecycleTimeRange; label: string }> =
  [
    { value: 'today', label: '今日' },
    { value: '7d', label: '7 天' },
    { value: '30d', label: '30 天' },
    { value: 'all', label: '全部' },
  ]

const PROVIDER_CHIPS: ReadonlyArray<{
  value: LifecycleProviderFilter
  label: string
}> = [
  { value: '', label: '全部平台' },
  { value: 'anthropic', label: 'Claude' },
  { value: 'openai', label: 'Codex' },
  { value: 'gemini', label: 'Gemini' },
]

const STATUS_OPTIONS: ReadonlyArray<{ value: string; label: string }> = [
  { value: 'all', label: '全部状态' },
  { value: 'active', label: '使用中' },
  { value: 'revoked,banned', label: '吊销 / 封禁' },
  { value: 'revoked', label: '已吊销' },
  { value: 'banned', label: '已封禁' },
  { value: 'swapped', label: '已换号' },
  { value: 'unloaded', label: '已卸载' },
  { value: 'disabled', label: '已停用' },
  { value: 'deleted', label: '已删除' },
  { value: 'migrated', label: '已迁移' },
]

const SORT_OPTIONS: ReadonlyArray<{
  value: LifecycleSortOption
  label: string
}> = [
  { value: 'loaded_at_desc', label: '最新导入' },
  { value: 'ended_at_desc', label: '最近结束' },
  { value: 'total_cost_desc', label: '费用最高' },
  { value: 'requests_desc', label: '请求最多' },
]

const PAGE_SIZES = [20, 50, 100] as const

export function resolveRangeSince(
  range: LifecycleTimeRange,
  nowMs: number = Date.now()
): string | undefined {
  if (range === 'all') return undefined
  if (range === 'today') {
    const start = new Date(nowMs)
    start.setHours(0, 0, 0, 0)
    return start.toISOString()
  }
  const days = range === '7d' ? 7 : 30
  return new Date(nowMs - days * 86_400_000).toISOString()
}

function successRatePct(requests: number, success: number): string {
  if (!requests || requests <= 0) return '—'
  return `${((success / requests) * 100).toFixed(1)}%`
}

function KpiCard({
  title,
  value,
  sub,
  icon,
  tone = 'default',
  active = false,
  onClick,
  testId,
}: {
  title: string
  value: string
  sub: string
  icon: ReactNode
  tone?: 'default' | 'ok' | 'bad' | 'warn' | 'blue'
  active?: boolean
  onClick?: () => void
  testId?: string
}) {
  const iconCls =
    tone === 'ok'
      ? 'bg-[color:var(--status-ok-bg)] text-[color:var(--status-ok)]'
      : tone === 'bad'
        ? 'bg-[color:var(--status-bad-bg)] text-[color:var(--status-bad)]'
        : tone === 'warn'
          ? 'bg-[color:var(--status-warn-bg)] text-[color:var(--status-warn)]'
          : tone === 'blue'
            ? 'bg-blue-500/10 text-blue-600 dark:text-blue-400'
            : 'bg-primary/10 text-primary'

  const content = (
    <BentoCard
      className={cn(
        'h-full p-4 md:p-4',
        onClick &&
          'cursor-pointer hover:-translate-y-0.5 hover:border-primary/40 hover:shadow-md',
        active &&
          (tone === 'bad'
            ? 'border-[color:var(--status-bad)]/60 ring-2 ring-[color:var(--status-bad)]/25'
            : 'border-primary/60 ring-2 ring-primary/20')
      )}
    >
      <div className='flex items-start justify-between gap-2'>
        <span className='text-xs font-medium text-muted-foreground'>
          {title}
        </span>
        <span
          className={cn(
            'inline-flex size-7 shrink-0 items-center justify-center rounded-lg',
            iconCls
          )}
        >
          {icon}
        </span>
      </div>
      <div
        className={cn(
          'mt-2 font-mono text-2xl font-bold tracking-tight tabular-nums',
          tone === 'bad' && 'text-[color:var(--status-bad)]'
        )}
      >
        {value}
      </div>
      <div className='mt-1 truncate text-[11.5px] text-muted-foreground tabular-nums max-md:whitespace-normal'>
        {sub}
      </div>
    </BentoCard>
  )

  if (!onClick) {
    return <div data-kpi={testId}>{content}</div>
  }
  return (
    <button
      type='button'
      data-kpi={testId}
      aria-pressed={active}
      onClick={onClick}
      className='block w-full rounded-2xl text-left focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none'
    >
      {content}
    </button>
  )
}

function KpiSummaryStrip({
  summary,
  loading,
  statusFilter,
  providerFilter,
  onToggleStatus,
  onSelectProvider,
}: {
  summary?: CredentialLifecycleOverviewSummary | null
  loading: boolean
  statusFilter: string
  providerFilter: LifecycleProviderFilter
  onToggleStatus: (next: string) => void
  onSelectProvider: (next: LifecycleProviderFilter) => void
}) {
  const byStatus = summary?.by_status
  const totals = summary?.totals
  const deadTotal = summary?.dead_total ?? 0
  const revokedCount = byStatus?.revoked ?? 0
  const bannedCount = byStatus?.banned ?? 0
  const unloadedDeleted =
    (byStatus?.unloaded ?? 0) +
    (byStatus?.deleted ?? 0) +
    (byStatus?.disabled ?? 0)
  const swappedMigrated = (byStatus?.swapped ?? 0) + (byStatus?.migrated ?? 0)
  const deadActive =
    statusFilter === 'revoked,banned' || statusFilter === 'dead'
  const activeSelected = statusFilter === 'active'
  const dash = loading && !summary ? '…' : '0'

  return (
    <div className='space-y-3'>
      <div className='grid grid-cols-1 gap-3 max-md:grid-cols-2 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-6'>
        <KpiCard
          testId='total-imported'
          title='累计导入'
          value={summary ? fmtNum(summary.total_imported) : dash}
          sub={
            summary
              ? `去重 ${fmtNum(summary.distinct_accounts)} 个账号`
              : '加载汇总中…'
          }
          icon={<Import className='size-4' />}
          tone='blue'
        />
        <KpiCard
          testId='active'
          title='当前活跃'
          value={summary ? fmtNum(byStatus?.active ?? 0) : dash}
          sub={activeSelected ? '已筛选使用中（点击还原）' : '点击筛选使用中'}
          icon={<Activity className='size-4' />}
          tone='ok'
          active={activeSelected}
          onClick={() => onToggleStatus(activeSelected ? 'all' : 'active')}
        />
        <KpiCard
          testId='dead'
          title='吊销 / 封禁'
          value={summary ? fmtNum(deadTotal) : dash}
          sub={
            summary
              ? `吊销 ${fmtNum(revokedCount)} · 封禁 ${fmtNum(bannedCount)}`
              : '点击一键筛选异常'
          }
          icon={<ShieldAlert className='size-4' />}
          tone='bad'
          active={deadActive}
          onClick={() => onToggleStatus(deadActive ? 'all' : 'revoked,banned')}
        />
        <KpiCard
          testId='unloaded'
          title='注销 / 卸载 / 停用'
          value={summary ? fmtNum(unloadedDeleted) : dash}
          sub={
            summary
              ? `卸载 ${fmtNum(byStatus?.unloaded ?? 0)} · 删除 ${fmtNum(byStatus?.deleted ?? 0)} · 停用 ${fmtNum(byStatus?.disabled ?? 0)}`
              : '—'
          }
          icon={<UserMinus className='size-4' />}
        />
        <KpiCard
          testId='swapped'
          title='换号 / 迁移'
          value={summary ? fmtNum(swappedMigrated) : dash}
          sub={
            summary
              ? `换号 ${fmtNum(byStatus?.swapped ?? 0)} · 迁移 ${fmtNum(byStatus?.migrated ?? 0)}`
              : '—'
          }
          icon={<ArrowLeftRight className='size-4' />}
          tone='warn'
        />
        <KpiCard
          testId='cost'
          title='累计请求与费用'
          value={
            summary
              ? fmtUsd(totals?.actual_cost ?? totals?.total_cost ?? 0, 2)
              : dash
          }
          sub={
            summary
              ? `${fmtNum(totals?.requests ?? 0)} 请求${Number(totals?.billed_requests || 0) > 0 ? `（计费 ${fmtNum(Number(totals?.billed_requests || 0))}）` : ''} (${successRatePct(totals?.requests ?? 0, totals?.success_requests ?? 0)}) · ${fmtNum(totals?.total_tokens ?? 0)} tok`
              : '—'
          }
          icon={<DollarSign className='size-4' />}
        />
      </div>

      {summary?.by_provider ? (
        <div
          aria-label='分平台生命周期汇总'
          className='flex flex-wrap items-center gap-2'
        >
          {(['anthropic', 'openai', 'gemini'] as const).map((prov) => {
            const counts = summary.by_provider[prov]
            if (!counts) return null
            if (providerFilter && providerFilter !== prov) return null
            const selected = providerFilter === prov
            return (
              <button
                key={prov}
                type='button'
                aria-pressed={selected}
                onClick={() => onSelectProvider(selected ? '' : prov)}
                className={cn(
                  'relative inline-flex min-h-6 items-center gap-2 rounded-lg border px-2.5 py-1.5 text-xs transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2 pointer-coarse:after:content-[""]',
                  selected
                    ? 'border-primary/60 bg-primary/10 text-foreground'
                    : 'border-border/60 bg-card/60 text-muted-foreground hover:border-border hover:bg-muted/50 hover:text-foreground'
                )}
              >
                <PlatformChip kind={lifecycleProviderKind(prov)} />
                <span className='font-mono tabular-nums'>
                  共 <b className='text-foreground'>{fmtNum(counts.total)}</b>
                </span>
                <span className='font-mono text-[color:var(--status-ok)] tabular-nums'>
                  活 {fmtNum(counts.active)}
                </span>
                <span className='font-mono text-[color:var(--status-bad)] tabular-nums'>
                  死 {fmtNum(counts.dead)}
                </span>
                <span className='font-mono text-muted-foreground tabular-nums'>
                  卸 {fmtNum(counts.unloaded)}
                </span>
              </button>
            )
          })}
        </div>
      ) : null}
    </div>
  )
}

function SlotCodeCell({
  slotId,
  slotCode,
  provider,
}: {
  slotId?: string | null
  slotCode?: string | null
  provider?: string | null
}) {
  const display = slotCode || slotId || '—'
  const vmId = lifecycleVmRouteId(slotId, provider)
  if (!vmId) {
    return (
      <span
        className='inline-flex rounded border border-border/70 bg-muted/50 px-1.5 py-0.5 font-mono text-[11px] text-muted-foreground tabular-nums'
        title={slotId || undefined}
      >
        {display}
      </span>
    )
  }
  return (
    <Link
      to='/vm/$id'
      params={{ id: vmId }}
      title={`查看槽位 ${display} 详情`}
      className='relative inline-flex min-h-6 items-center rounded border border-border/70 bg-muted/50 px-1.5 py-0.5 font-mono text-[11px] font-medium text-foreground tabular-nums transition-colors hover:border-primary/50 hover:bg-primary/10 hover:text-primary focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2 pointer-coarse:after:content-[""]'
    >
      {display}
    </Link>
  )
}

function LedgerTable({
  items,
  loading,
  error,
  onSelect,
}: {
  items: CredentialLifecycleSummary[]
  loading: boolean
  error: Error | null
  onSelect: (item: CredentialLifecycleSummary) => void
}) {
  if (error) {
    return (
      <div className='rounded-xl border border-[color:var(--status-bad)]/40 bg-[color:var(--status-bad-bg)] p-4 text-sm text-[color:var(--status-bad)]'>
        加载账号生命周期失败：{error.message}
      </div>
    )
  }

  return (
    <div className='overflow-hidden rounded-xl border border-border/70 bg-card/70 shadow-sm'>
      <div
        tabIndex={0}
        role='region'
        aria-label='账号生命周期台账表格'
        className='overflow-x-auto focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none'
      >
        <table className='m-cards w-full min-w-[980px] text-xs'>
          <caption className='sr-only'>账号生命周期台账列表</caption>
          <thead>
            <tr className='border-b border-border/70 bg-muted/40 text-[11px] text-muted-foreground'>
              <th scope='col' className='px-3 py-2.5 text-left font-medium'>
                槽位
              </th>
              <th scope='col' className='px-2 py-2.5 text-left font-medium'>
                平台
              </th>
              <th scope='col' className='px-3 py-2.5 text-left font-medium'>
                账号邮箱 / Key
              </th>
              <th scope='col' className='px-2 py-2.5 text-left font-medium'>
                状态
              </th>
              <th scope='col' className='px-3 py-2.5 text-left font-medium'>
                导入来源 / 时间
              </th>
              <th scope='col' className='px-3 py-2.5 text-left font-medium'>
                结束时间 / 原因
              </th>
              <th scope='col' className='px-2 py-2.5 text-right font-medium'>
                活跃时长
              </th>
              <th scope='col' className='px-2 py-2.5 text-right font-medium'>
                请求 · 成功率
              </th>
              <th scope='col' className='px-2 py-2.5 text-right font-medium'>
                Token
              </th>
              <th scope='col' className='px-3 py-2.5 text-right font-medium'>
                费用
              </th>
              <th scope='col' className='px-2 py-2.5 text-right font-medium'>
                详情
              </th>
            </tr>
          </thead>
          <tbody className='divide-y divide-[color:var(--hairline)]'>
            {loading && items.length === 0 ? (
              Array.from({ length: 5 }).map((_, i) => (
                <tr key={i}>
                  <td colSpan={11} className='px-3 py-3'>
                    <div className='h-5 animate-pulse rounded bg-muted/60 motion-reduce:animate-none' />
                  </td>
                </tr>
              ))
            ) : items.length === 0 ? (
              <tr>
                <td
                  colSpan={11}
                  className='px-4 py-10 text-center text-sm text-muted-foreground'
                >
                  当前筛选条件下暂无账号生命周期记录
                </td>
              </tr>
            ) : (
              items.map((item) => {
                const stMeta = lifecycleStatusMeta(item.status)
                const loadSrc = lifecycleLoadSourceLabel(item.load_source)
                const reqs = Number(item.requests || 0)
                const ok = Number(item.success_requests || 0)
                const endLabel = lifecycleEndReasonLabel(item.end_reason)
                const hasDetailTip = Boolean(
                  item.end_detail || item.end_reason || item.actor
                )
                const detailTipText = [
                  item.end_reason ? `原因：${endLabel}` : null,
                  item.end_detail ? `详情：${item.end_detail}` : null,
                  item.actor
                    ? `操作人：${lifecycleActorLabel(item.actor)}`
                    : null,
                ]
                  .filter(Boolean)
                  .join('\n')
                const isDead =
                  item.status === 'revoked' || item.status === 'banned'
                const activeHealth = resolveActiveLifecycleHealth(item)
                const liveStateLabel = activeHealth.reasonLabel
                const inlineReason = item.end_reason ? endLabel : liveStateLabel
                const inlineDetail =
                  item.end_detail || activeHealth.detail || null

                return (
                  <tr
                    key={item.lifecycle_id}
                    className='transition-colors hover:bg-muted/45'
                  >
                    <td
                      data-label='槽位'
                      className='px-3 py-2.5 whitespace-nowrap'
                    >
                      <SlotCodeCell
                        slotId={item.slot_id}
                        slotCode={item.slot_code}
                        provider={item.provider}
                      />
                    </td>
                    <td
                      data-label='平台'
                      className='px-2 py-2.5 whitespace-nowrap'
                    >
                      <PlatformChip
                        kind={lifecycleProviderKind(item.provider)}
                      />
                    </td>
                    <td data-m='head' className='max-w-[230px] px-3 py-2.5'>
                      <button
                        type='button'
                        onClick={() => onSelect(item)}
                        aria-label={`查看 ${item.email || item.credential_key} 生命周期详情`}
                        title={item.email || item.credential_key}
                        className='relative block min-h-6 w-full truncate rounded py-1 text-left font-medium text-foreground underline-offset-4 hover:underline focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:min-h-11 pointer-coarse:after:w-full pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2 pointer-coarse:after:content-[""]'
                      >
                        {item.email || item.credential_key}
                      </button>
                      {item.email && item.credential_key ? (
                        <div
                          className='truncate font-mono text-[10.5px] text-muted-foreground'
                          title={item.credential_key}
                        >
                          {item.credential_key}
                        </div>
                      ) : null}
                    </td>
                    <td data-m='end' className='px-2 py-2.5 whitespace-nowrap'>
                      <span
                        className={cn(
                          'inline-flex rounded-[5px] px-1.5 py-0.5 text-[11px] leading-none font-semibold',
                          stMeta.cls
                        )}
                      >
                        {stMeta.label}
                      </span>
                      {item.status === 'active' &&
                      (item.current_availability === 'unavailable' ||
                        item.current_availability === 'restricted' ||
                        liveStateLabel) ? (
                        <div
                          className={cn(
                            'mt-0.5 text-[10.5px] font-medium',
                            item.current_availability === 'restricted'
                              ? 'text-[color:var(--status-warn)]'
                              : 'text-[color:var(--status-bad)]'
                          )}
                          title={inlineDetail || liveStateLabel || undefined}
                        >
                          {liveStateLabel ||
                            (item.current_availability === 'restricted'
                              ? '受限中'
                              : '当前不可用')}
                        </div>
                      ) : null}
                    </td>
                    <td
                      data-m='more'
                      data-label='导入时间'
                      data-half
                      className='px-3 py-2.5 whitespace-nowrap'
                    >
                      <div className='font-mono text-[11px] text-foreground tabular-nums'>
                        {item.loaded_at ? fmtExpiresAt(item.loaded_at) : '—'}
                      </div>
                      {loadSrc ? (
                        <div className='mt-0.5 text-[10.5px] text-muted-foreground'>
                          {loadSrc}
                        </div>
                      ) : null}
                    </td>
                    <td
                      data-m='full'
                      data-label='结束 / 异常'
                      className='max-w-[240px] px-3 py-2.5'
                    >
                      <div className='font-mono text-[11px] whitespace-nowrap text-muted-foreground tabular-nums'>
                        {item.ended_at
                          ? fmtExpiresAt(item.ended_at)
                          : inlineReason || inlineDetail
                            ? '当前异常'
                            : '—'}
                      </div>
                      {inlineReason ? (
                        hasDetailTip ? (
                          <Tooltip>
                            <TooltipTrigger asChild>
                              <button
                                type='button'
                                onClick={() => onSelect(item)}
                                className={cn(
                                  'relative mt-0.5 block min-h-6 max-w-full truncate rounded py-0.5 text-left text-[11px] underline-offset-4 hover:underline focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none max-md:mb-2 pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:min-h-11 pointer-coarse:after:w-full pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2 pointer-coarse:after:content-[""]',
                                  isDead ||
                                    item.current_availability === 'unavailable'
                                    ? 'font-medium text-[color:var(--status-bad)]'
                                    : item.current_availability === 'restricted'
                                      ? 'font-medium text-[color:var(--status-warn)]'
                                      : 'text-muted-foreground'
                                )}
                              >
                                {inlineReason}
                              </button>
                            </TooltipTrigger>
                            <TooltipContent className='max-w-xs whitespace-pre-line'>
                              {detailTipText}
                            </TooltipContent>
                          </Tooltip>
                        ) : (
                          <div
                            className={cn(
                              'mt-0.5 truncate text-[11px]',
                              item.current_availability === 'unavailable'
                                ? 'font-medium text-[color:var(--status-bad)]'
                                : 'text-muted-foreground'
                            )}
                          >
                            {inlineReason}
                          </div>
                        )
                      ) : null}
                      {inlineDetail ? (
                        <div
                          className='mt-0.5 truncate font-mono text-[10.5px] text-muted-foreground'
                          title={inlineDetail}
                        >
                          {inlineDetail}
                        </div>
                      ) : null}
                    </td>
                    <td
                      data-m='more'
                      data-label='活跃时长'
                      className='px-2 py-2.5 text-right font-mono whitespace-nowrap text-muted-foreground tabular-nums'
                    >
                      {formatLifecycleDuration(item.active_ms)}
                    </td>
                    <td
                      data-label='请求'
                      className='px-2 py-2.5 text-right font-mono whitespace-nowrap tabular-nums'
                      title={
                        item.billed_requests != null
                          ? `总请求 ${fmtNum(reqs)} · 计费请求（含免费）${fmtNum(item.billed_requests)} · 未计费 ${fmtNum(item.unbilled_requests ?? 0)}${item.image_billed_requests ? ` · 生图 ${fmtNum(item.image_billed_requests)}` : ''}`
                          : undefined
                      }
                    >
                      <div>
                        <span className='font-medium text-foreground'>
                          {fmtNum(reqs)}
                        </span>
                        {reqs > 0 ? (
                          <span className='ml-1 text-[10.5px] text-muted-foreground max-md:ml-0 max-md:inline-block'>
                            ({successRatePct(reqs, ok)})
                          </span>
                        ) : null}
                      </div>
                      {Number(item.billed_requests || 0) > 0 ? (
                        <div className='mt-0.5 text-[10.5px] text-muted-foreground'>
                          计费 {fmtNum(Number(item.billed_requests || 0))}
                        </div>
                      ) : null}
                    </td>
                    <td
                      data-m='more'
                      data-label='Token'
                      className='px-2 py-2.5 text-right font-mono whitespace-nowrap text-muted-foreground tabular-nums'
                      title={`输入 ${fmtNum(item.input_tokens || 0)} · 输出 ${fmtNum(item.output_tokens || 0)} · 缓存读 ${fmtNum(item.cache_read_tokens || 0)} · 缓存写 ${fmtNum(item.cache_creation_tokens || 0)}`}
                    >
                      {fmtNum(item.total_tokens)}
                    </td>
                    <td
                      data-m='more'
                      data-label='费用'
                      className='px-3 py-2.5 text-right font-mono font-semibold whitespace-nowrap text-foreground tabular-nums'
                    >
                      {fmtUsd(item.actual_cost ?? item.total_cost, 2)}
                    </td>
                    <td
                      data-m='more'
                      className='px-2 py-2.5 text-right whitespace-nowrap'
                    >
                      <Button
                        type='button'
                        variant='ghost'
                        size='sm'
                        className='h-7 px-2 text-xs'
                        aria-label={`查看 ${item.email || item.slot_code || item.lifecycle_id} 详情`}
                        onClick={() => onSelect(item)}
                      >
                        <Eye aria-hidden='true' className='size-3.5' />
                        详情
                      </Button>
                    </td>
                    <CardMore
                      label={item.email || item.slot_code || item.lifecycle_id}
                    />
                  </tr>
                )
              })
            )}
          </tbody>
        </table>
      </div>
    </div>
  )
}

function EventMetaHint({ meta }: { meta: Record<string, unknown> | null }) {
  if (!meta) return null
  const dueAt = typeof meta.due_at === 'string' ? meta.due_at : null
  const delaySec =
    typeof meta.delay_sec === 'number' && Number.isFinite(meta.delay_sec)
      ? meta.delay_sec
      : null
  if (!dueAt && !delaySec) return null
  return (
    <span className='mt-0.5 inline-flex items-center gap-1 rounded bg-[color:var(--status-warn-bg)] px-1.5 py-0.5 font-mono text-[10.5px] text-[color:var(--status-warn)] tabular-nums'>
      <Clock className='size-3' aria-hidden />
      {dueAt
        ? `到期 ${fmtExpiresAt(dueAt)}`
        : `延迟 ${Math.round((delaySec ?? 0) / 60)} 分钟`}
    </span>
  )
}

function EventsTable({
  events,
  loading,
  error,
}: {
  events: CredentialLifecycleEvent[]
  loading: boolean
  error: Error | null
}) {
  const [expandedEventId, setExpandedEventId] = useState<string | null>(null)
  if (error) {
    return (
      <div className='rounded-xl border border-[color:var(--status-bad)]/40 bg-[color:var(--status-bad-bg)] p-4 text-sm text-[color:var(--status-bad)]'>
        加载生命周期事件流水失败：{error.message}
      </div>
    )
  }

  return (
    <div className='overflow-hidden rounded-xl border border-border/70 bg-card/70 shadow-sm'>
      <div
        tabIndex={0}
        role='region'
        aria-label='生命周期事件流水表格'
        className='overflow-x-auto focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none'
      >
        <table className='m-cards w-full min-w-[900px] text-xs'>
          <caption className='sr-only'>生命周期事件流水列表</caption>
          <thead>
            <tr className='border-b border-border/70 bg-muted/40 text-[11px] text-muted-foreground'>
              <th scope='col' className='px-3 py-2.5 text-left font-medium'>
                时间
              </th>
              <th scope='col' className='px-2 py-2.5 text-left font-medium'>
                事件类型
              </th>
              <th scope='col' className='px-2 py-2.5 text-left font-medium'>
                平台
              </th>
              <th scope='col' className='px-3 py-2.5 text-left font-medium'>
                槽位
              </th>
              <th scope='col' className='px-3 py-2.5 text-left font-medium'>
                账号邮箱
              </th>
              <th scope='col' className='px-3 py-2.5 text-left font-medium'>
                规范原因 / 脱敏详情
              </th>
              <th scope='col' className='px-3 py-2.5 text-left font-medium'>
                操作人
              </th>
            </tr>
          </thead>
          <tbody className='divide-y divide-[color:var(--hairline)]'>
            {loading && events.length === 0 ? (
              Array.from({ length: 5 }).map((_, i) => (
                <tr key={i}>
                  <td colSpan={7} className='px-3 py-3'>
                    <div className='h-5 animate-pulse rounded bg-muted/60 motion-reduce:animate-none' />
                  </td>
                </tr>
              ))
            ) : events.length === 0 ? (
              <tr>
                <td
                  colSpan={7}
                  className='px-4 py-10 text-center text-sm text-muted-foreground'
                >
                  当前筛选条件下暂无生命周期事件记录
                </td>
              </tr>
            ) : (
              events.map((ev) => {
                const evMeta = lifecycleEventTypeMeta(ev.event_type)
                const ago = fmtAgo(ev.created_at)
                return (
                  <tr
                    key={ev.event_id}
                    className='transition-colors hover:bg-muted/40'
                  >
                    <td
                      data-m='head'
                      className='px-3 py-2.5 font-mono text-[11px] whitespace-nowrap text-muted-foreground tabular-nums'
                      title={ago || undefined}
                    >
                      {fmtExpiresAt(ev.created_at)}
                    </td>
                    <td data-m='end' className='px-2 py-2.5 whitespace-nowrap'>
                      <span
                        className={cn(
                          'inline-flex rounded-[5px] px-1.5 py-0.5 text-[11px] leading-none font-semibold',
                          evMeta.cls
                        )}
                      >
                        {evMeta.label}
                      </span>
                    </td>
                    <td
                      data-label='平台'
                      className='px-2 py-2.5 whitespace-nowrap'
                    >
                      <PlatformChip kind={lifecycleProviderKind(ev.provider)} />
                    </td>
                    <td
                      data-label='槽位'
                      className='px-3 py-2.5 whitespace-nowrap'
                    >
                      <SlotCodeCell
                        slotId={ev.slot_id}
                        slotCode={ev.slot_code}
                        provider={ev.provider}
                      />
                    </td>
                    <td
                      data-m='full'
                      data-label='账号'
                      className='max-w-[200px] truncate px-3 py-2.5 text-foreground'
                      title={ev.email || ev.credential_key || undefined}
                    >
                      {ev.email || ev.credential_key || '—'}
                    </td>
                    <td
                      data-m='full'
                      data-label='原因'
                      className='max-w-[320px] px-3 py-2.5'
                    >
                      <div className='flex flex-wrap items-center gap-1.5'>
                        <span className='font-medium text-foreground'>
                          {ev.reason ? lifecycleEndReasonLabel(ev.reason) : '—'}
                        </span>
                        <EventMetaHint meta={ev.meta} />
                      </div>
                      {ev.detail ? (
                        <Tooltip>
                          <TooltipTrigger asChild>
                            <button
                              type='button'
                              aria-expanded={expandedEventId === ev.event_id}
                              onClick={() =>
                                setExpandedEventId((prev) =>
                                  prev === ev.event_id ? null : ev.event_id
                                )
                              }
                              className={cn(
                                'relative mt-0.5 block min-h-6 w-full rounded py-0.5 text-left font-mono text-[11px] text-muted-foreground hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:min-h-11 pointer-coarse:after:w-full pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2 pointer-coarse:after:content-[""]',
                                expandedEventId === ev.event_id
                                  ? 'break-all whitespace-normal'
                                  : 'truncate'
                              )}
                            >
                              {ev.detail}
                            </button>
                          </TooltipTrigger>
                          <TooltipContent className='max-w-md font-mono text-xs break-all'>
                            {ev.detail}
                          </TooltipContent>
                        </Tooltip>
                      ) : null}
                    </td>
                    <td
                      data-label='操作人'
                      className='px-3 py-2.5 whitespace-nowrap text-muted-foreground'
                    >
                      {lifecycleActorLabel(ev.actor)}
                    </td>
                  </tr>
                )
              })
            )}
          </tbody>
        </table>
      </div>
    </div>
  )
}

function PaginationBar({
  total,
  limit,
  offset,
  onLimitChange,
  onOffsetChange,
}: {
  total: number
  limit: number
  offset: number
  onLimitChange: (next: number) => void
  onOffsetChange: (next: number) => void
}) {
  const page = Math.floor(offset / limit) + 1
  const totalPages = Math.max(1, Math.ceil(total / limit))
  return (
    <div className='flex flex-wrap items-center justify-between gap-2 text-xs text-muted-foreground'>
      <div className='tabular-nums'>
        共 <b className='text-foreground'>{fmtNum(total)}</b> 条 · 第 {page} /{' '}
        {totalPages} 页
      </div>
      <div className='flex items-center gap-2'>
        <Select
          value={String(limit)}
          onValueChange={(v) => onLimitChange(Number(v) || 20)}
        >
          <SelectTrigger className='h-8 w-[96px] text-xs' aria-label='每页条数'>
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {PAGE_SIZES.map((size) => (
              <SelectItem key={size} value={String(size)}>
                {size} 条/页
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        <Tooltip>
          <TooltipTrigger asChild>
            <span
              tabIndex={offset <= 0 ? 0 : undefined}
              role={offset <= 0 ? 'note' : undefined}
              aria-label={offset <= 0 ? '上一页（已在第一页）' : undefined}
              className='inline-flex rounded-md focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none'
            >
              <Button
                type='button'
                variant='outline'
                size='sm'
                className='h-8 px-2'
                disabled={offset <= 0}
                onClick={() => onOffsetChange(Math.max(0, offset - limit))}
                aria-label='上一页'
              >
                <ChevronLeft aria-hidden='true' className='size-4' />
              </Button>
            </span>
          </TooltipTrigger>
          <TooltipContent>
            {offset <= 0 ? '上一页：已在第一页' : '上一页'}
          </TooltipContent>
        </Tooltip>
        <Tooltip>
          <TooltipTrigger asChild>
            <span
              tabIndex={offset + limit >= total ? 0 : undefined}
              role={offset + limit >= total ? 'note' : undefined}
              aria-label={
                offset + limit >= total ? '下一页（已在最后一页）' : undefined
              }
              className='inline-flex rounded-md focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none'
            >
              <Button
                type='button'
                variant='outline'
                size='sm'
                className='h-8 px-2'
                disabled={offset + limit >= total}
                onClick={() => onOffsetChange(offset + limit)}
                aria-label='下一页'
              >
                <ChevronRight aria-hidden='true' className='size-4' />
              </Button>
            </span>
          </TooltipTrigger>
          <TooltipContent>
            {offset + limit >= total ? '下一页：已在最后一页' : '下一页'}
          </TooltipContent>
        </Tooltip>
      </div>
    </div>
  )
}

export function LifecyclesPage() {
  const [view, setView] = useState<LifecycleViewTab>('ledger')
  const [provider, setProvider] = useState<LifecycleProviderFilter>('')
  const [status, setStatus] = useState<string>('all')
  const [eventType, setEventType] = useState<string>('all')
  const [timeRange, setTimeRange] = useState<LifecycleTimeRange>('30d')
  const [sort, setSort] = useState<LifecycleSortOption>('loaded_at_desc')
  const [searchInput, setSearchInput] = useState('')
  const [searchQuery, setSearchQuery] = useState('')
  const [limit, setLimit] = useState<number>(20)
  const [offset, setOffset] = useState<number>(0)
  const [selectedId, setSelectedId] = useState<string | null>(null)
  const me = useQuery(meQueryOptions())
  const tenant = me.data?.role !== 'admin' && me.data?.role !== 'super'
  const refresh = lifecycleRefreshOptions(tenant)

  const since = useMemo(() => resolveRangeSince(timeRange), [timeRange])

  const ledgerParams = useMemo(
    () => ({
      provider: provider || undefined,
      status: status === 'all' ? undefined : status,
      q: searchQuery || undefined,
      since,
      time_field: 'active' as const,
      sort,
      limit,
      offset,
      include_summary: 1 as const,
    }),
    [provider, status, searchQuery, since, sort, limit, offset]
  )

  const eventsParams = useMemo(
    () => ({
      provider: provider || undefined,
      event_type: eventType === 'all' ? undefined : eventType,
      q: searchQuery || undefined,
      since,
      limit,
      offset,
    }),
    [provider, eventType, searchQuery, since, limit, offset]
  )

  const lifecyclesQuery = useQuery({
    ...credentialLifecyclesQueryOptions(ledgerParams),
    ...refresh,
  })
  const eventsQuery = useQuery({
    ...credentialLifecycleEventsQueryOptions(eventsParams, view === 'events'),
    ...refresh,
  })
  const selected =
    lifecyclesQuery.data?.lifecycles.find(
      (row) => row.lifecycle_id === selectedId
    ) ?? null
  if (selectedId && !selected) setSelectedId(null)

  const hasFilters =
    Boolean(provider) ||
    status !== 'all' ||
    eventType !== 'all' ||
    timeRange !== '30d' ||
    Boolean(searchQuery)

  const resetFilters = () => {
    setProvider('')
    setStatus('all')
    setEventType('all')
    setTimeRange('30d')
    setSort('loaded_at_desc')
    setSearchInput('')
    setSearchQuery('')
    setOffset(0)
  }

  const refreshActive = () => {
    void lifecyclesQuery.refetch()
    if (view === 'events') void eventsQuery.refetch()
  }

  const byEventType = eventsQuery.data?.by_event_type ?? {}
  const activeTotal =
    view === 'ledger'
      ? (lifecyclesQuery.data?.total ?? 0)
      : (eventsQuery.data?.total ?? 0)
  const isFetching =
    lifecyclesQuery.isFetching || (view === 'events' && eventsQuery.isFetching)

  return (
    <PageHeader
      title='账号生命周期'
      description='查看凭证导入、换号、吊销、封禁与自动关机记录。普通租户仅可查看当前分配给自己的槽位中属于本人的记录。'
      fluid
      extra={
        <div className='flex items-center gap-2'>
          <Button
            type='button'
            variant='outline'
            size='sm'
            loading={isFetching}
            onClick={refreshActive}
          >
            <RefreshCw aria-hidden='true' className='size-3.5' />
            刷新
          </Button>
        </div>
      }
    >
      <div className='space-y-4'>
        <KpiSummaryStrip
          summary={lifecyclesQuery.data?.summary}
          loading={lifecyclesQuery.isLoading}
          statusFilter={status}
          providerFilter={provider}
          onToggleStatus={(next) => {
            setStatus(next)
            setView('ledger')
            setOffset(0)
          }}
          onSelectProvider={(next) => {
            setProvider(next)
            setOffset(0)
          }}
        />

        <Tabs
          value={view}
          onValueChange={(next) => {
            setView(next as LifecycleViewTab)
            setOffset(0)
          }}
          className='gap-4'
        >
          <div className='rounded-xl border border-border/70 bg-card/70 p-3 shadow-sm'>
            <div className='flex flex-wrap items-center justify-between gap-3'>
              <TabsList aria-label='生命周期视图'>
                <TabsTrigger value='ledger'>账号台账</TabsTrigger>
                <TabsTrigger value='events'>事件流水</TabsTrigger>
              </TabsList>

              <div
                role='group'
                aria-label='平台筛选'
                className='flex flex-wrap items-center gap-1'
              >
                {PROVIDER_CHIPS.map((chip) => {
                  const active = provider === chip.value
                  return (
                    <button
                      key={chip.value || 'all'}
                      type='button'
                      aria-pressed={active}
                      onClick={() => {
                        setProvider(chip.value)
                        setOffset(0)
                      }}
                      className={cn(
                        'relative min-h-6 rounded-md border px-2.5 py-1 text-xs font-medium transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2 pointer-coarse:after:content-[""]',
                        active
                          ? 'border-primary bg-primary text-primary-foreground'
                          : 'border-border/70 bg-background/60 text-muted-foreground hover:bg-muted hover:text-foreground'
                      )}
                    >
                      {chip.label}
                    </button>
                  )
                })}
              </div>

              <div
                role='group'
                aria-label='时间范围'
                className='inline-flex overflow-hidden rounded-md border border-border/70'
              >
                {TIME_RANGES.map((item) => {
                  const active = timeRange === item.value
                  return (
                    <button
                      key={item.value}
                      type='button'
                      aria-pressed={active}
                      onClick={() => {
                        setTimeRange(item.value)
                        setOffset(0)
                      }}
                      className={cn(
                        'relative min-h-6 px-2.5 py-1 text-xs font-medium transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2 pointer-coarse:after:content-[""]',
                        active
                          ? 'bg-foreground text-background'
                          : 'bg-background/60 text-muted-foreground hover:bg-muted hover:text-foreground'
                      )}
                    >
                      {item.label}
                    </button>
                  )
                })}
              </div>
            </div>

            <div className='mt-3 flex flex-wrap items-center gap-2 border-t border-border/50 pt-3'>
              {view === 'ledger' ? (
                <>
                  <Select
                    value={status}
                    onValueChange={(next) => {
                      setStatus(next)
                      setOffset(0)
                    }}
                  >
                    <SelectTrigger
                      className='h-8 w-[148px] text-xs'
                      aria-label='状态筛选'
                    >
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      {STATUS_OPTIONS.map((opt) => (
                        <SelectItem key={opt.value} value={opt.value}>
                          {opt.label}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>

                  <Select
                    value={sort}
                    onValueChange={(next) => {
                      setSort(next as LifecycleSortOption)
                      setOffset(0)
                    }}
                  >
                    <SelectTrigger
                      className='h-8 w-[132px] text-xs'
                      aria-label='排序方式'
                    >
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      {SORT_OPTIONS.map((opt) => (
                        <SelectItem key={opt.value} value={opt.value}>
                          {opt.label}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </>
              ) : (
                <Select
                  value={eventType}
                  onValueChange={(next) => {
                    setEventType(next)
                    setOffset(0)
                  }}
                >
                  <SelectTrigger
                    className='h-8 w-[180px] text-xs'
                    aria-label='事件类型筛选'
                  >
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value='all'>全部事件类型</SelectItem>
                    {EVENT_TYPE_FILTER_OPTIONS.map((evType) => {
                      const meta = lifecycleEventTypeMeta(evType)
                      const count = byEventType[evType]
                      return (
                        <SelectItem key={evType} value={evType}>
                          {meta.label}
                          {count ? ` (${count})` : ''}
                        </SelectItem>
                      )
                    })}
                  </SelectContent>
                </Select>
              )}

              <search className='flex min-w-[220px] flex-1 sm:max-w-sm'>
                <form
                  autoComplete='off'
                  className='flex flex-1 items-center gap-1.5'
                  onSubmit={(e) => {
                    e.preventDefault()
                    setSearchQuery(searchInput.trim())
                    setOffset(0)
                  }}
                >
                  <div className='relative flex-1'>
                    <Search
                      className='pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground'
                      aria-hidden
                    />
                    <Input
                      value={searchInput}
                      onChange={(e) => setSearchInput(e.target.value)}
                      placeholder='搜索邮箱 / 槽位码 / 原因…'
                      aria-label='搜索邮箱、槽位码或原因'
                      className='h-8 pl-8 text-xs'
                    />
                  </div>
                  <Button
                    type='submit'
                    size='sm'
                    variant='secondary'
                    className='h-8'
                  >
                    搜索
                  </Button>
                </form>
              </search>

              {hasFilters ? (
                <Button
                  type='button'
                  variant='ghost'
                  size='sm'
                  className='h-8 text-xs text-muted-foreground'
                  onClick={resetFilters}
                >
                  <RotateCcw aria-hidden='true' className='size-3.5' />
                  重置筛选
                </Button>
              ) : null}

              {provider ? (
                <span className='ms-auto hidden text-xs text-muted-foreground sm:inline'>
                  当前平台：{lifecycleProviderLabel(provider)}
                </span>
              ) : null}
            </div>
          </div>

          <TabsContent value='ledger' className='mt-0'>
            <LedgerTable
              items={lifecyclesQuery.data?.lifecycles ?? []}
              loading={lifecyclesQuery.isLoading}
              error={lifecyclesQuery.error as Error | null}
              onSelect={(row) => setSelectedId(row.lifecycle_id)}
            />
          </TabsContent>
          <TabsContent value='events' className='mt-0'>
            <EventsTable
              events={eventsQuery.data?.events ?? []}
              loading={eventsQuery.isLoading}
              error={eventsQuery.error as Error | null}
            />
          </TabsContent>
        </Tabs>

        <PaginationBar
          total={activeTotal}
          limit={limit}
          offset={offset}
          onLimitChange={(next) => {
            setLimit(next)
            setOffset(0)
          }}
          onOffsetChange={setOffset}
        />
      </div>

      <LifecycleDetailSheet
        record={selected}
        tenant={tenant}
        onOpenChange={(open) => {
          if (!open) setSelectedId(null)
        }}
      />
    </PageHeader>
  )
}
