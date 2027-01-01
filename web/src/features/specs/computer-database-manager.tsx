import { Suspense, lazy, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type { ComputerDatabaseKind } from '@/types/panel-computer-specs'
import { RotateCcw } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Segmented } from '@/components/choice-tiles'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { DATABASE_IMPORT_MODES } from './custom-spec-model'
import DatabaseClearMenu from './database-clear-menu'
import { invalidateSpecData, sharedDatabaseQueryOptions } from './queries'
import { Trash2Icon } from './spec-icons'

const LazyDatabaseImport = lazy(() => import('./computer-database-import'))

const KIND_LABEL: Record<ComputerDatabaseKind, string> = {
  linux: 'Linux',
  macos: 'macOS',
  windows: 'Windows',
  pc: 'Linux',
}

function formatTime(iso: string | null | undefined): string {
  if (!iso) return '—'
  const d = new Date(iso)
  if (Number.isNaN(d.getTime())) return iso
  const p = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`
}

type ClearTarget = ComputerDatabaseKind | 'all'
type PendingDelete =
  | { type: 'entry'; id: string; label: string }
  | { type: 'clear'; kind: ClearTarget }

const CLEAR_LABEL: Record<ClearTarget, string> = {
  linux: '全部 Linux 模板',
  macos: '全部 macOS 模板',
  windows: '全部 Windows 模板',
  pc: '全部 Linux 模板',
  all: '整个共享真机数据库',
}

export function ComputerDatabaseManager() {
  const qc = useQueryClient()
  const invalidate = () =>
    invalidateSpecData(qc, sharedDatabaseQueryOptions().queryKey)
  const db = useQuery(sharedDatabaseQueryOptions())
  const [importing, setImporting] = useState(false)
  const [showItems, setShowItems] = useState(false)
  const [pending, setPending] = useState<PendingDelete | null>(null)
  const moreBtnRef = useRef<HTMLButtonElement>(null)
  const remove = useMutation({
    mutationFn: (p: PendingDelete) =>
      p.type === 'entry'
        ? api(`/api/panel/computer-databases/${encodeURIComponent(p.id)}`, {
            method: 'DELETE',
          })
        : api('/api/panel/computer-databases/clear', {
            method: 'POST',
            body: JSON.stringify({ kind: p.kind }),
          }),
    onSuccess: async () => {
      toast.success('已删除；已用它创建的槽位保留自己的固定副本，不受影响')
      setPending(null)
      await invalidate()
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const data = db.data
  const total = data?.entries ?? 0
  const linuxCount = data
    ? (data.distribution.linux ?? data.distribution.pc ?? 0)
    : 0
  const macosCount = data?.distribution.macos ?? 0
  const windowsCount = data?.distribution.windows ?? 0
  const clearKinds = (['linux', 'macos', 'windows'] as const).filter((k) =>
    k === 'linux'
      ? linuxCount > 0
      : k === 'macos'
        ? macosCount > 0
        : windowsCount > 0
  )
  const caps = data?.capabilities

  return (
    <div className='space-y-3'>
      {db.error ? (
        <p className='text-xs text-[color:var(--status-bad)]'>
          {db.error.message}
        </p>
      ) : null}
      {data ? (
        <div className='flex flex-wrap items-center gap-x-4 gap-y-1 rounded-md border px-3 py-2 text-sm'>
          <span className='font-medium tabular-nums'>共 {total} 条模板</span>
          <span className='text-xs text-muted-foreground tabular-nums'>
            Linux {linuxCount} · macOS {macosCount} · Windows {windowsCount}
          </span>
          {caps ? (
            <span className='text-xs text-muted-foreground tabular-nums'>
              {caps.builtin_backup_enabled
                ? `内置备份库：Linux ${caps.builtin_counts.linux} · macOS ${caps.builtin_counts.macos}（arm64 ${caps.builtin_counts.macos_arm64} / x64 ${caps.builtin_counts.macos_x64}）· Windows ${caps.builtin_counts.windows}`
                : '内置备份库：未启用'}
            </span>
          ) : null}
          <span className='text-xs text-muted-foreground'>
            最近更新 {formatTime(data.updated_at)}
            {data.updated_by ? ` · ${data.updated_by}` : ''}
          </span>
          {total ? (
            <span className='ms-auto flex flex-wrap items-center gap-1'>
              <Button
                type='button'
                size='sm'
                variant='ghost'
                onClick={() => setShowItems((v) => !v)}
              >
                {showItems ? '收起条目' : '查看条目'}
              </Button>
              {(clearKinds.length > 1
                ? clearKinds.slice(0, 1)
                : clearKinds
              ).map((k) => (
                <Button
                  key={k}
                  type='button'
                  size='sm'
                  variant='destructive-outline'
                  onClick={() => setPending({ type: 'clear', kind: k })}
                >
                  <RotateCcw className='size-3.5' aria-hidden='true' />
                  清空 {KIND_LABEL[k]}
                </Button>
              ))}
              {clearKinds.length > 1 ? (
                <DatabaseClearMenu
                  secondaryKinds={clearKinds.slice(1)}
                  kindLabel={(k) => KIND_LABEL[k]}
                  triggerRef={moreBtnRef}
                  onClear={(kind) => setPending({ type: 'clear', kind })}
                />
              ) : (
                <Button
                  type='button'
                  size='sm'
                  variant='destructive-outline'
                  onClick={() => setPending({ type: 'clear', kind: 'all' })}
                >
                  <RotateCcw className='size-3.5' aria-hidden='true' />
                  清空全部模板
                </Button>
              )}
            </span>
          ) : null}
        </div>
      ) : null}
      {data && !total ? (
        <p className='text-sm text-muted-foreground'>
          共享真机数据库还是空的。导入 Linux / macOS / Windows
          真机规格表后，所有成员建槽时都可选
          {!caps || caps.builtin_backup_enabled
            ? '「用户自建真机数据库」或「优先用户库，不足回落内置备份」'
            : '「用户自建真机数据库」'}
          。
        </p>
      ) : null}
      {showItems && data?.items.length ? (
        <ul className='max-h-80 divide-y overflow-y-auto rounded-md border'>
          {data.items.map((it) => (
            <li
              key={it.id}
              className='flex flex-wrap items-center gap-x-3 gap-y-1 px-3 py-1.5 [contain-intrinsic-size:auto_2.25rem] [content-visibility:auto]'
            >
              <span className='w-12 text-xs text-muted-foreground'>
                {KIND_LABEL[it.kind]}
              </span>
              <span className='min-w-0 flex-1 truncate text-sm'>
                {it.label || it.id}
              </span>
              <span className='text-[11px] text-muted-foreground tabular-nums'>
                {formatTime(it.added_at)}
              </span>
              <Button
                type='button'
                size='sm'
                variant='destructive-outline'
                onClick={() =>
                  setPending({ type: 'entry', id: it.id, label: it.label })
                }
              >
                <Trash2Icon className='size-3.5' />
                删除模板
              </Button>
            </li>
          ))}
        </ul>
      ) : null}

      {importing ? (
        <Suspense
          fallback={
            <p className='text-xs text-muted-foreground'>正在加载导入表单…</p>
          }
        >
          <LazyDatabaseImport
            onSaved={invalidate}
            onDone={() => setImporting(false)}
            renderMode={(mode, onChange) => (
              <div className='space-y-1.5'>
                <span
                  id='computer-db-mode-label'
                  className='block text-sm leading-none font-medium'
                >
                  导入方式
                </span>
                <Segmented
                  label='导入方式'
                  value={mode}
                  onChange={onChange}
                  options={DATABASE_IMPORT_MODES.map(([value, label]) => ({
                    value,
                    label,
                  }))}
                />
                <p className='text-xs text-muted-foreground'>
                  {DATABASE_IMPORT_MODES.find(([m]) => m === mode)?.[2]}
                </p>
              </div>
            )}
          />
        </Suspense>
      ) : (
        <Button
          type='button'
          size='sm'
          variant='outline'
          onClick={() => setImporting(true)}
        >
          导入到共享真机数据库
        </Button>
      )}

      <ConfirmDialog
        open={!!pending}
        onOpenChange={(open) => !open && setPending(null)}
        returnFocusRef={
          pending?.type === 'clear' &&
          clearKinds.length > 1 &&
          pending.kind !== clearKinds[0]
            ? moreBtnRef
            : undefined
        }
        title={
          pending?.type === 'entry'
            ? '删除模板'
            : pending?.kind === 'all'
              ? '清空全部模板'
              : pending
                ? `清空${KIND_LABEL[pending.kind]}模板`
                : '清空模板'
        }
        desc={
          pending?.type === 'entry'
            ? `删除「${pending.label || pending.id}」？共享库全员可见，删除后所有成员都不再从它抽取；已建的槽位不受影响。`
            : `清空${pending ? CLEAR_LABEL[pending.kind] : ''}？共享库全员可见，所有成员都会受影响；已建的槽位保留自己的固定副本。`
        }
        destructive
        confirmText={
          pending?.type === 'entry'
            ? '删除模板'
            : pending?.kind === 'all'
              ? '清空全部模板'
              : pending
                ? `清空 ${KIND_LABEL[pending.kind]}`
                : '清空模板'
        }
        isLoading={remove.isPending}
        handleConfirm={() => pending && remove.mutate(pending)}
      />
    </div>
  )
}
