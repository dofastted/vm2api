import { useState } from 'react'
import {
  type QueryClient,
  type QueryFilters,
  queryOptions,
  useInfiniteQuery,
  useIsMutating,
  useMutation,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import { VIEW_DESCRIPTIONS, VIEW_TITLES } from '@/config/nav'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import {
  formatCurrency,
  formatDuration,
  formatTokenAmount,
} from '@/lib/usage-format'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { Textarea } from '@/components/ui/textarea'
import { PageHeader } from '@/components/page-header'
import { QueryGate } from '@/components/query-gate'
import { meQueryOptions } from '@/features/auth/queries'
import {
  bindingsRequestBody,
  confirmedBindings,
  diffSavedBindings,
  parseBindingsDraft,
  savedBindingsOf,
  type Bindings,
} from './bindings'
import { keepPreviousForSameAs } from './preview-as'

type Quota = {
  state: string | null
  model_count: number | null
  available_count: number | null
  exhausted_models: string[]
  reset_at: string | null
  checked_at: string | null
}

type Account = {
  slot: string | null
  email: string | null
  plan: string | null
  status: string | null
  reasons: string[]
  quota: Quota | null
  model_cooldowns: { model: string; until: string | null }[]
  models: string[]
  egress_country: string | null
  egress_country_name: string | null
  loaded_at: string | null
  last_success_at: string | null
  lifetime_requests: number | null
  traffic_24h: {
    requests: number
    success: number
    success_rate: number | null
    avg_first_token_ms: number | null
  }
}

type LogRow = {
  request_id: string | null
  created_at: string | null
  requested_model: string | null
  upstream_model: string | null
  model_mismatch: boolean
  slot: string | null
  account: string | null
  status: number | null
  final_state: string | null
  error_code: string | null
  attempts: number | null
  stream: boolean | null
  input_tokens: number
  output_tokens: number
  cache_read_tokens: number
  reasoning_effort: string | null
  first_token_ms: number | null
  duration_ms: number | null
  cost_usd: number | null
  session_id: string | null
}

type LogsPage = {
  items: LogRow[]
  next_cursor: { created_at: string; id: string } | null
  bound_keys: number
}

type Attempt = {
  attempt_no: number | null
  slot: string | null
  account: string | null
  model: string | null
  upstream_status: number | null
  result: string | null
  first_token_ms: number | null
  latency_ms: number | null
  started_at: string | null
}

type StatRow = {
  requests: number
  success: number
  input_tokens: number
  output_tokens: number
  cache_read_tokens: number
  cost_usd: number
  model_mismatch: number
}

type Stats = {
  range: string
  bound_keys: number
  by_model: (StatRow & { model: string | null })[]
  by_slot: (StatRow & { slot: string | null; account: string | null })[]
}

const STATUS_LABELS: Record<string, string> = {
  ready: '可用',
  unavailable: '不可用',
  disabled: '已停用',
  banned: '已封禁',
  verification_required: '需验证',
}

const REASON_LABELS: Record<string, string> = {
  auth_dead: '授权失效',
  offline: '离线',
  disabled: '已停用',
  banned: '封禁',
  quota_exhausted: '额度用尽',
  cooldown: '冷却中',
  verification_required: '需 Google 验证',
}

const RANGES = [
  { value: '24h', label: '24 小时' },
  { value: '7d', label: '7 天' },
  { value: '30d', label: '30 天' },
]

function fmtTime(v: string | null | undefined) {
  if (!v) return '—'
  const d = new Date(v)
  return Number.isNaN(d.getTime()) ? '—' : d.toLocaleString()
}

function pct(v: number | null | undefined) {
  return v == null ? '—' : `${(v * 100).toFixed(1)}%`
}

function statusVariant(s: string | null) {
  if (s === 'ready') return 'default' as const
  if (s === 'banned') return 'destructive' as const
  return 'secondary' as const
}

export function GeminiAuditPage() {
  const me = useQuery(meQueryOptions())
  const isAdmin = me.data?.role === 'admin'
  return (
    <PageHeader
      title={VIEW_TITLES['gemini-audit']}
      description={VIEW_DESCRIPTIONS['gemini-audit']}
    >
      <QueryGate loading={me.isLoading} error={me.error}>
        <AuditTabs isAdmin={isAdmin} />
      </QueryGate>
    </PageHeader>
  )
}

function AuditTabs({ isAdmin }: { isAdmin: boolean }) {
  // Admins preview a viewer's request data with ?as=<username>.
  const [previewAs, setPreviewAs] = useState('')
  const as = isAdmin ? previewAs.trim() : ''
  return (
    <Tabs defaultValue='accounts' className='space-y-4'>
      <div className='flex flex-wrap items-center gap-2'>
        <TabsList>
          <TabsTrigger value='accounts'>Gemini 号</TabsTrigger>
          <TabsTrigger value='logs'>请求记录</TabsTrigger>
          <TabsTrigger value='stats'>统计</TabsTrigger>
          {isAdmin ? (
            <TabsTrigger value='bindings'>Key 绑定</TabsTrigger>
          ) : null}
        </TabsList>
        {isAdmin ? (
          <Input
            className='h-9 w-56'
            placeholder='预览为（客户用户名）'
            value={previewAs}
            onChange={(e) => setPreviewAs(e.target.value)}
          />
        ) : null}
      </div>
      <TabsContent value='accounts'>
        <AccountsTab />
      </TabsContent>
      <TabsContent value='logs'>
        <LogsTab as={as} />
      </TabsContent>
      <TabsContent value='stats'>
        <StatsTab as={as} />
      </TabsContent>
      {isAdmin ? (
        <TabsContent value='bindings'>
          <BindingsTab />
        </TabsContent>
      ) : null}
    </Tabs>
  )
}

function asParam(as: string) {
  return as ? `&as=${encodeURIComponent(as)}` : ''
}

function AccountsTab() {
  const q = useQuery({
    queryKey: ['panel', 'gv', 'accounts'],
    queryFn: () =>
      api<{ accounts: Account[]; generated_at: string }>(
        '/api/panel/gv/accounts'
      ),
    refetchInterval: 60_000,
  })
  const list = q.data?.accounts || []
  const ready = list.filter((a) => a.status === 'ready').length
  return (
    <QueryGate loading={q.isLoading} error={q.error}>
      <p className='mb-2 text-sm text-muted-foreground'>
        共 {list.length} 个号，可用 {ready} 个。数据更新于{' '}
        {fmtTime(q.data?.generated_at)}，每分钟自动刷新。
      </p>
      <div className='overflow-x-auto rounded-md border'>
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>号</TableHead>
              <TableHead>账号</TableHead>
              <TableHead>订阅</TableHead>
              <TableHead>状态</TableHead>
              <TableHead>额度</TableHead>
              <TableHead>出口国家</TableHead>
              <TableHead>上号时间</TableHead>
              <TableHead>最近成功</TableHead>
              <TableHead className='text-right'>24h 请求</TableHead>
              <TableHead className='text-right'>24h 成功率</TableHead>
              <TableHead className='text-right'>平均首字</TableHead>
              <TableHead className='text-right'>累计请求</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {list.map((a) => (
              <TableRow key={a.slot || a.email || ''}>
                <TableCell className='font-mono'>{a.slot || '—'}</TableCell>
                <TableCell className='font-mono text-xs'>
                  {a.email || '—'}
                </TableCell>
                <TableCell>{a.plan || '—'}</TableCell>
                <TableCell>
                  <Badge variant={statusVariant(a.status)}>
                    {STATUS_LABELS[a.status || ''] || a.status || '—'}
                  </Badge>
                  {a.reasons.length ? (
                    <div className='mt-1 text-xs text-muted-foreground'>
                      {a.reasons.map((r) => REASON_LABELS[r] || r).join('、')}
                    </div>
                  ) : null}
                  {a.model_cooldowns.length ? (
                    <div className='mt-1 text-xs text-muted-foreground'>
                      冷却：
                      {a.model_cooldowns
                        .map((c) => `${c.model} 至 ${fmtTime(c.until)}`)
                        .join('；')}
                    </div>
                  ) : null}
                </TableCell>
                <TableCell className='text-xs'>
                  {a.quota ? (
                    <>
                      {a.quota.available_count ?? '—'}/
                      {a.quota.model_count ?? '—'} 个模型可用
                      {a.quota.exhausted_models.length ? (
                        <div className='text-muted-foreground'>
                          用尽：{a.quota.exhausted_models.join('、')}
                        </div>
                      ) : null}
                      {a.quota.reset_at ? (
                        <div className='text-muted-foreground'>
                          重置：{fmtTime(a.quota.reset_at)}
                        </div>
                      ) : null}
                    </>
                  ) : (
                    '—'
                  )}
                </TableCell>
                <TableCell title={a.egress_country_name || ''}>
                  {a.egress_country || '—'}
                </TableCell>
                <TableCell className='text-xs'>
                  {fmtTime(a.loaded_at)}
                </TableCell>
                <TableCell className='text-xs'>
                  {fmtTime(a.last_success_at)}
                </TableCell>
                <TableCell className='text-right'>
                  {a.traffic_24h.requests}
                </TableCell>
                <TableCell className='text-right'>
                  {pct(a.traffic_24h.success_rate)}
                </TableCell>
                <TableCell className='text-right'>
                  {formatDuration(a.traffic_24h.avg_first_token_ms)}
                </TableCell>
                <TableCell className='text-right'>
                  {a.lifetime_requests ?? '—'}
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </div>
    </QueryGate>
  )
}

function RangePicker({
  value,
  onChange,
}: {
  value: string
  onChange: (v: string) => void
}) {
  return (
    <div className='flex gap-1'>
      {RANGES.map((r) => (
        <Button
          key={r.value}
          size='sm'
          variant={value === r.value ? 'default' : 'outline'}
          onClick={() => onChange(r.value)}
        >
          {r.label}
        </Button>
      ))}
    </div>
  )
}

function NoKeysNote() {
  return (
    <p className='rounded-md border p-4 text-sm text-muted-foreground'>
      当前账号还没有绑定 API Key，暂无请求记录。
    </p>
  )
}

export function LogsTab({ as }: { as: string }) {
  const [range, setRange] = useState('7d')
  const [open, setOpen] = useState<string | null>(null)
  // 换预览客户时收起展开的行（展开状态属于上一个客户的请求）。
  const [openFor, setOpenFor] = useState(as)
  if (openFor !== as) {
    setOpenFor(as)
    setOpen(null)
  }
  const q = useInfiniteQuery({
    queryKey: ['panel', 'gv', 'logs', range, as],
    initialPageParam: null as LogsPage['next_cursor'],
    queryFn: ({ pageParam }) => {
      const cur = pageParam
        ? `&cursor_created_at=${encodeURIComponent(pageParam.created_at)}&cursor_id=${encodeURIComponent(pageParam.id)}`
        : ''
      return api<LogsPage>(
        `/api/panel/gv/logs?range=${range}&limit=50${cur}${asParam(as)}`
      )
    },
    getNextPageParam: (last) => last.next_cursor,
    placeholderData: keepPreviousForSameAs(as),
  })
  const pages = q.data?.pages || []
  const rows = pages.flatMap((p) => p.items)
  const noKeys = pages.length > 0 && pages[0].bound_keys === 0
  return (
    <div className='space-y-2'>
      <RangePicker value={range} onChange={setRange} />
      <QueryGate loading={q.isLoading} error={q.error}>
        {noKeys ? (
          <NoKeysNote />
        ) : (
          <div className='overflow-x-auto rounded-md border'>
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>时间</TableHead>
                  <TableHead>请求 ID</TableHead>
                  <TableHead>请求模型</TableHead>
                  <TableHead>上游模型</TableHead>
                  <TableHead>服务的号</TableHead>
                  <TableHead>结果</TableHead>
                  <TableHead className='text-right'>输入/输出/缓存</TableHead>
                  <TableHead>推理</TableHead>
                  <TableHead className='text-right'>首字/总耗时</TableHead>
                  <TableHead className='text-right'>费用</TableHead>
                  <TableHead>会话</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {rows.map((r) => (
                  <LogRowView
                    key={r.request_id || r.created_at || ''}
                    row={r}
                    as={as}
                    open={open === r.request_id}
                    onToggle={() =>
                      setOpen(open === r.request_id ? null : r.request_id)
                    }
                  />
                ))}
              </TableBody>
            </Table>
          </div>
        )}
        {q.hasNextPage ? (
          <Button
            variant='outline'
            size='sm'
            disabled={q.isFetchingNextPage}
            onClick={() => q.fetchNextPage()}
          >
            加载更多
          </Button>
        ) : null}
      </QueryGate>
    </div>
  )
}

function LogRowView({
  row,
  as,
  open,
  onToggle,
}: {
  row: LogRow
  as: string
  open: boolean
  onToggle: () => void
}) {
  const ok = row.status === 200
  return (
    <>
      <TableRow className='cursor-pointer' onClick={onToggle}>
        <TableCell className='text-xs whitespace-nowrap'>
          {fmtTime(row.created_at)}
        </TableCell>
        <TableCell className='font-mono text-xs'>{row.request_id}</TableCell>
        <TableCell>{row.requested_model || '—'}</TableCell>
        <TableCell>
          {row.upstream_model || '—'}
          {row.model_mismatch ? (
            <Badge variant='destructive' className='ml-1'>
              不一致
            </Badge>
          ) : null}
        </TableCell>
        <TableCell className='text-xs'>
          <span className='font-mono'>{row.slot || '—'}</span>
          {row.account ? (
            <div className='text-muted-foreground'>{row.account}</div>
          ) : null}
        </TableCell>
        <TableCell className='text-xs'>
          <Badge variant={ok ? 'default' : 'destructive'}>
            {row.status ?? '—'}
          </Badge>
          {row.error_code ? <div>{row.error_code}</div> : null}
          {row.attempts && row.attempts > 1 ? (
            <div className='text-muted-foreground'>尝试 {row.attempts} 次</div>
          ) : null}
        </TableCell>
        <TableCell className='text-right text-xs whitespace-nowrap'>
          {formatTokenAmount(row.input_tokens)} /{' '}
          {formatTokenAmount(row.output_tokens)} /{' '}
          {formatTokenAmount(row.cache_read_tokens)}
        </TableCell>
        <TableCell className='text-xs'>{row.reasoning_effort || '—'}</TableCell>
        <TableCell className='text-right text-xs whitespace-nowrap'>
          {formatDuration(row.first_token_ms)} /{' '}
          {formatDuration(row.duration_ms)}
        </TableCell>
        <TableCell className='text-right text-xs'>
          {row.cost_usd == null ? '—' : formatCurrency(row.cost_usd)}
        </TableCell>
        <TableCell className='max-w-40 truncate font-mono text-xs'>
          {row.session_id || '—'}
        </TableCell>
      </TableRow>
      {open && row.request_id ? (
        <TableRow>
          <TableCell colSpan={11} className='bg-muted/40'>
            <Attempts requestId={row.request_id} as={as} />
          </TableCell>
        </TableRow>
      ) : null}
    </>
  )
}

function Attempts({ requestId, as }: { requestId: string; as: string }) {
  const q = useQuery({
    queryKey: ['panel', 'gv', 'attempts', requestId, as],
    queryFn: () =>
      api<{ attempts: Attempt[] }>(
        `/api/panel/gv/logs/${encodeURIComponent(requestId)}/attempts?${asParam(as).slice(1)}`
      ),
  })
  const list = q.data?.attempts || []
  return (
    <QueryGate loading={q.isLoading} error={q.error}>
      {list.length === 0 ? (
        <p className='text-xs text-muted-foreground'>没有换号过程记录。</p>
      ) : (
        <div className='space-y-1 text-xs'>
          <div className='font-medium'>调度过程</div>
          {list.map((a) => (
            <div key={a.attempt_no ?? 0} className='flex flex-wrap gap-3'>
              <span>第 {a.attempt_no} 次</span>
              <span className='font-mono'>{a.slot || '—'}</span>
              <span>{a.account || ''}</span>
              <span>{a.model || ''}</span>
              <span>上游 {a.upstream_status ?? '—'}</span>
              <span>{a.result || ''}</span>
              <span>首字 {formatDuration(a.first_token_ms)}</span>
              <span>耗时 {formatDuration(a.latency_ms)}</span>
              <span>{fmtTime(a.started_at)}</span>
            </div>
          ))}
        </div>
      )}
    </QueryGate>
  )
}

export function StatsTab({ as }: { as: string }) {
  const [range, setRange] = useState('24h')
  const q = useQuery({
    queryKey: ['panel', 'gv', 'stats', range, as],
    queryFn: () =>
      api<Stats>(`/api/panel/gv/stats?range=${range}${asParam(as)}`),
    placeholderData: keepPreviousForSameAs(as),
  })
  const d = q.data
  return (
    <div className='space-y-3'>
      <RangePicker value={range} onChange={setRange} />
      <QueryGate loading={q.isLoading} error={q.error}>
        {d && d.bound_keys === 0 ? (
          <NoKeysNote />
        ) : (
          <>
            <StatTable
              title='按模型'
              first='模型'
              rows={(d?.by_model || []).map((r) => ({
                ...r,
                label: r.model || '—',
                sub: null,
              }))}
            />
            <StatTable
              title='按号'
              first='号'
              rows={(d?.by_slot || []).map((r) => ({
                ...r,
                label: r.slot || '未分配',
                sub: r.account,
              }))}
            />
          </>
        )}
      </QueryGate>
    </div>
  )
}

function StatTable({
  title,
  first,
  rows,
}: {
  title: string
  first: string
  rows: (StatRow & { label: string; sub: string | null })[]
}) {
  return (
    <div>
      <div className='mb-1 text-sm font-medium'>{title}</div>
      <div className='overflow-x-auto rounded-md border'>
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>{first}</TableHead>
              <TableHead className='text-right'>请求</TableHead>
              <TableHead className='text-right'>成功率</TableHead>
              <TableHead className='text-right'>输入</TableHead>
              <TableHead className='text-right'>输出</TableHead>
              <TableHead className='text-right'>缓存读</TableHead>
              <TableHead className='text-right'>费用</TableHead>
              <TableHead className='text-right'>模型不一致</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {rows.map((r) => (
              <TableRow key={r.label + (r.sub || '')}>
                <TableCell>
                  <span className='font-mono'>{r.label}</span>
                  {r.sub ? (
                    <div className='text-xs text-muted-foreground'>{r.sub}</div>
                  ) : null}
                </TableCell>
                <TableCell className='text-right'>{r.requests}</TableCell>
                <TableCell className='text-right'>
                  {pct(r.requests ? r.success / r.requests : null)}
                </TableCell>
                <TableCell className='text-right'>
                  {formatTokenAmount(r.input_tokens)}
                </TableCell>
                <TableCell className='text-right'>
                  {formatTokenAmount(r.output_tokens)}
                </TableCell>
                <TableCell className='text-right'>
                  {formatTokenAmount(r.cache_read_tokens)}
                </TableCell>
                <TableCell className='text-right'>
                  {formatCurrency(r.cost_usd)}
                </TableCell>
                <TableCell className='text-right'>{r.model_mismatch}</TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </div>
    </div>
  )
}

const BINDINGS_KEY = ['panel', 'gv', 'bindings'] as const
/**
 * 整表保存的固定 key：标签页切换会卸载 `BindingsTab`，重挂后的新 `useMutation`
 * 看不到上一次在途的 PUT，只能按 key 在 MutationCache 里查。
 */
const BINDINGS_SAVE_KEY = ['panel', 'gv', 'bindings', 'save'] as const

/**
 * 读绑定整表。`api()` 会把读不全的正文（HTTP 200 但 JSON 被截断）变成 `{}`，缺了
 * `bindings` 也照样算成功；这样的空表一旦可编辑，下一次整表保存就会删掉其他客户的绑定。
 * 所以在这里校验形状，不合法就当读取失败，页面只给「重试」。显式的 `{bindings: {}}` 是合法空表。
 */
async function fetchBindings(signal: AbortSignal) {
  const res = await api<{ bindings?: unknown }>('/api/panel/gv/bindings', {
    signal,
  })
  const bindings = savedBindingsOf(res?.bindings)
  if (!bindings) {
    throw new Error(
      '读到的绑定表不完整或格式不对；为免覆盖其他客户的绑定，暂不能编辑，请重试'
    )
  }
  return { bindings }
}

const bindingsQuery = queryOptions({
  queryKey: BINDINGS_KEY,
  // 消费 signal：最后一个观察者卸载（切走标签）时取消在途读取。
  queryFn: ({ signal }) => fetchBindings(signal),
})

/**
 * 绑定保存后（不论结果）刷新绑定表以外的 gv 查询。请求记录、调度过程、统计在管理员「预览为」
 * 客户时按该客户的绑定取数，保存前发出的读取拿的是旧范围：先取消再失效，否则首次加载时失效
 * 会复用那个在途请求、失活查询的旧结果也照样落地，旧数据进了新鲜缓存。绑定表由保存流程处理。
 */
async function refreshAfterBindingsSave(qc: QueryClient) {
  const filters: QueryFilters = {
    queryKey: ['panel', 'gv'],
    predicate: (query) => query.queryKey[2] !== 'bindings',
  }
  await qc.cancelQueries(filters)
  await qc.invalidateQueries(filters)
}

export function BindingsTab() {
  const qc = useQueryClient()
  const q = useQuery(bindingsQuery)
  // 跨重挂共享：任何一次整表 PUT 在途都算保存中。
  const saving = useIsMutating({ mutationKey: BINDINGS_SAVE_KEY }) > 0
  // 唯一的「可编辑、可提交」判定（见 `confirmedBindings`）；不满足时只能等待或重试。
  const confirmed = confirmedBindings(q, saving)
  // 读取因离线暂停：只能等联网。
  const waitingForNetwork = q.fetchStatus === 'paused'
  const table = q.data ? JSON.stringify(q.data.bindings, null, 2) : ''
  // 草稿记着它是在哪张表上改的：缓存换成另一张表（保存、重新读取），草稿随之作废。
  const [draft, setDraft] = useState<{ text: string; base: string } | null>(
    null
  )
  const [draftError, setDraftError] = useState<string | null>(null)
  const [saveIssues, setSaveIssues] = useState<string[]>([])
  const draftStale = draft !== null && draft.base !== table
  const text = draft && !draftStale ? draft.text : table
  // 草稿作废且与现在的表不同：提示用户核对（结果相同就不打扰）。
  const draftDropped = draftStale && draft.text !== table
  // 输入和提交在事件发生时按缓存现状同步复核：渲染之后开始了读取或保存、或缓存换了一张表，
  // 都不接受这次操作（随后的渲染会给出新状态）。
  const confirmedNow = () => {
    const state = qc.getQueryState(BINDINGS_KEY)
    const busy = qc.isMutating({ mutationKey: BINDINGS_SAVE_KEY }) > 0
    return state?.data === q.data && confirmedBindings(state, busy) !== null
  }
  // 保存结束（成功回包也好、失败也好）时决定缓存里放什么；组件已卸载时照样执行。
  // 这一步做完之前保存仍算在途，判定不会满足。
  const settle = async (saved: Bindings | null) => {
    // 先丢掉写入前就发出、可能还在途的读取，旧表不能在写入之后落进缓存。
    await qc.cancelQueries({ queryKey: BINDINGS_KEY, exact: true })
    if (saved) {
      qc.setQueryData(BINDINGS_KEY, { bindings: saved })
      setDraft(null)
      return
    }
    // 不知道服务端现在存的是哪张表：清空缓存（连同在途读取）并立即重新读取。此后只有写入之后
    // 才发出的读取能让判定重新满足；离线时这次读取暂停，页面显示等待联网。读回的表与草稿
    // 所基于的表相同（这次没写进去）时草稿保留，否则作废。
    void qc.resetQueries({ queryKey: BINDINGS_KEY, exact: true })
    void qc.prefetchQuery(bindingsQuery)
  }
  const save = useMutation({
    mutationKey: BINDINGS_SAVE_KEY,
    // 不排队到联网后再写：排队期间缓存里的表可能已经过时。
    networkMode: 'always',
    mutationFn: ({ bindings }: { bindings: Bindings }) =>
      api<{ bindings?: unknown }>('/api/panel/gv/bindings', {
        method: 'PUT',
        body: bindingsRequestBody(bindings),
      }),
    onSuccess: async (res, submitted) => {
      const saved = savedBindingsOf(res?.bindings)
      await settle(saved)
      if (!saved) {
        setSaveIssues([])
        toast.warning('保存结果无法确认，正在重新读取绑定，请核对')
        return
      }
      // 后端会静默规整/丢弃不合约的项再整表覆盖：核对它实际收下的内容。
      const issues = diffSavedBindings(submitted.bindings, saved)
      setSaveIssues(issues)
      if (issues.length) {
        toast.warning('已保存，但服务端收下的内容与提交不一致')
      } else toast.success('已保存')
    },
    // 失败也可能已经写入（如网关超时）：同样按结果未知处理。
    onError: async (e: Error) => {
      await settle(null)
      setSaveIssues([])
      toast.error(`保存出错：${e.message}；正在重新读取绑定，请核对`)
    },
    // 独立流程，不等它完成，免得保存锁被拖长。
    onSettled: () => void refreshAfterBindingsSave(qc),
  })
  const submit = () => {
    if (!confirmedNow()) return
    const parsed = parseBindingsDraft(text)
    if (!parsed.ok) {
      setDraftError(parsed.error)
      return
    }
    setDraftError(null)
    setSaveIssues([])
    save.mutate({ bindings: parsed.bindings })
  }
  return (
    <QueryGate
      // 没有可用的表（首读、保存结果未知后的重读）时不渲染编辑器；离线时说明在等网络。
      loading={q.status === 'pending'}
      skeleton={
        waitingForNetwork ? (
          <p role='status' className='text-sm text-muted-foreground'>
            等待联网…读到服务端的绑定表之前不能编辑。
          </p>
        ) : undefined
      }
      error={q.error}
      onRetry={() => void q.refetch()}
    >
      <div className='max-w-2xl space-y-2'>
        <p className='text-sm text-muted-foreground'>
          客户账号（角色 gemini_viewer）只能看到这里绑定的 API Key 发出的 Gemini
          请求。格式：{'{"客户用户名": ["key_xxx"]}'}。
        </p>
        <Textarea
          className='min-h-48 font-mono text-xs'
          value={text}
          disabled={!confirmed}
          aria-busy={!confirmed || undefined}
          aria-invalid={draftError ? true : undefined}
          aria-describedby={draftError ? 'gv-bindings-error' : undefined}
          onChange={(e) => {
            if (!confirmedNow()) return
            setDraft({ text: e.target.value, base: table })
            setDraftError(null)
          }}
        />
        {draftDropped ? (
          <p role='status' className='text-sm text-muted-foreground'>
            编辑器已换成服务端当前的绑定表，之前的草稿已作废，请核对后再编辑。
          </p>
        ) : null}
        {draftError ? (
          <p
            id='gv-bindings-error'
            role='alert'
            className='text-sm text-destructive'
          >
            {draftError}
          </p>
        ) : null}
        {saveIssues.length ? (
          <div
            role='alert'
            className='rounded-md border border-amber-500/40 bg-amber-500/5 p-3 text-sm'
          >
            <p className='font-medium'>
              服务端收下的绑定与提交的不一致，请核对：
            </p>
            <ul className='mt-1 list-disc pl-5'>
              {saveIssues.map((i) => (
                <li key={i}>{i}</li>
              ))}
            </ul>
          </div>
        ) : null}
        <Button disabled={!confirmed} onClick={submit}>
          {saving
            ? '保存中…'
            : waitingForNetwork
              ? '等待联网…'
              : confirmed
                ? '保存'
                : '读取中…'}
        </Button>
      </div>
    </QueryGate>
  )
}
