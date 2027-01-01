import type { ReactNode } from 'react'
import { useInfiniteQuery, useQueryClient } from '@tanstack/react-query'
import { RefreshCw } from 'lucide-react'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Fold } from './blocks'
import { usageMoney } from './jev-usage-format'
import { jevKeyStatusTone } from './model'

type Counts = {
  requests: number
  successful: number
  input_tokens: number
  output_tokens: number
  unknown_usage_requests: number
  estimated_cost_nano_usd: number
  unknown_cost_requests: number
}
type Cursor = { created_at: string; id: string }
type UsageRow = {
  id: string
  created_at: string
  request_id: string
  model: string
  key_fingerprint: string
  http_status: number | null
  outcome: string
  duration_ms: number
  input_tokens: number | null
  output_tokens: number | null
  estimated_cost_nano_usd: number | null
}
type KeyUsage = {
  masked_key: string
  number: number
  key_fingerprint: string
  retired: boolean
  paused_reason?: 'auth' | 'rate_limited' | 'overloaded' | null
  seconds_left?: number | null
  last_probe_success_at?: string | null
  last_business_success_at?: string | null
  next_retry_at?: string | null
  requests: number
  successful: number
  estimated_cost_nano_usd: number
  unknown_cost_requests: number
  status: string
  last_request_at: string | null
  last_http_status: number | null
}
type UsagePage = {
  keys: KeyUsage[]
  started_at: string | null
  day: string
  total: Counts
  today: Counts
  rows: UsageRow[]
  has_more: boolean
  next_cursor: Cursor | null
  storage_errors_since_start: number
  fail_open_count_since_start?: number
}
const tokens = (value: number | null) =>
  value === null ? '未返回' : value.toLocaleString('zh-CN')
const time = (value: string) =>
  new Date(value).toLocaleString('zh-CN', {
    timeZone: 'Asia/Shanghai',
    hour12: false,
  })
const QUERY_KEY = ['panel', 'jev-usage'] as const

