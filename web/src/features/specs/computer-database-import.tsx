import { useRef, useState, type ReactNode } from 'react'
import { useMutation } from '@tanstack/react-query'
import type {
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
import {
  DATABASE_FILE_ACCEPT,
  DATABASE_MAX_BYTES,
  canImportDatabase,
  databaseImportBody,
  importPreviewKey,
  previewStillCurrent,
  strippedSummary,
} from './custom-spec-model'

async function downloadTemplate(kind: 'linux' | 'macos' | 'windows') {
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
          · Linux {report.distribution.linux ?? report.distribution.pc} · macOS{' '}
          {report.distribution.macos} · Windows{' '}
          {report.distribution.windows ?? 0}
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

export function validateDatabaseImport(req: {
  content: string
  mode: DatabaseImportMode
}): Promise<ComputerDatabaseReport> {
  return api<ComputerDatabaseReport>('/api/panel/computer-databases/validate', {
    method: 'POST',
    body: JSON.stringify(databaseImportBody(req)),
  })
}

export default function DatabaseImport({
  renderMode,
  onSaved,
  onDone,
}: {
  renderMode: (
    mode: DatabaseImportMode,
    onChange: (next: DatabaseImportMode) => void
  ) => ReactNode
  onSaved: () => Promise<unknown>
  onDone: () => void
}) {
  const [content, setContent] = useState('')
  const [mode, setMode] = useState<DatabaseImportMode>('append')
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
      await onSaved()
      onDone()
    },
    onError: (error) => setRejected(rejectionText(error)),
  })

  const tooBig = new Blob([content]).size > DATABASE_MAX_BYTES
  const canSave =
    canImportDatabase(report) && !save.isPending && !validate.isPending
  const errProps =
    rejected || tooBig
      ? ({
          'aria-invalid': true,
          'aria-describedby': 'computer-db-error',
        } as const)
      : undefined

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
          {...errProps}
          onChange={(e) => void pickFile(e.target.files?.[0])}
        />
      </div>
      <div className='space-y-1.5'>
        <Label htmlFor='computer-db-content'>或直接粘贴</Label>
        <Textarea
          id='computer-db-content'
          className='h-40 font-mono text-xs'
          spellCheck={false}
          placeholder='Linux / macOS / Windows 真机库 JSON 格式，或每行一条的 JSONL'
          value={content}
          {...errProps}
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
          onClick={() => void downloadTemplate('linux')}
        >
          下载 Linux 样例
        </Button>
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
          onClick={() => void downloadTemplate('windows')}
        >
          下载 Windows 样例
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

      {renderMode(mode, (m) => {
        setMode(m)
        reset()
      })}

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
