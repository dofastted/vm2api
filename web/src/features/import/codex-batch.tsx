import { useEffect, useRef, useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { useBlocker } from '@tanstack/react-router'
import type { StatusTone } from '@/types/status'
import { toast } from 'sonner'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { Textarea } from '@/components/ui/textarea'
import { Segmented } from '@/components/choice-tiles'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { StatusMark } from '@/components/status-mark'
import {
  BatchResults,
  BatchRepair,
  BatchSteps,
  BatchSetup,
  BatchSettings,
} from './batch-flow'
import {
  currentBatchProxy,
  PROXY_RANDOM,
  type BatchProxyChoice,
} from './batch-proxy'
import {
  BatchApplyAllProxyBar,
  BatchProxySelect,
  useBatchProxyOptions,
  type BatchProxyOptionsState,
} from './batch-proxy-select'
import type { BatchSpec } from './batch-slot'
import {
  CODEX_BATCH_MAX,
  leftoverRows,
  previewCodexAccounts,
  previewItemKey,
  previewItemLabel,
  reconcileCodexBatch,
  regenerateCodexLinks,
  resetCodexProxy,
  forgetUnknownCodexRow,
  removeLeftovers,
  retryRow,
  retryRowWithFile,
  setRowProxyChoice,
  startFileBatch,
  startOauthBatch,
  submitBatchCallbacks,
  useCodexBatch,
  type BatchRow,
  type CodexPreview,
  type CodexSource,
} from './codex-batch-store'

const METHODS = [
  { value: 'oauth', label: 'OAuth 授权' },
  { value: 'file', label: '账号文件 / 粘贴 JSON' },
] as const

const tone = (cls: StatusTone['cls'], text: string): StatusTone => ({
  key: cls,
  cls,
  text,
})

const PREVIEW_TONE = {
  ready: tone('ok', '可导入'),
  exists: tone('off', '已存在'),
  duplicate: tone('off', '重复'),
  invalid: tone('bad', '异常'),
}

const readFiles = (files: FileList): Promise<CodexSource[]> =>
  Promise.all(
    Array.from(files, async (file) => ({
      name: file.name,
      text: await file.text(),
    }))
  )

function ErrorText({ error }: { error: Error | null }) {
  return error ? (
    <p role='alert' className='text-sm text-destructive'>
      {error.message}
    </p>
  ) : null
}

export function CodexBatch() {
  const proxyState = useBatchProxyOptions()
  const [method, setMethod] =
    useState<(typeof METHODS)[number]['value']>('oauth')
  const client = useQueryClient()
  const [adding, setAdding] = useState(false)
  const rows = useCodexBatch((state) => state.rows)
  useEffect(() => {
    void reconcileCodexBatch()
  }, [])
  useBlocker({
    enableBeforeUnload: () =>
      rows.some((r) => r.status === 'waiting' || r.status === 'running'),
    shouldBlockFn: () => false,
  })
  const showSetup = !rows.length || adding
  return (
    <div className='max-w-4xl space-y-3'>
      {showSetup ? (
        <>
          <BatchSteps step={method === 'file' ? 1 : 2} />
          <Segmented
            label='上号方式'
            value={method}
            onChange={setMethod}
            options={[...METHODS]}
          />
          {method === 'oauth' ? (
            <BatchSetup
              kind='codex'
              max={CODEX_BATCH_MAX}
              proxyState={proxyState}
              onStart={async (choices, spec) => {
                await startOauthBatch(client, choices, spec)
                setAdding(false)
              }}
            />
          ) : (
            <FilePanel
              proxyState={proxyState}
              onAdded={() => setAdding(false)}
            />
          )}
          {rows.length ? (
            <Button variant='outline' onClick={() => setAdding(false)}>
              返回当前批次
            </Button>
          ) : null}
        </>
      ) : (
        <Results
          rows={rows}
          proxyState={proxyState}
          onAdd={() => setAdding(true)}
        />
      )}
    </div>
  )
}

function Callbacks() {
  const client = useQueryClient()
  const [callbacks, setCallbacks] = useState('')
  const [problems, setProblems] = useState<string[]>([])
  return (
    <div className='space-y-2'>
      <form
        autoComplete='off'
        className='space-y-1.5'
        onSubmit={(event) => {
          event.preventDefault()
          const result = submitBatchCallbacks(client, callbacks)
          setProblems(result.problems)
          setCallbacks(result.remainingText)
        }}
      >
        <Label htmlFor='codex-batch-callbacks'>
          粘贴回调地址（可批量回填，每行一条，顺序不限）
        </Label>
        <Textarea
          id='codex-batch-callbacks'
          rows={2}
          spellCheck={false}
          autoComplete='off'
          className='font-mono text-xs'
          placeholder='http://localhost:1455/auth/callback?code=...&state=...'
          value={callbacks}
          onChange={(event) => setCallbacks(event.target.value)}
        />
        <Button
          type='submit'
          disabled={!callbacks.trim()}
          onMouseDown={(event) => {
            if (event.currentTarget.form?.contains(document.activeElement))
              event.preventDefault()
          }}
        >
          完成授权
        </Button>
      </form>
      {problems.length ? (
        <ul role='alert' className='space-y-0.5 text-sm text-destructive'>
          {problems.map((problem) => (
            <li key={problem}>{problem}</li>
          ))}
        </ul>
      ) : null}
    </div>
  )
}

function FilePanel({
  proxyState,
  onAdded,
}: {
  proxyState: BatchProxyOptionsState
  onAdded: () => void
}) {
  const [spec, setSpec] = useState<BatchSpec>({})
  const client = useQueryClient()
  const [files, setFiles] = useState<CodexSource[]>([])
  const [text, setText] = useState('')
  const [inputKey, setInputKey] = useState(0)
  const [proxyChoices, setProxyChoices] = useState<
    Record<string, BatchProxyChoice>
  >({})
  const parse = useMutation({
    gcTime: 0,
    mutationFn: () =>
      previewCodexAccounts([
        ...files,
        ...(text.trim() ? [{ name: '粘贴内容', text }] : []),
      ]),
    onSuccess: () => setProxyChoices({}),
  })
  const reset = () => {
    setFiles([])
    setText('')
    setProxyChoices({})
    setInputKey((key) => key + 1)
    parse.reset()
  }
  const start = useMutation({
    gcTime: 0,
    mutationFn: (preview: CodexPreview) =>
      startFileBatch(client, preview, proxyChoices, spec),
    onSuccess: () => {
      reset()
      onAdded()
    },
  })
  const preview = parse.data
  const readyItems =
    preview?.items.filter((item) => item.status === 'ready') ?? []
  const ready = readyItems.length

  if (preview) {
    const applyAll = (choice: BatchProxyChoice) => {
      const next: Record<string, BatchProxyChoice> = {}
      for (const item of readyItems) {
        next[previewItemKey(item)] = choice
      }
      setProxyChoices(next)
    }
    return (
      <div className='space-y-3'>
        <p role='status' className='text-sm text-muted-foreground'>
          识别到 {preview.items.length} 个账号，{ready} 个可导入
        </p>
        <BatchSettings
          state={proxyState}
          spec={spec}
          change={setSpec}
          count={ready}
          disabled={start.isPending}
        />
        {ready > 0 ? (
          <BatchApplyAllProxyBar
            state={proxyState}
            count={ready}
            disabled={start.isPending}
            onApplyAll={applyAll}
          />
        ) : null}

        <div className='hidden max-h-96 overflow-auto rounded-md border md:block'>
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>账号</TableHead>
                <TableHead>来源</TableHead>
                <TableHead>代理</TableHead>
                <TableHead>预检</TableHead>
                <TableHead>说明</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {preview.items.map((item) => {
                const k = previewItemKey(item)
                const label = previewItemLabel(preview, item)
                return (
                  <TableRow key={k}>
                    <TableCell className='font-medium'>{label}</TableCell>
                    <TableCell className='text-muted-foreground'>
                      {preview.sources[item.source]?.name}
                    </TableCell>
                    <TableCell>
                      {item.status === 'ready' ? (
                        <BatchProxySelect
                          value={proxyChoices[k] ?? PROXY_RANDOM}
                          onChange={(next) =>
                            setProxyChoices((prev) => ({ ...prev, [k]: next }))
                          }
                          state={proxyState}
                          disabled={start.isPending}
                          ariaLabel={`${label} 的代理`}
                          className='w-56'
                        />
                      ) : (
                        <span className='text-xs text-muted-foreground'>—</span>
                      )}
                    </TableCell>
                    <TableCell>
                      <StatusMark tone={PREVIEW_TONE[item.status]} />
                    </TableCell>
                    <TableCell className='whitespace-normal text-muted-foreground'>
                      {item.message}
                    </TableCell>
                  </TableRow>
                )
              })}
            </TableBody>
          </Table>
        </div>

        <ul className='max-h-[28rem] divide-y overflow-y-auto rounded-md border md:hidden'>
          {preview.items.map((item) => {
            const k = previewItemKey(item)
            const label = previewItemLabel(preview, item)
            return (
              <li key={k} className='space-y-2 p-3'>
                <div className='flex items-start justify-between gap-2'>
                  <div className='min-w-0'>
                    <p className='truncate text-sm font-medium'>{label}</p>
                    <p className='truncate text-xs text-muted-foreground'>
                      {preview.sources[item.source]?.name}
                    </p>
                  </div>
                  <StatusMark tone={PREVIEW_TONE[item.status]} />
                </div>
                {item.status === 'ready' ? (
                  <BatchProxySelect
                    value={proxyChoices[k] ?? PROXY_RANDOM}
                    onChange={(next) =>
                      setProxyChoices((prev) => ({ ...prev, [k]: next }))
                    }
                    state={proxyState}
                    disabled={start.isPending}
                    ariaLabel={`${label} 的代理`}
                    className='w-full min-w-0'
                  />
                ) : null}
                {item.message ? (
                  <p className='text-xs text-muted-foreground'>
                    {item.message}
                  </p>
                ) : null}
              </li>
            )
          })}
        </ul>

        <ErrorText error={start.error} />
        <div className='flex flex-wrap gap-2'>
          <Button
            disabled={!ready || start.isPending}
            loading={start.isPending}
            onClick={() => start.mutate(preview)}
          >
            导入 {ready} 个账号
          </Button>
          <Button
            variant='outline'
            disabled={start.isPending}
            onClick={() => {
              start.reset()
              reset()
            }}
          >
            重新选择
          </Button>
        </div>
      </div>
    )
  }

  return (
    <form
      autoComplete='off'
      className='space-y-3'
      onSubmit={(event) => {
        event.preventDefault()
        parse.mutate()
      }}
    >
      <div className='space-y-1.5'>
        <Label htmlFor='codex-batch-files'>账号文件（可多选）</Label>
        <Input
          id='codex-batch-files'
          key={inputKey}
          type='file'
          multiple
          accept='.json,application/json'
          onChange={async (event) => {
            const picked = event.target.files
            if (picked) setFiles(await readFiles(picked))
          }}
        />
      </div>
      <div className='space-y-1.5'>
        <Label htmlFor='codex-batch-text'>
          或粘贴账号 JSON（支持单条、accounts 数组或每行一条 JSON）
        </Label>
        <Textarea
          id='codex-batch-text'
          rows={5}
          spellCheck={false}
          autoComplete='off'
          className='font-mono text-xs'
          placeholder='{"accounts": [...]} 或粘贴多个 auth.json'
          value={text}
          onChange={(event) => setText(event.target.value)}
        />
      </div>
      <ErrorText error={parse.error} />
      <Button
        type='submit'
        disabled={(!files.length && !text.trim()) || parse.isPending}
        loading={parse.isPending}
      >
        识别账号
      </Button>
    </form>
  )
}

export function ProxyCell({
  row,
  proxyState,
}: {
  row: BatchRow
  proxyState: BatchProxyOptionsState
}) {
  if (
    row.status === 'failed' &&
    !row.credentialed &&
    (row.vmId || row.recovery === 'unknown')
  )
    return (
      <BatchRepair
        key={row.key}
        row={row}
        reset={resetCodexProxy}
        forget={forgetUnknownCodexRow}
      />
    )
  if (row.status === 'failed' && !row.vmId) {
    return (
      <div className='space-y-1'>
        <BatchProxySelect
          value={
            row.proxyChanged
              ? row.proxyChoice
              : (row.proxyId ?? row.proxyChoice)
          }
          onChange={(next) => setRowProxyChoice(row.key, next)}
          state={proxyState}
          ariaLabel={`更改 ${row.label} 的代理`}
          className='w-full min-w-0 sm:w-52'
        />
        {!row.proxyChanged && row.proxyId ? (
          <p className='text-[11px] text-muted-foreground'>
            上次选中：{row.proxyLabel}
            {row.proxySource === 'random' ? '（随机）' : ''}
          </p>
        ) : null}
      </div>
    )
  }
  return (
    <div className='space-y-0.5'>
      <span className='text-xs text-muted-foreground'>
        {currentBatchProxy(row, proxyState.pool) || '—'}
        {row.proxyId && row.proxySource === 'random' ? ' · 随机' : ''}
      </span>
    </div>
  )
}

function Results({
  rows,
  proxyState,
  onAdd,
}: {
  rows: BatchRow[]
  proxyState: BatchProxyOptionsState
  onAdd: () => void
}) {
  const client = useQueryClient()
  const [confirming, setConfirming] = useState(false)
  const leftovers = leftoverRows(rows).length
  const cleanup = useMutation({
    mutationFn: () => removeLeftovers(client),
    onSettled: () => setConfirming(false),
  })
  const items = rows.map((row) => ({
    ...row,
    proxy: currentBatchProxy(row, proxyState.pool),
    url: row.status === 'waiting' ? row.link?.url : undefined,
    expiresAt: row.link?.expiresAt,
  }))
  return (
    <>
      <BatchResults
        rows={items}
        regenerate={() => regenerateCodexLinks(client)}
        complete='已上线'
        actions={(row, follow) => (
          <div className='space-y-2 text-sm'>
            {row.message ? (
              <p role={row.status === 'failed' ? 'alert' : undefined}>
                {row.message}
              </p>
            ) : null}
            {row.status === 'failed' ? (
              <ProxyCell row={row} proxyState={proxyState} />
            ) : null}
            <RowActions row={row} follow={follow} />
          </div>
        )}
        callbacks={
          rows.some((row) => row.status === 'waiting' && !!row.link) ? (
            <Callbacks />
          ) : null
        }
        tools={
          <>
            <Button size='sm' variant='outline' onClick={onAdd}>
              继续添加账号
            </Button>
            {leftovers ? (
              <Button
                size='sm'
                variant='outline'
                disabled={cleanup.isPending}
                onClick={() => setConfirming(true)}
              >
                清理空槽 {leftovers}
              </Button>
            ) : null}
            <Button
              size='sm'
              variant='outline'
              disabled={
                leftovers > 0 || rows.some((r) => r.status === 'running')
              }
              onClick={() => useCodexBatch.setState({ rows: [] })}
            >
              清空列表
            </Button>
          </>
        }
      />
      <ConfirmDialog
        open={confirming}
        onOpenChange={setConfirming}
        destructive
        title={`删除 ${leftovers} 个空槽`}
        desc='只删本批建出来、还没写入账号的槽；未完成的授权链接会失效。'
        confirmText='删除'
        isLoading={cleanup.isPending}
        handleConfirm={() => cleanup.mutate()}
      />
    </>
  )
}

function RowActions({ row, follow }: { row: BatchRow; follow: () => void }) {
  const client = useQueryClient()
  const fileRef = useRef<HTMLInputElement>(null)
  const swap = useMutation({
    gcTime: 0,
    mutationFn: async (files: FileList) => {
      const [source] = await readFiles(files)
      await retryRowWithFile(client, row, source)
    },
    onError: (error: Error) => toast.error(error.message),
  })
  if (row.recovery === 'blocked')
    return (
      <Button
        size='sm'
        variant='outline'
        onClick={() => void reconcileCodexBatch(row.key)}
      >
        重新核对
      </Button>
    )
  if (row.recovery) return null
  if (row.status === 'waiting')
    return (
      <div className='flex flex-wrap items-center gap-2'>
        {row.link ? (
          <span className='text-xs text-muted-foreground'>
            {new Date(row.link.expiresAt).toLocaleTimeString([], {
              hour: '2-digit',
              minute: '2-digit',
            })}{' '}
            前有效
          </span>
        ) : null}
        <Button
          size='sm'
          variant='outline'
          onClick={() => {
            if (row.method === 'oauth' && !row.credentialed) follow()
            void retryRow(client, row)
          }}
        >
          重新生成
        </Button>
      </div>
    )
  if (row.status !== 'failed') return null
  const swappable = row.method === 'file' && !row.credentialed
  return (
    <div className='flex flex-wrap gap-1'>
      <input
        ref={fileRef}
        type='file'
        accept='.json,application/json'
        className='hidden'
        aria-label={`${row.label} 的新账号文件`}
        onChange={(event) => {
          const { files } = event.target
          if (files?.length) swap.mutate(files)
        }}
      />
      {swappable ? (
        <Button
          size='sm'
          variant='outline'
          disabled={swap.isPending}
          onClick={() => fileRef.current?.click()}
        >
          换文件重试
        </Button>
      ) : null}
      {!swappable || row.auth ? (
        <Button
          size='sm'
          variant='outline'
          disabled={swap.isPending}
          onClick={() => {
            if (row.method === 'oauth' && !row.credentialed) follow()
            void retryRow(client, row)
          }}
        >
          {row.credentialed
            ? '重试开机'
            : row.method === 'oauth' && row.vmId
              ? '重新生成链接'
              : '重试'}
        </Button>
      ) : null}
    </div>
  )
}
