import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { fmtAgo } from '@/lib/format'
import { Button } from '@/components/ui/button'
import {
  Sheet,
  SheetContent,
  SheetDescription,
  SheetHeader,
  SheetTitle,
} from '@/components/ui/sheet'
import { Textarea } from '@/components/ui/textarea'
import { CLASS_LABELS, errMessage, type SlotRow } from './shared'
import { StateText } from './state-text'

export function SlotDetail({
  id,
  onClose,
}: {
  id: string | null
  onClose: () => void
}) {
  const qc = useQueryClient()
  const [note, setNote] = useState('')
  // 备注草稿只属于当前打开的这一个槽：换槽或关闭（id → null）后清空，
  // 不能把 A 的备注带进 B 的隔离请求。
  const [noteFor, setNoteFor] = useState(id)
  if (noteFor !== id) {
    setNoteFor(id)
    setNote('')
  }
  const detail = useQuery({
    queryKey: ['panel', 'slot-lifecycle', 'slot', id],
    queryFn: ({ signal }) =>
      api<SlotRow>(`/api/panel/lifecycle/slots/${encodeURIComponent(id!)}`, {
        signal,
      }),
    enabled: !!id,
  })
  const act = useMutation({
    mutationFn: (v: {
      id: string
      action: 'quarantine' | 'restore' | 'retire'
      note: string
    }) =>
      api(
        `/api/panel/lifecycle/slots/${encodeURIComponent(v.id)}/${v.action}`,
        {
          method: 'POST',
          body: JSON.stringify({ note: v.note || undefined }),
        }
      ),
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
  const runAction = (action: 'quarantine' | 'restore' | 'retire') => {
    if (id) act.mutate({ id, action, note })
  }
  return (
    <Sheet open={!!id} onOpenChange={(o) => !o && onClose()}>
      <SheetContent className='w-full overflow-y-auto sm:max-w-xl'>
        <SheetHeader>
          <SheetTitle>{row?.name || row?.slot_code || id}</SheetTitle>
          <SheetDescription>
            {row?.email || '—'} · {id}
          </SheetDescription>
        </SheetHeader>
        {detail.isError ? (
          <div
            role='alert'
            className='mx-4 flex flex-wrap items-center justify-between gap-2 rounded-md border border-red-500/40 bg-red-500/5 p-3 text-sm'
          >
            <span>
              {row ? '刷新失败，下面是上次读到的数据：' : '读取槽位失败：'}
              {errMessage(detail.error)}
            </span>
            <Button
              size='sm'
              variant='outline'
              onClick={() => void detail.refetch()}
            >
              重试
            </Button>
          </div>
        ) : null}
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
              <div>调度开关：{row.schedule_off ? '关' : '开'}</div>
              <div>
                当前可用：
                {row.availability.available ? (
                  '可用'
                ) : (
                  <span className='text-amber-600 dark:text-amber-400'>
                    不可用
                    {row.availability.unavailable_since
                      ? `（${fmtAgo(row.availability.unavailable_since)}起）`
                      : ''}
                  </span>
                )}
              </div>
              {!row.availability.available ? (
                <div className='col-span-2 font-mono text-xs break-all text-muted-foreground'>
                  {row.availability.reasons.join(' · ')}
                </div>
              ) : null}
              {row.auto_stop ? (
                <div className='col-span-2'>
                  自动停机：{row.auto_stop.state}
                  {row.auto_stop.due_at
                    ? `，${fmtAgo(row.auto_stop.due_at)}`
                    : ''}
                </div>
              ) : null}
              {lc.review === 'flapping' ? (
                <div className='col-span-2 text-amber-600 dark:text-amber-400'>
                  一天内两次复核后放出又被判死，已停止自动处理，需要人工确认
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
                      <span className='font-mono text-xs'>
                        {e.code ?? e.reasons?.join(' · ') ?? '—'}
                      </span>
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
                      onClick={() => runAction('restore')}
                    >
                      复核并恢复
                    </Button>
                  ) : (
                    <Button
                      size='sm'
                      variant='outline'
                      disabled={act.isPending}
                      onClick={() => runAction('quarantine')}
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
                        runAction('retire')
                    }}
                  >
                    退役
                  </Button>
                </div>
              </div>
            ) : null}
          </div>
        ) : detail.isError ? null : (
          <div className='p-4 text-sm text-muted-foreground'>加载中…</div>
        )}
      </SheetContent>
    </Sheet>
  )
}