export function JevUsagePanel({
  defaultOpen = false,
}: { defaultOpen?: boolean } = {}) {
  const client = useQueryClient()
  const query = useInfiniteQuery({
    queryKey: QUERY_KEY,
    initialPageParam: null as Cursor | null,
    queryFn: ({ pageParam, signal }) => {
      const qs = new URLSearchParams({ limit: '50' })
      if (pageParam) {
        qs.set('cursor_created_at', pageParam.created_at)
        qs.set('cursor_id', pageParam.id)
      }
      return api<UsagePage>(`/api/panel/jev-usage?${qs}`, { signal })
    },
    getNextPageParam: (page) =>
      page.has_more ? (page.next_cursor ?? undefined) : undefined,
    maxPages: 5,
    refetchOnWindowFocus: false,
    staleTime: 30_000,
  })
  const summary = query.data?.pages[0]
  const keyLabels = new Map(
    summary?.keys.map((key) => [key.key_fingerprint, key.masked_key])
  )
  const rows = [
    ...new Map(
      (query.data?.pages.flatMap((page) => page.rows) ?? []).map((row) => [
        row.id,
        row,
      ])
    ).values(),
  ]
  return (
    <Fold
      title='JEV 使用记录'
      defaultOpen={defaultOpen}
      meta={
        summary
          ? `今日 ${tokens(summary.today.requests)} 次 · 累计 ${usageMoney(summary.total.estimated_cost_nano_usd)}`
          : undefined
      }
    >
      <div className='space-y-4'>
        <div className='flex flex-wrap items-center justify-between gap-2'>
          <p className='text-xs text-muted-foreground'>
            实际调用返回或失败后记录；缓存命中不算新调用。这里只记录本系统用量，不是账户余额或官方账单。
            {summary?.started_at
              ? `从 ${time(summary.started_at)} 起记录；此前未保存的历史用量无法补回。`
              : '仅从用量记录功能启用后统计。'}
          </p>
          <Button
            size='sm'
            variant='outline'
            loading={query.isFetching}
            onClick={() => void client.resetQueries({ queryKey: QUERY_KEY })}
          >
            <RefreshCw aria-hidden='true' />
            刷新用量
          </Button>
        </div>
        {query.isPending && (
          <p className='text-sm text-muted-foreground'>读取用量记录…</p>
        )}
        {query.isError && (
          <p role='alert' className='text-sm text-destructive'>
            用量读取失败，不能据此显示为零用量。
          </p>
        )}
        {summary && (
          <>
            <section
              className='space-y-3 rounded-md border p-4'
              aria-label='当前 Key 用量'
            >
              <h3 className='text-sm font-medium'>当前 Key · 已消耗估算费用</h3>
              {summary.fail_open_count_since_start != null && (
                <p className='text-sm'>
                  本进程启动以来，故障放行{' '}
                  {tokens(summary.fail_open_count_since_start)} 次
                </p>
              )}
              <p className='text-xs text-muted-foreground'>
                按当前已保存明细统计（30 天保留策略），金额为
                USD，不是账户余额。需查实时额度请使用下方「检查剩余额度」（官方
                TypeSafe
                暂不提供余额接口）；未返回费用的请求不计入估算，状态仅反映最近请求。
              </p>
              <UsageTable
                ariaLabel='当前 Key 估算费用表'
                caption='当前 Key 已消耗估算费用'
                cols={[
                  'Key / 脱敏标识',
                  '已消耗估算 · USD',
                  '请求状态',
                  '调用 / 成功',
                  '费用未知',
                  '最近请求 · 北京',
                ]}
                className='overflow-x-auto'
              >
                {summary.keys.map((key) => (
                  <tr key={key.number} className='border-b'>
                    <td data-m='head' className='p-2'>
                      Key {key.number}
                      <br />
                      <span className='font-mono'>{key.masked_key}</span>
                    </td>
                    <td data-m='end' className='p-2'>
                      {key.requests === 0
                        ? '暂无记录'
                        : usageMoney(
                            key.unknown_cost_requests === key.requests
                              ? null
                              : key.estimated_cost_nano_usd
                          )}
                    </td>
                    <td data-m='full' data-label='请求状态' className='p-2'>
                      {jevKeyStatusTone(key.status, key).text}
                      {key.last_http_status ? ` · ${key.last_http_status}` : ''}
                      {key.retired &&
                      key.status !== 'paused' &&
                      key.status !== 'cooling'
                        ? '（已暂停轮询）'
                        : ''}
                      <div className='mt-1 space-y-1 text-xs text-muted-foreground'>
                        <p>
                          上次探测成功 ·{' '}
                          {key.last_probe_success_at
                            ? time(key.last_probe_success_at)
                            : '暂无记录'}
                        </p>
                        <p>
                          上次业务判决成功 ·{' '}
                          {key.last_business_success_at
                            ? time(key.last_business_success_at)
                            : '暂无记录'}
                        </p>
                        <p>
                          下次重试 ·{' '}
                          {key.next_retry_at
                            ? time(key.next_retry_at)
                            : '无计划'}
                        </p>
                        {key.last_probe_success_at &&
                          !key.retired &&
                          (!key.last_business_success_at ||
                            key.last_business_success_at <
                              key.last_probe_success_at) && (
                            <p className='font-medium text-foreground'>
                              探测成功，等待业务判决确认
                            </p>
                          )}
                      </div>
                    </td>
                    <td data-label='调用 / 成功' className='p-2'>
                      {tokens(key.requests)} / {tokens(key.successful)}
                    </td>
                    <td data-label='费用未知' className='p-2'>
                      {tokens(key.unknown_cost_requests)} 次
                    </td>
                    <td data-label='最近请求' className='p-2'>
                      {key.last_request_at
                        ? time(key.last_request_at)
                        : '暂无记录'}
                    </td>
                  </tr>
                ))}
              </UsageTable>
              {summary.keys.length === 0 && (
                <p className='text-xs text-muted-foreground'>
                  当前未配置 Key。
                </p>
              )}
            </section>
            <div className='grid grid-cols-2 gap-3 text-sm lg:grid-cols-4'>
              <div>
                <div className='text-muted-foreground'>今日调用 · 北京时间</div>
                <strong>{tokens(summary.today.requests)}</strong>
              </div>
              <div>
                <div className='text-muted-foreground'>累计实际调用 / 成功</div>
                <strong>
                  {tokens(summary.total.requests)} /{' '}
                  {tokens(summary.total.successful)}
                </strong>
              </div>
              <div>
                <div className='text-muted-foreground'>
                  累计已报告输入 / 输出 tokens
                </div>
                <strong>
                  {tokens(summary.total.input_tokens)} /{' '}
                  {tokens(summary.total.output_tokens)}
                </strong>
              </div>
              <div>
                <div className='text-muted-foreground'>
                  已知用量费用估算 · USD
                </div>
                <strong>
                  {usageMoney(summary.total.estimated_cost_nano_usd)}
                </strong>
              </div>
            </div>
            <p className='text-xs text-muted-foreground'>
              {tokens(summary.total.unknown_usage_requests)} 次未完整返回用量，
              {tokens(summary.total.unknown_cost_requests)}{' '}
              次费用未知。未知不等于免费；估算使用本版本内置的 2026-10-25
              公开单价，不含其他系统或组织的用量。
            </p>
            {summary.storage_errors_since_start > 0 && (
              <p role='alert' className='text-sm text-destructive'>
                本进程发生 {summary.storage_errors_since_start}{' '}
                次记录存储异常，统计可能不完整。
              </p>
            )}
            <UsageTable
              ariaLabel='JEV 实际调用明细表'
              caption='JEV 实际调用明细'
              cols={[
                '时间 · 北京',
                'Key 脱敏标识',
                '模型',
                '结果',
                '输入 / 输出',
                '估算 USD',
              ]}
              className='max-h-96 overflow-auto'
              footer={
                !rows.length ? (
                  <p className='py-5 text-sm text-muted-foreground'>
                    目前没有已保存的实际调用记录；这不代表启用前没有使用。
                  </p>
                ) : null
              }
            >
              {rows.map((row) => (
                <tr
                  key={row.id}
                  className='border-b'
                  title={row.request_id ? `请求 ${row.request_id}` : undefined}
                >
                  <td data-m='head' className='p-2 whitespace-nowrap'>
                    {time(row.created_at)}
                  </td>
                  <td
                    data-m='full'
                    data-label='Key 脱敏标识'
                    className='p-2 font-mono'
                  >
                    {row.key_fingerprint
                      ? keyLabels.has(row.key_fingerprint)
                        ? keyLabels.get(row.key_fingerprint)
                        : '已移除的 Key'
                      : '无密钥'}
                  </td>
                  <td data-label='模型' className='p-2'>
                    {row.model || '未返回'}
                  </td>
                  <td data-label='结果' className='p-2'>
                    {row.http_status ?? '网络失败'} ·{' '}
                    {row.outcome === 'max_tokens_exceeded'
                      ? '上下文超限'
                      : row.outcome === 'success'
                        ? '完成'
                        : '未完成'}
                    <br />
                    {row.duration_ms} ms
                  </td>
                  <td
                    data-label='输入 / 输出'
                    className='p-2 whitespace-nowrap'
                  >
                    {tokens(row.input_tokens)} / {tokens(row.output_tokens)}
                  </td>
                  <td data-label='估算 USD' className='p-2'>
                    {usageMoney(row.estimated_cost_nano_usd)}
                  </td>
                </tr>
              ))}
            </UsageTable>
            <p className='text-xs text-muted-foreground'>
              明细按 30 天保留策略有界清理，累计汇总保留。只保存 Key
              指纹，不保存密钥、客户正文或模型响应正文；进程结束前尚未完成或未落盘的调用无法恢复。
            </p>
            {query.hasNextPage && (
              <Button
                size='sm'
                variant='outline'
                disabled={query.isFetchingNextPage}
                onClick={() => void query.fetchNextPage()}
              >
                加载更早用量
              </Button>
            )}
          </>
        )}
      </div>
    </Fold>
  )
}

function UsageTable({
  ariaLabel,
  caption,
  cols,
  className,
  footer,
  children,
}: {
  ariaLabel: string
  caption: string
  cols: string[]
  className: string
  footer?: ReactNode
  children: ReactNode
}) {
  return (
    <div
      tabIndex={0}
      role='region'
      aria-label={ariaLabel}
      className={`${className} focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none`}
    >
      <table className='m-cards w-full min-w-[680px] text-left text-xs'>
        <caption className='sr-only'>{caption}</caption>
        <thead>
          <tr className='border-b'>
            {cols.map((col) => (
              <th key={col} scope='col' className='p-2'>
                {col}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>{children}</tbody>
      </table>
      {footer}
    </div>
  )
}
