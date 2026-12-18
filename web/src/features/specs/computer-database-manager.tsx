import { Suspense, lazy, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type {
  ComputerDatabaseKind,
  ComputerDatabaseReport,
  DatabaseImportMode,
  SharedDatabase,
} from '@/types/panel-computer-specs'
import { toast } from 'sonner'
import { api, isApiError, panelFetch } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Textarea } from '@/components/ui/textarea'
import { Segmented } from '@/components/choice-tiles'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { vmCreateOptionsQueryOptions } from '@/features/vm/queries'
import { strippedSummary } from './custom-spec-manager'
import {
  DATABASE_FILE_ACCEPT,
  DATABASE_IMPORT_MODES,
  DATABASE_MAX_BYTES,
  canImportDatabase,
  databaseImportBody,
  importPreviewKey,
  previewStillCurrent,
} from './custom-spec-model'
import { sharedDatabaseQueryOptions } from './queries'
import { MoreHorizontalIcon, RotateCcwIcon, Trash2Icon } from './spec-icons'

const LazyDatabaseClearMenu = lazy(() => import('./database-clear-menu'))

const KIND_LABEL: Record<ComputerDatabaseKind, string> = {
  macos: 'macOS',
  pc: 'PC',
}

function formatTime(iso: string | null | undefined): string {
  if (!iso) return '—'
  const d = new Date(iso)
  if (Number.isNaN(d.getTime())) return iso
  const p = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`
}

async function downloadTemplate(kind: 'macos' | 'pc') {
  try {
    const res = await panelFetch(
      `/api/panel/computer-databases/template?kind=${kind}`
    )
    if (!res.ok) throw new Error(`下载失败（HTTP ${res.status}）`)
    const url = URL.createObjectURL(await res.blob())
    const a = document.createElement('a')
    a.href = url
    a.download = `computer-db-${kind}-template.json`
    a.click()
    URL.revokeObjectURL(url)
  } catch (error) {
    toast.error((error as Error).message)
  }
}

/** 后端拒收（密钥、超限、格式错）时给出带路径的说明；从不回显原文。 */
export function rejectionText(error: unknown): string {
  if (!isApiError(error)) return (error as Error)?.message || '校验失败'
  const details = error.details as { path?: unknown } | undefined
  const path =
    typeof details?.path === 'string' && details.path ? details.path : ''
  return path ? `${error.message}（位置：${path}）` : error.message
}

export function ReportView({ report }: { report: ComputerDatabaseReport }) {
  const stripped = strippedSummary(report.stripped_fields)
  const ignored = Object.keys(report.ignored_fields || {})
  return (
    <div
      className='space-y-2 rounded-md border p-3 text-sm'
      data-testid='database-report'
    >
      <p className='tabular-nums'>
        有效模板 <strong>{report.entries}</strong> / {report.total} 条
        <span className='text-muted-foreground'>
          {' '}
          · macOS {report.distribution.macos} · PC {report.distribution.pc}
        </span>
      </p>
      {stripped ? (
        <p className='text-xs text-muted-foreground'>{stripped}</p>
      ) : null}
      {ignored.length ? (
        <p className='text-xs text-muted-foreground'>
          已忽略非白名单字段：{ignored.slice(0, 8).join('、')}
          {ignored.length > 8 ? ` 等 ${ignored.length} 个` : ''}
        </p>
      ) : null}
      {report.warnings.map((w) => (
        <p key={w} className='text-xs text-[color:var(--status-caution)]'>
          {w}
        </p>
      ))}
      {report.errors.length ? (
        <ul className='space-y-0.5 text-xs text-[color:var(--status-bad)]'>
          {report.errors.slice(0, 10).map((e, i) => (
            <li key={i}>{e.message}</li>
          ))}
          {report.errors.length > 10 ? (
            <li>另有 {report.errors.length - 10} 条错误</li>
          ) : null}
        </ul>
      ) : null}
    </div>
  )
}

/** 「校验并预览」：干跑按所选导入方式判定（满库选「按系统替换」不会被当成追加误禁）。 */
export function validateDatabaseImport(req: {
  content: string
  mode: DatabaseImportMode
}): Promise<ComputerDatabaseReport> {
  return api<ComputerDatabaseReport>('/api/panel/computer-databases/validate', {
    method: 'POST',
    body: JSON.stringify(databaseImportBody(req)),
  })
}

function useInvalidateDatabase() {
  const qc = useQueryClient()
  return () =>
    Promise.all([
      qc.invalidateQueries({ queryKey: sharedDatabaseQueryOptions().queryKey }),
      qc.invalidateQueries({
        queryKey: vmCreateOptionsQueryOptions().queryKey,
      }),
    ])
}

function DatabaseImport({ onDone }: { onDone: () => void }) {
  const invalidate = useInvalidateDatabase()
  const [content, setContent] = useState('')
  const [mode, setMode] = useState<DatabaseImportMode>('append')
  // 预览绑定到发起它的那次请求与内容指纹：迟到的旧响应丢弃，内容或方式变了就作废。
  const [preview, setPreview] = useState<{
    report: ComputerDatabaseReport
    key: string
  } | null>(null)
  const [rejected, setRejected] = useState('')
  const latestRequest = useRef(0)
  const currentKey = importPreviewKey(content, mode)
  const report = preview && preview.key === currentKey ? preview.report : null

  const reset = () => {
    latestRequest.current += 1
    setPreview(null)
    setRejected('')
  }

  const pickFile = async (file: File | undefined) => {
    reset()
    if (!file) return
    if (file.size > DATABASE_MAX_BYTES) {
      setRejected('文件超过 2 MiB 上限')
      return
    }
    setContent(await file.text())
  }

  const validate = useMutation({
    mutationFn: async (req: {
      id: number
      key: string
      content: string
      mode: DatabaseImportMode
    }) => ({
      req,
      report: await validateDatabaseImport({
        content: req.content,
        mode: req.mode,
      }),
    }),
    onSuccess: ({ req, report: r }) => {
      if (
        previewStillCurrent({
          requestId: req.id,
          latestId: latestRequest.current,
          key: req.key,
          currentKey: importPreviewKey(contentRef.current, modeRef.current),
        })
      )
        setPreview({ report: r, key: req.key })
    },
    onError: (error, req) => {
      if (req.id === latestRequest.current) setRejected(rejectionText(error))
    },
  })
  const contentRef = useRef(content)
  contentRef.current = content
  const modeRef = useRef(mode)
  modeRef.current = mode
  const startValidate = () => {
    reset()
    validate.mutate({
      id: latestRequest.current,
      key: currentKey,
      content,
      mode,
    })
  }

  const save = useMutation({
    mutationFn: () =>
      api<{ database: SharedDatabase; report: ComputerDatabaseReport }>(
        '/api/panel/computer-databases',
        {
          method: 'POST',
          body: JSON.stringify(databaseImportBody({ content, mode })),
        }
      ),
    onSuccess: async (res) => {
      const r = res.report
      const parts = [`新增 ${r.added ?? 0} 条`]
      if (r.duplicates) parts.push(`跳过重复 ${r.duplicates} 条`)
      if (r.replaced) parts.push(`替换掉 ${r.replaced} 条`)
      toast.success(`已导入共享真机数据库：${parts.join('，')}`, {
        description: strippedSummary(r.stripped_fields) || undefined,
      })
      await invalidate()
      onDone()
    },
    onError: (error) => setRejected(rejectionText(error)),
  })

  const tooBig = new Blob([content]).size > DATABASE_MAX_BYTES
  const canSave =
    canImportDatabase(report) && !save.isPending && !validate.isPending

  return (
    <div className='space-y-3 rounded-md border p-4'>
      <div className='space-y-1.5'>
        <Label htmlFor='computer-db-file'>
          选择文件（.json / .jsonl / .ndjson）
        </Label>
        <Input
          id='computer-db-file'
          type='file'
          accept={DATABASE_FILE_ACCEPT}
          aria-invalid={!!rejected || tooBig}
          aria-describedby={
            rejected || tooBig ? 'computer-db-error' : undefined
          }
          onChange={(e) => void pickFile(e.target.files?.[0])}
        />
      </div>
      <div className='space-y-1.5'>
        <Label htmlFor='computer-db-content'>或直接粘贴</Label>
        <Textarea
          id='computer-db-content'
          className='h-40 font-mono text-xs'
          spellCheck={false}
          placeholder='macos_machine_profiles.json / pc_dmi_profiles.json 格式，或每行一条的 JSONL'
          value={content}
          aria-invalid={!!rejected || tooBig}
          aria-describedby={
            rejected || tooBig ? 'computer-db-error' : undefined
          }
          onChange={(e) => {
            setContent(e.target.value)
            reset()
          }}
        />
        <p className='text-xs text-muted-foreground'>
          单次最多 200 条、2 MiB；共享库每种系统最多 200
          条。序列号、UUID、MAC、用户名、主机名等个人设备标识会在保存前剥离；含
          API 密钥或凭证的内容整批拒收、不落盘。
        </p>
      </div>
      <div className='flex flex-wrap items-center gap-2'>
        <Button
          type='button'
          size='sm'
          variant='ghost'
          onClick={() => void downloadTemplate('macos')}
        >
          下载 macOS 样例
        </Button>
        <Button
          type='button'
          size='sm'
          variant='ghost'
          onClick={() => void downloadTemplate('pc')}
        >
          下载 PC 样例
        </Button>
      </div>

      {rejected ? (
        <p
          id='computer-db-error'
          role='alert'
          className='text-sm text-[color:var(--status-bad)]'
        >
          {rejected}
        </p>
      ) : null}
      {report ? <ReportView report={report} /> : null}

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
          onChange={(m) => {
            setMode(m)
            reset()
          }}
          options={DATABASE_IMPORT_MODES.map(([value, label]) => ({
            value,
            label,
          }))}
        />
        <p className='text-xs text-muted-foreground'>
          {DATABASE_IMPORT_MODES.find(([m]) => m === mode)?.[2]}
        </p>
      </div>

      <div className='flex flex-wrap items-center gap-2'>
        <Button
          type='button'
          size='sm'
          variant='outline'
          loading={validate.isPending}
          disabled={!content.trim() || tooBig || validate.isPending}
          onClick={startValidate}
        >
          {validate.isPending ? '校验中…' : '校验并预览'}
        </Button>
        <Button
          type='button'
          size='sm'
          loading={save.isPending}
          disabled={!canSave}
          onClick={() => save.mutate()}
        >
          {save.isPending ? '导入中…' : '确认导入'}
        </Button>
        <Button type='button' size='sm' variant='ghost' onClick={onDone}>
          取消
        </Button>
        {tooBig ? (
          <span
            id={!rejected ? 'computer-db-error' : undefined}
            role='alert'
            className='text-xs text-[color:var(--status-bad)]'
          >
            内容超过 2 MiB 上限
          </span>
        ) : null}
      </div>
    </div>
  )
}

type ClearTarget = ComputerDatabaseKind | 'all'
type PendingDelete =
  | { type: 'entry'; id: string; label: string }
  | { type: 'clear'; kind: ClearTarget }

const CLEAR_LABEL: Record<ClearTarget, string> = {
  macos: '全部 macOS 模板',
  pc: '全部 PC 模板',
  all: '整个共享真机数据库',
}

/** 系统唯一的共享真机数据库：统计、条目、导入（干跑预览 → 确认）、删除单条 / 按系统清空。 */
export function ComputerDatabaseManager() {
  const invalidate = useInvalidateDatabase()
  const db = useQuery(sharedDatabaseQueryOptions())
  const [importing, setImporting] = useState(false)
  const [showItems, setShowItems] = useState(false)
  const [clearMenuReady, setClearMenuReady] = useState(false)
  const [pending, setPending] = useState<PendingDelete | null>(null)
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
  const clearKinds = (['macos', 'pc'] as const).filter(
    (k) => (data?.distribution[k] ?? 0) > 0
  )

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
            macOS {data.distribution.macos} · PC {data.distribution.pc}
          </span>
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
                  <RotateCcwIcon className='size-3.5' />
                  清空 {KIND_LABEL[k]}
                </Button>
              ))}
              {clearKinds.length > 1 ? (
                clearMenuReady ? (
                  <Suspense
                    fallback={
                      <Button
                        type='button'
                        size='sm'
                        variant='ghost'
                        aria-label='更多清空操作'
                      >
                        <MoreHorizontalIcon className='size-3.5' />
                        更多
                      </Button>
                    }
                  >
                    <LazyDatabaseClearMenu
                      secondaryKind={clearKinds[1]}
                      kindLabel={KIND_LABEL[clearKinds[1]]}
                      onClear={(kind) => setPending({ type: 'clear', kind })}
                    />
                  </Suspense>
                ) : (
                  <Button
                    type='button'
                    size='sm'
                    variant='ghost'
                    aria-label='更多清空操作'
                    aria-haspopup='menu'
                    aria-expanded={false}
                    onClick={() => setClearMenuReady(true)}
                  >
                    <MoreHorizontalIcon className='size-3.5' />
                    更多
                  </Button>
                )
              ) : (
                <Button
                  type='button'
                  size='sm'
                  variant='destructive-outline'
                  onClick={() => setPending({ type: 'clear', kind: 'all' })}
                >
                  <RotateCcwIcon className='size-3.5' />
                  清空全部模板
                </Button>
              )}
            </span>
          ) : null}
        </div>
      ) : null}
      {data && !total ? (
        <p className='text-sm text-muted-foreground'>
          共享真机数据库还是空的。导入 macOS / PC
          真机规格表后，所有成员建槽时都可选「共享真机数据库」或「合并」。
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
        <DatabaseImport onDone={() => setImporting(false)} />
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
