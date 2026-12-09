import { useMemo, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { RefreshCw } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { fmtAgo } from '@/lib/format'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import {
  Sheet,
  SheetContent,
  SheetDescription,
  SheetHeader,
  SheetTitle,
} from '@/components/ui/sheet'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { Tabs, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { Textarea } from '@/components/ui/textarea'
import { PageHeader } from '@/components/page-header'

/** docs/slot-lifecycle.md §2 / §6.1 */
type LifecycleState =
  'active' | 'degraded' | 'quarantined' | 'retiring' | 'archived'

type Recheck = {
  due_at?: string
  done_at?: string
  method?: string
  result?: string
  death_level?: string
  detail?: string | null
}

type SlotLifecycle = {
  state: LifecycleState
  since: string | null
  reason?: string
  class?: string
  recheck?: Recheck | null
  heal?: { attempts: number; stopped: string | null; last_at: string | null }
  manual?: { by: string; at: string; note: string | null }
  migrated?: boolean
  retire?: { step: string; done: string[]; attempts: number }
}

type Evidence = {
  at: string
  source: string
  code: string
  detail?: string | null
  since?: string | null
}

type SlotRow = {
  id: string
  name: string | null
  slot_code: string | null
  provider: 'anthropic' | 'openai'
  email: string | null
  status: string | null
  schedule_off: boolean
  unschedulable: { reason: string; at: string | null } | null
  hold: { reason: string } | null
  auto_stop: { state: string; due_at: string | null } | null
  lifecycle: SlotLifecycle
  class: string
  evidence?: Evidence[]
}

type JudgeStats = {
  rechecks: number
  false_death: number
  breaker: {
    tripped: boolean
    at?: string
    count?: number
    limit?: number
  } | null
  last_tick: { at: string; classes: Record<string, number> } | null
  heal_stopped: { id: string; stopped: string }[]
}

type SlotsResponse = {
  items: SlotRow[]
  counts: { states: Record<string, number>; classes: Record<string, number> }
  judge: JudgeStats
}

type ArchivedRow = {
  slot_id: string
  archived_at: string | null
  email: string | null
  slot_code: string | null
  source: string | null
  actor: string | null
  missing: string[]
  deferred_remote: { node_id: string; destroyed_at?: string } | null
}

type ReconcileItem = {
  check: string
  id?: string
  kind?: string
  table?: string
  host?: string
  confirmed?: boolean
  fixable?: boolean
  fixed?: boolean
  fix_error?: string
}

type ReconcileReport = {
  at?: string
  items: ReconcileItem[]
  coverage?: Record<string, string>
  reconcile?: {
    at: string
    autofix: Record<string, boolean>
    fixed: Record<string, number> | null
    fixes_skipped: string | null
  }
}

const STATE_META: Record<LifecycleState, { label: string; tone: string }> = {
  active: { label: '正常', tone: 'text-emerald-600 dark:text-emerald-400' },
  degraded: { label: '降级', tone: 'text-amber-600 dark:text-amber-400' },
  quarantined: { label: '已隔离', tone: 'text-red-600 dark:text-red-400' },
  retiring: { label: '退役中', tone: 'text-violet-600 dark:text-violet-400' },
  archived: { label: '已归档', tone: 'text-muted-foreground' },
}

const CLASS_LABELS: Record<string, string> = {
  healthy: '正常',
  terminal: '官方判死',
  control_lock: '控制面锁死',
  proxy: '代理异常',
  runtime: '内核/进程',
  quota: '额度',
  quota_long: '额度长期用尽',
  no_credential: '无凭据',
  unknown: '未知',
  manual: '人工隔离',
}

const CHECK_LABELS: Record<string, string> = {
  A1: '代理绑着已删的槽',
  A2: '没人绑的出口还在跑',
  A2_full: '已删代理的残留',
  B1: '槽目录没有记录',
  B3: '记录没有槽目录',
  B4: '强删的远端槽未清',
  C1: 'CRAG 席位残留',
  C2: '看门狗记着已删的槽',
  D1: '库里残留行',
  D3: '测试计划/当前槽指向已删的槽',
  E1: '库里有行没文件',
  E2: '调度器里多出的节点',
  H1: '归档超限或过期',
}

const STATES: (LifecycleState | 'all')[] = [
  'all',
  'active',
  'degraded',
  'quarantined',
  'retiring',
]

function StateText({ state }: { state: LifecycleState }) {
  const m = STATE_META[state] ?? STATE_META.active
  return <span className={cn('font-medium', m.tone)}>{m.label}</span>
}

function errMessage(e: unknown) {
  return e instanceof Error ? e.message : String(e)
}

function SlotDetail({
  id,
  onClose,
}: {
  id: string | null
  onClose: () => void
}) {
  const qc = useQueryClient()
  const [note, setNote] = useState('')
  const detail = useQuery({
    queryKey: ['panel', 'slot-lifecycle', 'slot', id],
    queryFn: ({ signal }) =>
      api<SlotRow>(`/api/panel/lifecycle/slots/${encodeURIComponent(id!)}`, {
        signal,
      }),
    enabled: !!id,
  })
  const act = useMutation({
    mutationFn: (v: { action: 'quarantine' | 'restore' | 'retire' }) =>
      api(`/api/panel/lifecycle/slots/${encodeURIComponent(id!)}/${v.action}`, {
        method: 'POST',
        body: JSON.stringify({ note: note || undefined }),
      }),
    onSuccess: (_d, v) => {
      toast.success(
        {
          quarantine: '已隔离',
          restore: '复核通过，已恢复',
          retire: '已开始退役',
        }[v.action]
      )
      void qc.invalidateQueries({ queryKey: ['panel', 'slot-lifecycle'] })
    },
    onError: (e) => toast.error(errMessage(e)),
  })
  const row = detail.data
  const lc = row?.lifecycle
  return (
    <Sheet open={!!id} onOpenChange={(o) => !o && onClose()}>
      <SheetContent className='w-full overflow-y-auto sm:max-w-xl'>
        <SheetHeader>
          <SheetTitle>{row?.name || row?.slot_code || id}</SheetTitle>
          <SheetDescription>
            {row?.email || '—'} · {id}
          </SheetDescription>
        </SheetHeader>
        {row && lc ? (
          <div className='space-y-4 px-4 pb-6 text-sm'>
            <div className='grid grid-cols-2 gap-2'>
              <div>
                状态：
                <StateText state={lc.state} />
                {lc.since ? (
                  <span className='text-muted-foreground'>
                    {' '}
                    · {fmtAgo(lc.since)}
                  </span>
                ) : null}
              </div>
              <div>判定：{CLASS_LABELS[row.class] ?? row.class}</div>
              <div>原因：{lc.reason || row.unschedulable?.reason || '—'}</div>
              <div>
                调度：
                {row.schedule_off
                  ? '人工关'
                  : row.unschedulable
                    ? '不可调度'
                    : row.hold
                      ? `受限（${row.hold.reason}）`
                      : '可调度'}
              </div>
              {row.auto_stop ? (
                <div className='col-span-2'>
                  自动停机：{row.auto_stop.state}
                  {row.auto_stop.due_at
                    ? `，${fmtAgo(row.auto_stop.due_at)}`
                    : ''}
                </div>
              ) : null}
              {lc.migrated ? (
                <div className='col-span-2 text-muted-foreground'>
                  上线前已判死，上线时转入隔离
                </div>
              ) : null}
            </div>
            {lc.recheck ? (
              <div className='rounded-md border p-3'>
                <div className='mb-1 font-medium'>早复核</div>
                <div>
                  {lc.recheck.done_at
                    ? `${lc.recheck.method === 'refresh' ? '刷新' : '探测'}：${
                        {
                          alive: '仍可用',
                          dead: '确认死亡',
                          inconclusive: '无结论',
                        }[lc.recheck.result ?? ''] ?? lc.recheck.result
                      }${lc.recheck.death_level ? `（${lc.recheck.death_level === 'account' ? '账号级' : '令牌级'}）` : ''} · ${fmtAgo(lc.recheck.done_at)}`
                    : lc.recheck.due_at
                      ? `排在 ${fmtAgo(lc.recheck.due_at)}`
                      : '—'}
                </div>
                {lc.recheck.detail ? (
                  <div className='mt-1 font-mono text-xs break-all text-muted-foreground'>
                    {lc.recheck.detail}
                  </div>
                ) : null}
              </div>
            ) : null}
            {lc.heal ? (
              <div className='rounded-md border p-3'>
                <div className='mb-1 font-medium'>自愈</div>
                今天解锁 {lc.heal.attempts} 次
                {lc.heal.stopped
                  ? `，已停止（${lc.heal.stopped === 'relocked' ? '解锁后立刻又锁' : '到每日上限'}），需要人工处理`
                  : ''}
              </div>
            ) : null}
            <div>
              <div className='mb-1 font-medium'>证据</div>
              {(row.evidence ?? []).length === 0 ? (
                <div className='text-muted-foreground'>无</div>
              ) : (
                <ul className='space-y-1'>
                  {row.evidence!.map((e, i) => (
                    <li key={i} className='rounded border px-2 py-1'>
                      <span className='font-mono text-xs'>{e.code}</span>
                      <span className='text-muted-foreground'>
                        {' '}
                        · {e.source} · {fmtAgo(e.at)}
                      </span>
                      {e.detail ? (
                        <div className='font-mono text-xs break-all text-muted-foreground'>
                          {e.detail}
                        </div>
                      ) : null}
                    </li>
                  ))}
                </ul>
              )}
            </div>
            {lc.state !== 'retiring' ? (
              <div className='space-y-2'>
                <Textarea
                  placeholder='备注（隔离时记录）'
                  value={note}
                  onChange={(e) => setNote(e.target.value)}
                  rows={2}
                />
                <div className='flex flex-wrap gap-2'>
                  {lc.state === 'quarantined' ? (
                    <Button
                      size='sm'
                      disabled={act.isPending}
                      onClick={() => act.mutate({ action: 'restore' })}
                    >
                      复核并恢复
                    </Button>
                  ) : (
                    <Button
                      size='sm'
                      variant='outline'
                      disabled={act.isPending}
                      onClick={() => act.mutate({ action: 'quarantine' })}
                    >
                      隔离
                    </Button>
                  )}
                  <Button
                    size='sm'
                    variant='destructive'
                    disabled={act.isPending}
                    onClick={() => {
                      if (
                        window.confirm(
                          '退役会先归档凭据包，再销毁槽并释放资源，不能撤回（拆除前可在虚拟机页取消）。继续？'
                        )
                      )
                        act.mutate({ action: 'retire' })
                    }}
                  >
                    退役
                  </Button>
                </div>
              </div>
            ) : null}
          </div>
        ) : (
          <div className='p-4 text-sm text-muted-foreground'>加载中…</div>
        )}
      </SheetContent>
    </Sheet>
  )
}

function SlotsTab() {
  const qc = useQueryClient()
  const [state, setState] = useState<LifecycleState | 'all'>('all')
  const [open, setOpen] = useState<string | null>(null)
  const q = useQuery({
    queryKey: ['panel', 'slot-lifecycle', 'slots'],
    queryFn: ({ signal }) =>
      api<SlotsResponse>('/api/panel/lifecycle/slots', { signal }),
    refetchInterval: 30_000,
  })
  const resetBreaker = useMutation({
    mutationFn: () =>
      api('/api/panel/lifecycle/breaker/reset', { method: 'POST' }),
    onSuccess: () => {
      toast.success('熔断已复位')
      void qc.invalidateQueries({ queryKey: ['panel', 'slot-lifecycle'] })
    },
    onError: (e) => toast.error(errMessage(e)),
  })
  const items = useMemo(
    () =>
      (q.data?.items ?? [])
        .filter((r) => state === 'all' || r.lifecycle.state === state)
        .sort((a, b) => {
          const rank = (r: SlotRow) =>
            ['quarantined', 'degraded', 'retiring', 'active'].indexOf(
              r.lifecycle.state
            )
          return rank(a) - rank(b)
        }),
    [q.data, state]
  )
  const judge = q.data?.judge
  const counts = q.data?.counts.states ?? {}
  return (
    <div className='space-y-4'>
      <div className='grid grid-cols-2 gap-3 sm:grid-cols-5'>
        {(['active', 'degraded', 'quarantined', 'retiring'] as const).map(
          (s) => (
            <button
              key={s}
              type='button'
              onClick={() => setState(state === s ? 'all' : s)}
              className={cn(
                'rounded-lg border p-3 text-left',
                state === s && 'ring-2 ring-primary'
              )}
            >
              <div className='text-xs text-muted-foreground'>
                {STATE_META[s].label}
              </div>
              <div className={cn('text-2xl font-semibold', STATE_META[s].tone)}>
                {counts[s] ?? 0}
              </div>
            </button>
          )
        )}
        <div className='rounded-lg border p-3 text-xs'>
          <div className='text-muted-foreground'>早复核 / 推翻</div>
          <div className='text-lg font-semibold'>
            {judge?.rechecks ?? 0} / {judge?.false_death ?? 0}
          </div>
          <div className='text-muted-foreground'>
            {judge?.last_tick
              ? `上次判定 ${fmtAgo(judge.last_tick.at)}`
              : '尚未判定'}
          </div>
        </div>
      </div>
      {judge?.breaker?.tripped ? (
        <div className='flex flex-wrap items-center justify-between gap-2 rounded-lg border border-red-500/40 bg-red-500/5 p-3 text-sm'>
          <span>
            熔断中：1 小时内新增隔离 {judge.breaker.count} 个（上限{' '}
            {judge.breaker.limit}）。自动停机和自动修复已暂停。
          </span>
          <Button
            size='sm'
            variant='outline'
            disabled={resetBreaker.isPending}
            onClick={() => resetBreaker.mutate()}
          >
            核对后复位
          </Button>
        </div>
      ) : null}
      {judge && judge.heal_stopped.length > 0 ? (
        <div className='rounded-lg border border-amber-500/40 bg-amber-500/5 p-3 text-sm'>
          自愈已停止、需要人工处理：
          {judge.heal_stopped.map((h) => (
            <button
              key={h.id}
              type='button'
              className='ml-2 underline'
              onClick={() => setOpen(h.id)}
            >
              {h.id}
            </button>
          ))}
        </div>
      ) : null}
      <div className='flex items-center gap-2'>
        <Tabs value={state} onValueChange={(v) => setState(v as never)}>
          <TabsList>
            {STATES.map((s) => (
              <TabsTrigger key={s} value={s}>
                {s === 'all' ? '全部' : STATE_META[s].label}
              </TabsTrigger>
            ))}
          </TabsList>
        </Tabs>
        <Button
          size='sm'
          variant='ghost'
          onClick={() => void q.refetch()}
          disabled={q.isFetching}
        >
          <RefreshCw className={cn('size-4', q.isFetching && 'animate-spin')} />
        </Button>
      </div>
      <div className='rounded-lg border'>
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>槽位</TableHead>
              <TableHead>账号</TableHead>
              <TableHead>状态</TableHead>
              <TableHead>判定</TableHead>
              <TableHead>原因</TableHead>
              <TableHead>自</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {items.map((r) => (
              <TableRow
                key={r.id}
                className='cursor-pointer'
                onClick={() => setOpen(r.id)}
              >
                <TableCell className='font-mono text-xs'>
                  {r.slot_code || r.name || r.id}
                </TableCell>
                <TableCell className='max-w-56 truncate'>
                  {r.email || '—'}
                </TableCell>
                <TableCell>
                  <StateText state={r.lifecycle.state} />
                </TableCell>
                <TableCell>{CLASS_LABELS[r.class] ?? r.class}</TableCell>
                <TableCell className='font-mono text-xs'>
                  {r.lifecycle.reason || r.unschedulable?.reason || '—'}
                </TableCell>
                <TableCell className='text-xs text-muted-foreground'>
                  {r.lifecycle.since ? fmtAgo(r.lifecycle.since) : '—'}
                </TableCell>
              </TableRow>
            ))}
            {items.length === 0 ? (
              <TableRow>
                <TableCell
                  colSpan={6}
                  className='text-center text-muted-foreground'
                >
                  {q.isLoading ? '加载中…' : '没有槽位'}
                </TableCell>
              </TableRow>
            ) : null}
          </TableBody>
        </Table>
      </div>
      <SlotDetail id={open} onClose={() => setOpen(null)} />
    </div>
  )
}

function ArchivedTab() {
  const q = useQuery({
    queryKey: ['panel', 'slot-lifecycle', 'archived'],
    queryFn: ({ signal }) =>
      api<{ items: ArchivedRow[]; usage: { archives: number; bytes: number } }>(
        '/api/panel/lifecycle/archived',
        { signal }
      ),
  })
  return (
    <div className='space-y-2'>
      <div className='text-sm text-muted-foreground'>
        共 {q.data?.usage.archives ?? 0} 份，
        {((q.data?.usage.bytes ?? 0) / 1048576).toFixed(1)} MiB（保留 180
        天，上限 2 GiB）
      </div>
      <div className='rounded-lg border'>
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>槽位</TableHead>
              <TableHead>账号</TableHead>
              <TableHead>归档时间</TableHead>
              <TableHead>来源</TableHead>
              <TableHead>缺项</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {(q.data?.items ?? []).map((a) => (
              <TableRow key={`${a.slot_id}-${a.archived_at}`}>
                <TableCell className='font-mono text-xs'>
                  {a.slot_code || a.slot_id}
                </TableCell>
                <TableCell>{a.email || '—'}</TableCell>
                <TableCell className='text-xs'>
                  {a.archived_at ? fmtAgo(a.archived_at) : '—'}
                </TableCell>
                <TableCell className='text-xs'>
                  {a.source || '—'}
                  {a.actor ? ` · ${a.actor}` : ''}
                  {a.deferred_remote && !a.deferred_remote.destroyed_at
                    ? ' · 远端未清'
                    : ''}
                </TableCell>
                <TableCell className='text-xs'>
                  {a.missing.length ? a.missing.join('、') : '—'}
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </div>
    </div>
  )
}

function ReconcileTab() {
  const qc = useQueryClient()
  const q = useQuery({
    queryKey: ['panel', 'slot-lifecycle', 'reconcile'],
    // 404 = no scan yet.
    queryFn: ({ signal }) =>
      api<ReconcileReport>('/api/panel/lifecycle/reconcile', { signal }).catch(
        (e: { status?: number }) => {
          if (e?.status === 404) return { items: [] } as ReconcileReport
          throw e
        }
      ),
  })
  const run = useMutation({
    mutationFn: () => api('/api/panel/lifecycle/reconcile?run=1'),
    onSuccess: () => {
      toast.success('已开始扫描，稍后刷新')
      setTimeout(
        () =>
          void qc.invalidateQueries({
            queryKey: ['panel', 'slot-lifecycle', 'reconcile'],
          }),
        5_000
      )
    },
    onError: (e) => toast.error(errMessage(e)),
  })
  const fix = useMutation({
    mutationFn: (check: string) =>
      api<{ reconcile: { fixed: Record<string, number> | null } }>(
        '/api/panel/lifecycle/reconcile/fix',
        {
          method: 'POST',
          body: JSON.stringify({ classes: [check], dry_run: false }),
        }
      ),
    onSuccess: (d, check) => {
      toast.success(`${check} 修复 ${d.reconcile?.fixed?.[check] ?? 0} 项`)
      void qc.invalidateQueries({
        queryKey: ['panel', 'slot-lifecycle', 'reconcile'],
      })
    },
    onError: (e) => toast.error(errMessage(e)),
  })
  const groups = useMemo(() => {
    const m = new Map<string, ReconcileItem[]>()
    for (const it of q.data?.items ?? []) {
      m.set(it.check, [...(m.get(it.check) ?? []), it])
    }
    return [...m.entries()].sort(([a], [b]) => a.localeCompare(b))
  }, [q.data])
  const rc = q.data?.reconcile
  return (
    <div className='space-y-3'>
      <div className='flex flex-wrap items-center gap-2 text-sm'>
        <span className='text-muted-foreground'>
          {rc ? `上次对账 ${fmtAgo(rc.at)}` : '尚未对账'}
          {rc?.fixes_skipped ? `（本轮不修：${rc.fixes_skipped}）` : ''}
        </span>
        <Button
          size='sm'
          variant='outline'
          disabled={run.isPending}
          onClick={() => run.mutate()}
        >
          立即扫描
        </Button>
      </div>
      {groups.length === 0 ? (
        <div className='rounded-lg border p-6 text-center text-sm text-muted-foreground'>
          没有发现孤儿
        </div>
      ) : (
        groups.map(([check, list]) => {
          const ready = list.filter((i) => i.fixable && i.confirmed).length
          return (
            <div key={check} className='rounded-lg border'>
              <div className='flex flex-wrap items-center justify-between gap-2 border-b px-3 py-2 text-sm'>
                <span>
                  <span className='font-mono'>{check}</span>{' '}
                  {CHECK_LABELS[check] ?? ''} · {list.length} 项
                  {rc?.autofix?.[check] ? ' · 自动修复已开' : ''}
                </span>
                {ready > 0 ? (
                  <Button
                    size='sm'
                    variant='outline'
                    disabled={fix.isPending}
                    onClick={() => {
                      if (
                        window.confirm(
                          `修复 ${check} 中已连续两次确认的 ${ready} 项（每次最多 10 项）？`
                        )
                      )
                        fix.mutate(check)
                    }}
                  >
                    修复已确认的 {ready} 项
                  </Button>
                ) : null}
              </div>
              <ul className='divide-y text-xs'>
                {list.slice(0, 50).map((it, i) => (
                  <li key={i} className='flex flex-wrap gap-2 px-3 py-1.5'>
                    <span className='font-mono'>{it.id ?? '—'}</span>
                    <span className='text-muted-foreground'>
                      {[it.kind, it.table, it.host].filter(Boolean).join(' · ')}
                    </span>
                    {it.confirmed ? (
                      <span className='text-amber-600'>已确认</span>
                    ) : null}
                    {it.fixed ? (
                      <span className='text-emerald-600'>已修复</span>
                    ) : null}
                    {it.fix_error ? (
                      <span className='text-red-600'>{it.fix_error}</span>
                    ) : null}
                  </li>
                ))}
              </ul>
            </div>
          )
        })
      )}
    </div>
  )
}

export function SlotLifecyclePage() {
  const [tab, setTab] = useState<'slots' | 'archived' | 'reconcile'>('slots')
  return (
    <PageHeader
      title='槽位生命周期'
      description='隔离、早复核、自愈、退役归档与对账'
      fluid
    >
      <Tabs value={tab} onValueChange={(v) => setTab(v as never)}>
        <TabsList className='mb-4'>
          <TabsTrigger value='slots'>槽位</TabsTrigger>
          <TabsTrigger value='archived'>已归档</TabsTrigger>
          <TabsTrigger value='reconcile'>对账</TabsTrigger>
        </TabsList>
      </Tabs>
      {tab === 'slots' ? <SlotsTab /> : null}
      {tab === 'archived' ? <ArchivedTab /> : null}
      {tab === 'reconcile' ? <ReconcileTab /> : null}
    </PageHeader>
  )
}
