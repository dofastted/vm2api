import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Download } from 'lucide-react'
import { toast } from 'sonner'
import { ApiError, api, panelFetch } from '@/lib/api'
import { fmtBytes, fmtExpiresAt } from '@/lib/format'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { ConfirmDialog } from '@/components/confirm-dialog'
import {
  backupConfigQueryOptions,
  backupsQueryOptions,
  routingQueryOptions,
} from '@/features/settings/queries'
import {
  backupActionDisabled,
  backupActionDisabledReason,
  backupEngineLabel,
  backupFormatBadge,
  backupRestoreDisabled,
  parseBackupFilename,
} from './backup-utils'

const BACKUP_KIND_LABELS: Record<string, string> = {
  manual: '手动',
  scheduled: '自动',
  pre_restore: '恢复前快照',
  imported: '磁盘导入',
}

function backupKindLabel(kind?: string): string {
  if (!kind) return '—'
  return BACKUP_KIND_LABELS[kind] || kind
}

export function BackupRecords() {
  const qc = useQueryClient()
  const list = useQuery(backupsQueryOptions())
  const cfg = useQuery(backupConfigQueryOptions())
  const [restoreId, setRestoreId] = useState('')
  const [deleteId, setDeleteId] = useState('')
  const [downloadingId, setDownloadingId] = useState<string | null>(null)

  const invalidateBackups = () =>
    Promise.all([
      qc.invalidateQueries({ queryKey: backupsQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: backupConfigQueryOptions().queryKey }),
    ])

  const create = useMutation({
    mutationFn: () => api('/api/panel/backups', { method: 'POST', body: '{}' }),
    onSuccess: async () => {
      toast.success('已创建备份')
      await invalidateBackups()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const restore = useMutation({
    mutationFn: (id: string) =>
      api(`/api/panel/backups/${encodeURIComponent(id)}/restore`, {
        method: 'POST',
        body: JSON.stringify({ confirm: true }),
      }),
    onSuccess: async () => {
      toast.success('备份已恢复')
      setRestoreId('')
      await Promise.all([
        qc.invalidateQueries({ queryKey: routingQueryOptions().queryKey }),
        invalidateBackups(),
        qc.invalidateQueries({ queryKey: ['panel'] }),
      ])
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const remove = useMutation({
    mutationFn: (id: string) =>
      api(`/api/panel/backups/${encodeURIComponent(id)}`, {
        method: 'DELETE',
      }),
    onSuccess: async () => {
      toast.success('备份已删除')
      setDeleteId('')
      await invalidateBackups()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const items = list.data?.items || []
  const currentEngine = list.data?.engine

  async function download(id: string, fallbackName?: string | null) {
    setDownloadingId(id)
    try {
      const res = await panelFetch(
        `/api/panel/backups/${encodeURIComponent(id)}/download`
      )
      if (!res.ok) {
        const payload = (await res.json().catch(() => null)) as {
          error?: { message?: string }
        } | null
        throw new ApiError(payload?.error?.message || '下载失败', res.status)
      }
      const blob = await res.blob()
      const url = URL.createObjectURL(blob)
      const a = document.createElement('a')
      a.href = url
      a.download = parseBackupFilename(
        res.headers.get('content-disposition'),
        id,
        fallbackName
      )
      a.click()
      URL.revokeObjectURL(url)
    } finally {
      setDownloadingId((prev) => (prev === id ? null : prev))
    }
  }

  return (
    <div className='space-y-3'>
      <div className='flex flex-wrap items-center justify-between gap-3'>
        <p className='set-hint'>
          {cfg.data?.next_auto_at
            ? `下次自动备份：${fmtExpiresAt(cfg.data.next_auto_at)}。`
            : ''}
          {currentEngine
            ? `当前数据库：${backupEngineLabel(currentEngine)}。`
            : ''}
        </p>
        <Button
          size='sm'
          onClick={() => create.mutate()}
          disabled={create.isPending || restore.isPending || remove.isPending}
          loading={create.isPending}
        >
          创建备份
        </Button>
      </div>
      {items.length === 0 ? (
        list.error ? (
          <p role='alert' className='text-sm text-destructive'>
            无法读取备份记录：
            {list.error instanceof Error ? list.error.message : '请稍后重试'}
          </p>
        ) : (
          <p className='text-sm text-muted-foreground'>
            {list.isLoading ? '读取备份记录…' : '暂无备份记录。'}
          </p>
        )
      ) : (
        <Table className='m-cards'>
          <caption className='sr-only'>备份记录列表</caption>
          <TableHeader>
            <TableRow>
              <TableHead scope='col'>ID</TableHead>
              <TableHead scope='col'>类型</TableHead>
              <TableHead scope='col'>引擎 / 格式</TableHead>
              <TableHead scope='col'>时间</TableHead>
              <TableHead scope='col'>大小</TableHead>
              <TableHead scope='col'>状态</TableHead>
              <TableHead scope='col' className='text-right'>
                操作
              </TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {items.map((b) => {
              const actionDisabled = backupActionDisabled(b)
              const actionReason = backupActionDisabledReason(b)
              const restoreState = backupRestoreDisabled(b, currentEngine)
              const crossEngine = !actionDisabled && restoreState.disabled
              const formatBadge = backupFormatBadge(b)
              const sizeValue = b.size_bytes ?? b.size
              const statusOk = b.status === 'ok'
              const missingFile = statusOk && b.file_exists !== true
              return (
                <TableRow key={b.id}>
                  <TableCell data-m='head' className='font-mono text-xs'>
                    {b.id}
                  </TableCell>
                  <TableCell data-label='类型' className='text-xs'>
                    {backupKindLabel(b.kind)}
                  </TableCell>
                  <TableCell data-label='引擎 / 格式' className='text-xs'>
                    {formatBadge ? (
                      <Badge
                        variant={crossEngine ? 'destructive' : 'outline'}
                        className='font-mono text-[11px]'
                      >
                        {formatBadge}
                      </Badge>
                    ) : (
                      <span className='text-muted-foreground'>—</span>
                    )}
                  </TableCell>
                  <TableCell data-label='时间' className='text-xs tabular-nums'>
                    {fmtExpiresAt(b.created_at)}
                  </TableCell>
                  <TableCell
                    data-label='大小'
                    className='font-mono text-xs tabular-nums'
                  >
                    {sizeValue != null ? fmtBytes(sizeValue) : '—'}
                  </TableCell>
                  <TableCell data-m='end' className='space-y-1'>
                    <Badge
                      variant={
                        statusOk && !missingFile ? 'secondary' : 'destructive'
                      }
                    >
                      {!statusOk ? '失败' : missingFile ? '文件缺失' : '正常'}
                    </Badge>
                    {crossEngine && restoreState.reason ? (
                      <p className='max-w-xs text-xs text-amber-600 dark:text-amber-400'>
                        {restoreState.reason}
                      </p>
                    ) : null}
                    {b.error ? (
                      <p className='max-w-xs text-xs break-all text-destructive'>
                        {b.error}
                      </p>
                    ) : null}
                  </TableCell>
                  <TableCell
                    data-m='full'
                    className='space-x-1 text-right whitespace-nowrap max-md:space-x-2'
                  >
                    <Button
                      size='sm'
                      variant='outline'
                      loading={downloadingId === b.id}
                      disabled={actionDisabled || downloadingId === b.id}
                      aria-label={`下载备份 ${b.id}`}
                      title={actionReason}
                      onClick={() =>
                        download(b.id, b.file_name).catch((e: Error) =>
                          toast.error(e.message)
                        )
                      }
                    >
                      <Download aria-hidden='true' />
                      下载
                    </Button>
                    <Button
                      size='sm'
                      variant='destructive-outline'
                      aria-label={`恢复备份 ${b.id}`}
                      disabled={
                        restoreState.disabled ||
                        restore.isPending ||
                        remove.isPending
                      }
                      title={restoreState.reason}
                      onClick={() => setRestoreId(b.id)}
                    >
                      恢复
                    </Button>
                    <Button
                      size='sm'
                      variant='destructive-outline'
                      aria-label={`删除备份 ${b.id}`}
                      disabled={restore.isPending || remove.isPending}
                      onClick={() => setDeleteId(b.id)}
                    >
                      删除
                    </Button>
                  </TableCell>
                </TableRow>
              )
            })}
          </TableBody>
        </Table>
      )}
      <ConfirmDialog
        open={!!restoreId}
        onOpenChange={(open) => {
          if (!open && !restore.isPending) setRestoreId('')
        }}
        title='恢复这份备份？'
        desc='会覆盖当前的全部数据，恢复期间不能接请求。开始前会先自动备份一次。'
        confirmText='恢复备份'
        cancelBtnText='取消'
        destructive
        isLoading={restore.isPending}
        handleConfirm={() => {
          if (restoreId && !restore.isPending) restore.mutate(restoreId)
        }}
      />
      <ConfirmDialog
        open={!!deleteId}
        onOpenChange={(open) => {
          if (!open && !remove.isPending) setDeleteId('')
        }}
        title='删除这份备份？'
        desc={`记录和文件会一起删除，不能恢复：${deleteId}`}
        confirmText='删除备份'
        cancelBtnText='取消'
        destructive
        isLoading={remove.isPending}
        handleConfirm={() => {
          if (deleteId && !remove.isPending) remove.mutate(deleteId)
        }}
      />
    </div>
  )
}
