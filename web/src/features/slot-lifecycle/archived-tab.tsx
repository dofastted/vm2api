import { useQuery } from '@tanstack/react-query'
import { api } from '@/lib/api'
import { fmtAgo } from '@/lib/format'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import {
  archiveCount,
  errMessage,
  remotePending,
  type ArchivedResponse,
} from './shared'

const MIB = 1048576

export function ArchivedTab() {
  const q = useQuery({
    queryKey: ['panel', 'slot-lifecycle', 'archived'],
    queryFn: ({ signal }) =>
      api<ArchivedResponse>('/api/panel/lifecycle/archived', { signal }),
  })
  const data = q.data
  const items = data?.items ?? []
  const maxDays = data?.usage?.max_age_days ?? 180
  const maxBytes = data?.usage?.max_bytes ?? 2 * 1024 * MIB
  return (
    <div className='space-y-2'>
      {q.isError ? (
        <div
          role='alert'
          className='rounded-lg border border-red-500/40 bg-red-500/5 p-3 text-sm'
        >
          {data ? '刷新失败，下面是上次读到的数据：' : '读取归档失败：'}
          {errMessage(q.error)}
        </div>
      ) : null}
      <div className='text-sm text-muted-foreground'>
        {data
          ? `共 ${archiveCount(data)} 份，${((data.usage?.bytes ?? 0) / MIB).toFixed(1)} MiB（保留 ${maxDays} 天，上限 ${(maxBytes / 1024 / MIB).toFixed(0)} GiB）`
          : q.isError
            ? '—'
            : '加载中…'}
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
            {items.map((a) => (
              <TableRow key={`${a.slot_id}-${a.archived_at}`}>
                <TableCell className='font-mono text-xs'>
                  {a.slot_code || a.slot_id}
                </TableCell>
                <TableCell>{a.email || '—'}</TableCell>
                <TableCell className='text-xs'>
                  {a.archived_at ? fmtAgo(a.archived_at) : '—'}
                </TableCell>
                <TableCell className='text-xs'>
                  {a.invalid ? (
                    <span className='text-red-600 dark:text-red-400'>
                      记录损坏{a.record_error ? `（${a.record_error}）` : ''}
                    </span>
                  ) : (
                    <>
                      {a.source || '—'}
                      {a.actor ? ` · ${a.actor}` : ''}
                      {remotePending(a) ? ' · 远端未清' : ''}
                    </>
                  )}
                </TableCell>
                <TableCell className='text-xs'>
                  {a.invalid
                    ? '未知'
                    : a.missing?.length
                      ? a.missing.join('、')
                      : '—'}
                </TableCell>
              </TableRow>
            ))}
            {items.length === 0 ? (
              <TableRow>
                <TableCell
                  colSpan={5}
                  className='text-center text-muted-foreground'
                >
                  {data ? '没有归档' : q.isError ? '加载失败' : '加载中…'}
                </TableCell>
              </TableRow>
            ) : null}
          </TableBody>
        </Table>
      </div>
    </div>
  )
}
