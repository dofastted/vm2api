import { useEffect, useId, useRef, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { NotifyDeliveryItem } from '@/types/panel-routing'
import { RefreshCw, X } from 'lucide-react'
import { fmtExpiresAt } from '@/lib/format'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { StatusMark } from '@/components/status-mark'
import { notifyDeliveriesQueryOptions } from '@/features/settings/queries'

export type AuditFilterKey = '' | 'sent' | 'suppressed' | 'merged' | 'failed'

const FILTER_OPTIONS: { key: AuditFilterKey; label: string }[] = [
  { key: '', label: '全部' },
  { key: 'sent', label: '已发送' },
  { key: 'suppressed', label: '已拦截' },
  { key: 'merged', label: '已合并' },
  { key: 'failed', label: '失败' },
]

const DECISION_BADGE: Record<
  string,
  { label: string; tone: 'ok' | 'warn' | 'caution' | 'bad' | 'none' }
> = {
  sent: { label: '已发送', tone: 'ok' },
  failed: { label: '发送失败', tone: 'bad' },
  merged: { label: '聚合合并', tone: 'caution' },
  suppressed_debounce: { label: '防抖拦截', tone: 'none' },
  suppressed_dedup: { label: '去重拦截', tone: 'none' },
  suppressed_cooldown: { label: '冷却拦截', tone: 'warn' },
  suppressed_quiet_hours: { label: '静默拦截', tone: 'warn' },
  skipped_healthy: { label: '健康跳过', tone: 'none' },
}

type Props = {
  filter: AuditFilterKey
  onFilterChange: (next: AuditFilterKey) => void
  selected?: NotifyDeliveryItem | null
  onSelect?: (next: NotifyDeliveryItem | null) => void
}

export function NotifyAuditTable({
  filter,
  onFilterChange,
  selected: controlledSelected,
  onSelect,
}: Props) {
  const [localSelected, setLocalSelected] = useState<NotifyDeliveryItem | null>(
    null
  )
  const selected =
    controlledSelected !== undefined ? controlledSelected : localSelected
  const setSelected = onSelect ?? setLocalSelected
  const detailId = useId()
  const detailHeadingRef = useRef<HTMLDivElement>(null)
  const lastRowTriggerRef = useRef<HTMLButtonElement | null>(null)
  const openedByClickRef = useRef(false)
  useEffect(() => {
    if (selected && openedByClickRef.current) {
      openedByClickRef.current = false
      detailHeadingRef.current?.focus()
    }
  }, [selected])
  const deliveriesQuery = useQuery(
    notifyDeliveriesQueryOptions({
      decision: filter || undefined,
      limit: 50,
    })
  )

  const items = deliveriesQuery.data?.items || []

  return (
    <Card>
      <CardHeader className='flex flex-row flex-wrap items-center justify-between gap-2 pb-3'>
        <div>
          <CardTitle className='text-sm font-medium'>推送审计日志</CardTitle>
          <p className='mt-0.5 text-xs text-muted-foreground'>
            记录每一次告警评估的发送、拦截、聚合与恢复原因（保留 30 天）
          </p>
        </div>
        <div className='flex flex-wrap items-center gap-2'>
          <div
            className='inline-flex flex-wrap rounded-md border bg-muted/40 p-0.5'
            role='group'
            aria-label='推送审计决策筛选'
          >
            {FILTER_OPTIONS.map((opt) => (
              <button
                key={opt.key || 'all'}
                type='button'
                aria-pressed={filter === opt.key}
                onClick={() => onFilterChange(opt.key)}
                className={`min-h-7 rounded-xs px-2.5 py-1 text-xs font-medium transition-colors focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring pointer-coarse:min-h-11 ${
                  filter === opt.key
                    ? 'bg-background text-foreground shadow-xs'
                    : 'text-muted-foreground hover:text-foreground'
                }`}
              >
                {opt.label}
              </button>
            ))}
          </div>
          <Tooltip>
            <TooltipTrigger asChild>
              <Button
                type='button'
                size='sm'
                variant='outline'
                aria-label='刷新审计日志'
                disabled={deliveriesQuery.isFetching}
                onClick={() => deliveriesQuery.refetch()}
              >
                <RefreshCw
                  className={`h-3.5 w-3.5 ${deliveriesQuery.isFetching ? 'motion-safe:animate-spin' : ''}`}
                  aria-hidden='true'
                />
              </Button>
            </TooltipTrigger>
            <TooltipContent>刷新审计日志</TooltipContent>
          </Tooltip>
        </div>
      </CardHeader>

      <CardContent className='space-y-3'>
        {deliveriesQuery.isError && (
          <div
            role='alert'
            className='flex items-center justify-between rounded-md border border-destructive/40 bg-destructive/5 px-3 py-2 text-xs text-destructive'
          >
            <span>
              审计日志加载失败：
              {deliveriesQuery.error instanceof Error
                ? deliveriesQuery.error.message
                : '请稍后重试'}
            </span>
            <Button
              type='button'
              size='sm'
              variant='outline'
              onClick={() => deliveriesQuery.refetch()}
            >
              重试
            </Button>
          </div>
        )}

        {deliveriesQuery.isLoading ? (
          <div
            role='status'
            aria-busy='true'
            aria-label='正在加载审计日志'
            className='space-y-2'
          >
            {[1, 2, 3, 4].map((i) => (
              <div
                key={i}
                data-slot='skeleton'
                className='h-9 rounded bg-muted/50'
              />
            ))}
          </div>
        ) : items.length === 0 ? (
          <div className='rounded-md border border-dashed px-4 py-8 text-center text-xs text-muted-foreground'>
            当前筛选条件下暂无推送或拦截记录
          </div>
        ) : (
          <div className='overflow-x-auto rounded-md border'>
            <table className='w-full text-xs'>
              <caption className='sr-only'>推送审计日志列表</caption>
              <thead>
                <tr className='border-b bg-muted/35 text-muted-foreground'>
                  <th scope='col' className='px-3 py-2 text-left font-medium'>
                    时间
                  </th>
                  <th scope='col' className='px-3 py-2 text-left font-medium'>
                    事件 / 标题
                  </th>
                  <th scope='col' className='px-2.5 py-2 text-left font-medium'>
                    级别
                  </th>
                  <th scope='col' className='px-2.5 py-2 text-left font-medium'>
                    决策
                  </th>
                  <th scope='col' className='px-3 py-2 text-left font-medium'>
                    原因说明
                  </th>
                  <th scope='col' className='px-3 py-2 text-right font-medium'>
                    耗时
                  </th>
                </tr>
              </thead>
              <tbody className='divide-y'>
                {items.map((row) => {
                  const badge = DECISION_BADGE[row.decision] || {
                    label: row.decision,
                    tone: 'none' as const,
                  }
                  const isActive = selected?.id === row.id
                  return (
                    <tr
                      key={row.id}
                      className={`transition-colors hover:bg-muted/35 ${
                        isActive ? 'bg-muted/50' : ''
                      }`}
                    >
                      <td className='px-3 py-2 whitespace-nowrap text-muted-foreground tabular-nums'>
                        {fmtExpiresAt(row.created_at)}
                      </td>
                      <td className='max-w-[220px] truncate px-3 py-2 font-medium text-foreground'>
                        <button
                          type='button'
                          aria-expanded={isActive}
                          aria-controls={detailId}
                          onClick={(e) => {
                            lastRowTriggerRef.current = e.currentTarget
                            openedByClickRef.current = !isActive
                            setSelected(isActive ? null : row)
                          }}
                          className='max-w-full truncate text-left underline-offset-2 hover:underline focus-visible:rounded-xs focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring'
                        >
                          {row.title || row.event_type}
                        </button>
                      </td>
                      <td className='px-2.5 py-2 text-muted-foreground uppercase tabular-nums'>
                        {row.severity}
                      </td>
                      <td className='px-2.5 py-2 whitespace-nowrap'>
                        <StatusMark
                          tone={{
                            key: `dec-${row.id}`,
                            cls: badge.tone,
                            text: badge.label,
                          }}
                          variant='pill'
                        />
                      </td>
                      <td className='max-w-[280px] truncate px-3 py-2 text-muted-foreground'>
                        {row.error_message || row.reason || '—'}
                      </td>
                      <td className='px-3 py-2 text-right whitespace-nowrap text-muted-foreground tabular-nums'>
                        {row.latency_ms == null ? '—' : `${row.latency_ms}ms`}
                      </td>
                    </tr>
                  )
                })}
              </tbody>
            </table>
          </div>
        )}

        {/* Detail Drawer */}
        {selected && (
          <div
            id={detailId}
            className='rounded-lg border bg-muted/25 p-3.5 text-xs'
          >
            <div className='mb-2 flex items-center justify-between gap-2'>
              <div
                ref={detailHeadingRef}
                tabIndex={-1}
                className='font-medium text-foreground focus:outline-none'
              >
                审计详情 · {selected.title || selected.event_type}
              </div>
              <Button
                type='button'
                size='sm'
                variant='ghost'
                aria-label='关闭详情'
                onClick={() => {
                  setSelected(null)
                  lastRowTriggerRef.current?.focus()
                }}
              >
                <X className='h-3.5 w-3.5' aria-hidden='true' />
              </Button>
            </div>
            <div className='grid gap-2 text-muted-foreground tabular-nums sm:grid-cols-3'>
              <div>
                指纹：
                <code className='text-foreground'>{selected.fingerprint}</code>
              </div>
              <div>
                平台：
                <code className='text-foreground'>{selected.platform}</code>
              </div>
              <div>
                渠道 / 合并数：
                <code className='text-foreground'>
                  {selected.channel} × {selected.merged_count}
                </code>
              </div>
            </div>
            {selected.reason && (
              <div className='mt-2 text-muted-foreground'>
                决策原因：
                <span className='text-foreground'>{selected.reason}</span>
              </div>
            )}
            {selected.error_message && (
              <div
                role='alert'
                className='mt-2 rounded border border-destructive/40 bg-destructive/5 px-2.5 py-1.5 text-destructive'
              >
                错误信息：{selected.error_message}
              </div>
            )}
            {selected.payload_preview && (
              <pre className='mt-2.5 max-h-56 overflow-auto rounded-md border bg-background p-2.5 font-mono text-[11px] leading-relaxed whitespace-pre-wrap text-foreground'>
                {selected.payload_preview}
              </pre>
            )}
          </div>
        )}
      </CardContent>
    </Card>
  )
}
