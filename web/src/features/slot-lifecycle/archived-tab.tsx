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
import type { ArchivedRow } from './shared'

export function ArchivedTab() {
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
