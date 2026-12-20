import { useState } from 'react'
import {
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

export function BindingsTab() {
  const qc = useQueryClient()
  const q = useQuery({
    queryKey: BINDINGS_KEY,
    // 消费 signal：最后一个观察者卸载（切走标签）时取消在途读取，旧表不会再落进缓存。
    queryFn: ({ signal }) =>
      api<{ bindings: Record<string, string[]> }>('/api/panel/gv/bindings', {
        signal,
      }),
  })
  const [draft, setDraft] = useState<string | null>(null)
  const [draftError, setDraftError] = useState<string | null>(null)
  const [saveIssues, setSaveIssues] = useState<string[]>([])
  const text = draft ?? JSON.stringify(q.data?.bindings || {}, null, 2)
  // 跨重挂共享：任何一次整表 PUT 在途都锁住编辑和保存。
  const saving = useIsMutating({ mutationKey: BINDINGS_SAVE_KEY }) > 0
  // 正在从服务端重新读取：保存要等读完；没有草稿时编辑器显示的是旧缓存，也不能编辑。
  const refreshing = q.isFetching
  const save = useMutation({
    mutationKey: BINDINGS_SAVE_KEY,
    mutationFn: ({ bindings }: { bindings: Bindings; text: string }) =>
      api<{ bindings?: unknown }>('/api/panel/gv/bindings', {
        method: 'PUT',
        body: bindingsRequestBody(bindings),
      }),
    // 组件已卸载时这里照样执行：缓存更新只依赖 QueryClient，不依赖组件状态。
    // 整个回调结束前这次保存仍算在途（`saving`），编辑和保存都锁着。
    onSuccess: async (res, submitted) => {
      // 不管回包能不能用，先丢掉 PUT 之前发出、可能还在途的读取（含标签已卸载、
      // 查询已失活的情况），旧表不能在写入之后落进缓存或被当成补读结果。
      await qc.cancelQueries({ queryKey: BINDINGS_KEY, exact: true })
      // 后端会静默规整/丢弃不合约的项再整表覆盖：核对它实际收下的内容。
      const issues = diffSavedBindings(submitted.bindings, res?.bindings)
      const saved = savedBindingsOf(res?.bindings)
      if (saved) qc.setQueryData(BINDINGS_KEY, { bindings: saved })
      setSaveIssues(issues)
      if (saved) {
        // 缓存已是服务端实际保存的整表，再清掉与提交时相同的草稿；保存期间又改过的保留。
        setDraft((cur) => (cur === submitted.text ? null : cur))
        if (issues.length) {
          toast.warning('已保存，但服务端收下的内容与提交不一致')
        } else toast.success('已保存')
      } else {
        // 回包无法识别：保留草稿，重新读取完成前不开放保存。
        toast.warning('保存结果无法确认，已保留草稿并重新读取')
      }
      // 绑定表以外的 gv 查询照常失效；不等它们读完，免得保存锁被拖长。
      void qc.invalidateQueries({
        queryKey: ['panel', 'gv'],
        predicate: (query) => query.queryKey[2] !== 'bindings',
      })
      if (!saved) {
        // 回包不可信：绑定表必须在写入之后重新读一次。标签已卸载时查询是失活的，
        // 默认的失效不会重读，所以用 `refetchType: 'all'`；等读完才结束这次保存、解锁。
        // 读取失败时查询进入错误态，页面只显示错误和「重试」，不显示可编辑的旧表。
        await qc.invalidateQueries({
          queryKey: BINDINGS_KEY,
          exact: true,
          refetchType: 'all',
        })
      }
    },
    onError: (e: Error) => toast.error(e.message),
  })
  const submit = () => {
    if (
      qc.isMutating({ mutationKey: BINDINGS_SAVE_KEY }) > 0 ||
      qc.isFetching({ queryKey: BINDINGS_KEY }) > 0
    ) {
      return
    }
    const parsed = parseBindingsDraft(text)
    if (!parsed.ok) {
      setDraftError(parsed.error)
      return
    }
    setDraftError(null)
    setSaveIssues([])
    save.mutate({ bindings: parsed.bindings, text })
  }
  return (
    <QueryGate
      loading={q.isLoading}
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
          // 保存中锁定输入，避免慢回包把期间的修改冲掉；重新读取时没有草稿也锁定，
          // 不能在旧缓存上改出一份旧表。
          disabled={saving || (draft == null && refreshing)}
          aria-busy={saving || refreshing || undefined}
          aria-invalid={draftError ? true : undefined}
          aria-describedby={draftError ? 'gv-bindings-error' : undefined}
          onChange={(e) => {
            setDraft(e.target.value)
            setDraftError(null)
          }}
        />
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
        <Button disabled={saving || refreshing} onClick={submit}>
          {saving ? '保存中…' : refreshing ? '读取中…' : '保存'}
        </Button>
      </div>
    </QueryGate>
  )
}
