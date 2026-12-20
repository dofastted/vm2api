import { useMemo, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { RefreshCw } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { fmtAgo } from '@/lib/format'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { Tabs, TabsList, TabsTrigger } from '@/components/ui/tabs'
import {
  CLASS_LABELS,
  STATES,
  STATE_META,
  errMessage,
  normalizeJudge,
  type LifecycleState,
  type SlotRow,
  type SlotsResponse,
} from './shared'
import { SlotDetail } from './slot-detail'
import { StateText } from './state-text'

export function SlotsTab() {
  const qc = useQueryClient()
  const [state, setState] = useState<LifecycleState | 'all'>('all')
  // 「开着但用不了」: switched on, but the scheduler cannot use it.
  const [onUnavailable, setOnUnavailable] = useState(false)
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
        .filter(
          (r) =>
            !onUnavailable || (!r.schedule_off && !r.availability.available)
        )
        .sort((a, b) => {
          const rank = (r: SlotRow) =>
            ['quarantined', 'degraded', 'retiring', 'active'].indexOf(
              r.lifecycle.state
            )
          return rank(a) - rank(b)
        }),
    [q.data, state, onUnavailable]
  )
  // 两代后端（Node JudgeStats / Rust SlotJudge::stats）统一归一化；缺的指标显示「—」。
  const judge = q.data ? normalizeJudge(q.data.judge) : null
  const counts = q.data?.counts?.states
  const fmtCount = (n: number | null | undefined) =>
    n == null ? '—' : String(n)
  return (
    <div className='space-y-4'>
      {q.isError ? (
        <div
          role='alert'
          className='flex flex-wrap items-center justify-between gap-2 rounded-lg border border-red-500/40 bg-red-500/5 p-3 text-sm'
        >
          <span>
            {q.data ? '刷新失败，下面是上次读到的数据：' : '读取槽位失败：'}
            {errMessage(q.error)}
          </span>
          <Button size='sm' variant='outline' onClick={() => void q.refetch()}>
            重试
          </Button>
        </div>
      ) : null}
      <div className='grid grid-cols-2 gap-3 sm:grid-cols-6'>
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
                {counts ? (counts[s] ?? 0) : '—'}
              </div>
            </button>
          )
        )}
        <button
          type='button'
          onClick={() => setOnUnavailable(!onUnavailable)}
          className={cn(
            'rounded-lg border p-3 text-left',
            onUnavailable && 'ring-2 ring-primary'
          )}
        >
          <div className='text-xs text-muted-foreground'>开着但用不了</div>
          <div className='text-2xl font-semibold text-amber-600 dark:text-amber-400'>
            {fmtCount(q.data?.counts?.on_but_unavailable)}
          </div>
        </button>
        <div className='rounded-lg border p-3 text-xs'>
          <div className='text-muted-foreground'>早复核 / 推翻</div>
          <div className='text-lg font-semibold'>
            {fmtCount(judge?.rechecks)} / {fmtCount(judge?.falseDeath)}
          </div>
          <div className='text-muted-foreground'>
            {!judge || judge.lastRunAt === undefined
              ? '判定时间未知'
              : judge.lastRunAt
                ? `上次判定 ${fmtAgo(judge.lastRunAt)}`
                : '尚未判定'}
          </div>
        </div>
      </div>
      {judge?.breaker?.tripped ? (
        <div className='flex flex-wrap items-center justify-between gap-2 rounded-lg border border-red-500/40 bg-red-500/5 p-3 text-sm'>
          <span title={judge.breaker.reason ?? undefined}>
            熔断中：1 小时内新增隔离 {fmtCount(judge.breaker.incidents)} 个
            {judge.breaker.limit != null
              ? `（上限 ${judge.breaker.limit}）`
              : ''}
            。自动停机和自动修复已暂停。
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
      {judge?.healStopped?.length ? (
        <div className='rounded-lg border border-amber-500/40 bg-amber-500/5 p-3 text-sm'>
          自愈已停止、需要人工处理：
          {judge.healStopped.map((h) => (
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
              <TableHead>调度开关</TableHead>
              <TableHead>当前可用</TableHead>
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
                <TableCell className='text-xs'>
                  {r.schedule_off ? '关' : '开'}
                </TableCell>
                <TableCell
                  className={cn(
                    'text-xs',
                    !r.availability.available &&
                      'text-amber-600 dark:text-amber-400'
                  )}
                  title={r.availability.reasons.join(' · ')}
                >
                  {r.availability.available
                    ? '可用'
                    : r.availability.unavailable_since
                      ? `不可用 · ${fmtAgo(r.availability.unavailable_since)}`
                      : '不可用'}
                </TableCell>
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
                  colSpan={8}
                  className='text-center text-muted-foreground'
                >
                  {!q.data
                    ? q.isError
                      ? '加载失败'
                      : '加载中…'
                    : q.data.items.length
                      ? '没有符合筛选的槽位'
                      : '没有槽位'}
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
