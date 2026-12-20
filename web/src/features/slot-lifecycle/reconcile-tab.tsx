import { useMemo } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { fmtAgo } from '@/lib/format'
import { Button } from '@/components/ui/button'
import {
  CHECK_LABELS,
  errMessage,
  type ReconcileItem,
  type ReconcileReport,
} from './shared'

export function ReconcileTab() {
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
      api<{
        started?: boolean
        reconcile?: {
          fixed: Record<string, number> | null
          fixed_total?: Record<string, number>
          rounds?: number
        } | null
      }>('/api/panel/lifecycle/reconcile/fix', {
        method: 'POST',
        body: JSON.stringify({ classes: [check], dry_run: false }),
      }),
    onSuccess: (d, check) => {
      const refresh = () =>
        void qc.invalidateQueries({
          queryKey: ['panel', 'slot-lifecycle', 'reconcile'],
        })
      if (d.started) {
        toast.success(`${check} 还在清理，结果稍后见上次对账`)
        setTimeout(refresh, 30_000)
      } else {
        const rc = d.reconcile
        const n = rc?.fixed_total?.[check] ?? rc?.fixed?.[check] ?? 0
        toast.success(
          `${check} 修复 ${n} 项${rc?.rounds && rc.rounds > 1 ? `（${rc.rounds} 轮）` : ''}`
        )
      }
      refresh()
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
          {rc?.rounds && rc.rounds > 1 ? `（连续 ${rc.rounds} 轮清积压）` : ''}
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
                          `清完 ${check} 中已连续两次确认的 ${ready} 项？每轮修复前都会重新扫描、逐项再核对一次`
                        )
                      )
                        fix.mutate(check)
                    }}
                  >
                    清完已确认的 {ready} 项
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
