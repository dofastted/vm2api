import { useMemo, useRef, useState, type ReactNode } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { Link, useBlocker } from '@tanstack/react-router'
import type { StatusTone } from '@/types/status'
import { Copy, ExternalLink } from 'lucide-react'
import { toast } from 'sonner'
import { copyText } from '@/lib/clipboard'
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
  currentBatchProxy,
  PROXY_RANDOM,
  type BatchProxyChoice,
} from './batch-proxy'
import {
  BatchApplyAllProxyBar,
  BatchProxyPoolBanner,
  BatchProxySelect,
  useBatchProxyOptions,
  type BatchProxyOptionsState,
} from './batch-proxy-select'
import {
  CODEX_BATCH_MAX,
  leftoverRows,
  previewCodexAccounts,
  previewItemKey,
  previewItemLabel,
  removeLeftovers,
  retryRow,
  retryRowWithFile,
  setRowProxyChoice,
  startFileBatch,
  startOauthBatch,
  submitCallbacks,
  useCodexBatch,
  type BatchRow,
  type CodexPreview,
  type CodexSource,
} from './codex-batch-store'

const METHODS = [
  { value: 'oauth', label: 'OAuth 授权', Panel: OauthPanel },
  { value: 'file', label: '账号文件 / 粘贴 JSON', Panel: FilePanel },
] as const

const tone = (cls: StatusTone['cls'], text: string): StatusTone => ({
  key: cls,
  cls,
  text,
})

const ROW_TONE = {
  running: tone('caution', '进行中'),
  waiting: tone('none', '待登录'),
  done: tone('ok', '成功'),
  skipped: tone('off', '跳过'),
  failed: tone('bad', '失败'),
}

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

async function copyLinks(urls: string[]) {
  if (await copyText(urls.join('\n'))) {
    toast.success(urls.length > 1 ? `已复制 ${urls.length} 条链接` : '已复制')
  } else {
    toast.error('复制失败')
  }
}

function Step({
  n,
  title,
  children,
}: {
  n: number
  title: string
  children: ReactNode
}) {
  return (
    <section
      aria-label={`步骤 ${n}：${title}`}
      className='space-y-3 rounded-lg border border-border/80 bg-card/50 p-3 sm:p-4'
    >
      <div className='flex items-center gap-2'>
        <span className='inline-flex size-5 shrink-0 items-center justify-center rounded-full bg-primary/12 text-xs font-semibold text-primary tabular-nums max-md:text-foreground'>
          {n}
        </span>
        <h3 className='text-sm font-semibold'>{title}</h3>
      </div>
      {children}
    </section>
  )
}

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
  const { Panel } = METHODS.find((m) => m.value === method) ?? METHODS[0]
  const rows = useCodexBatch((state) => state.rows)
  useBlocker({
    enableBeforeUnload: () => rows.some((row) => row.status === 'waiting'),
    shouldBlockFn: () => false,
  })
  return (
    <div className='space-y-4'>
      <Step n={1} title='上号方式与代理池'>
        <Segmented
          label='上号方式'
          value={method}
          onChange={setMethod}
          options={METHODS.map(({ value, label }) => ({ value, label }))}
        />
        <BatchProxyPoolBanner state={proxyState} />
      </Step>
      <Step n={2} title='添加账号与逐个选代理'>
        <Panel proxyState={proxyState} />
      </Step>
      {rows.length ? <Results rows={rows} proxyState={proxyState} /> : null}
    </div>
  )
}

function OauthPanel({ proxyState }: { proxyState: BatchProxyOptionsState }) {
  const client = useQueryClient()
  const [count, setCount] = useState('3')
  const [overrides, setOverrides] = useState<Record<number, BatchProxyChoice>>(
    {}
  )
  const [callbacks, setCallbacks] = useState('')
  const [problems, setProblems] = useState<string[]>([])
  const links = useCodexBatch((state) => state.rows).flatMap((row) =>
    row.status === 'waiting' && row.link?.url ? [row.link.url] : []
  )
  const n = Number(count)
  const valid = Number.isInteger(n) && n >= 1 && n <= CODEX_BATCH_MAX
  const choices = useMemo(
    () =>
      valid
        ? Array.from({ length: n }, (_, i) => overrides[i] ?? PROXY_RANDOM)
        : [],
    [valid, n, overrides]
  )
  const start = useMutation({
    mutationFn: () => startOauthBatch(client, choices),
  })
  const applyAll = (choice: BatchProxyChoice) => {
    const next: Record<number, BatchProxyChoice> = {}
    for (let i = 0; i < choices.length; i += 1) next[i] = choice
    setOverrides(next)
  }
  return (
    <div className='space-y-4'>
      <p className='text-xs text-muted-foreground'>
        打开授权链接前，请将浏览器切到该行显示的出口。浏览器不会自动使用槽位代理。
      </p>
      <form
        autoComplete='off'
        className='space-y-3'
        onSubmit={(event) => {
          event.preventDefault()
          if (valid) start.mutate()
        }}
      >
        <div className='space-y-1.5'>
          <Label htmlFor='codex-batch-count'>
            账号数（最多 {CODEX_BATCH_MAX}）
          </Label>
          <div className='flex flex-wrap items-center gap-2'>
            <Input
              id='codex-batch-count'
              type='number'
              min={1}
              max={CODEX_BATCH_MAX}
              className='w-28'
              value={count}
              onChange={(event) => setCount(event.target.value)}
            />
            <Button
              type='submit'
              disabled={!valid || start.isPending}
              loading={start.isPending}
            >
              生成授权链接
            </Button>
            {links.length ? (
              <Button
                type='button'
                variant='outline'
                onClick={() => void copyLinks(links)}
              >
                <Copy className='size-3.5' aria-hidden='true' />
                复制全部 {links.length} 条
              </Button>
            ) : null}
          </div>
        </div>

        {choices.length ? (
          <div className='space-y-2'>
            <BatchApplyAllProxyBar
              state={proxyState}
              count={choices.length}
              disabled={start.isPending}
              onApplyAll={applyAll}
            />
            <ul className='max-h-72 divide-y overflow-y-auto rounded-md border'>
              {choices.map((choice, idx) => (
                <li
                  key={idx}
                  className='flex flex-col gap-2 px-3 py-2 sm:flex-row sm:items-center sm:justify-between'
                >
                  <span className='text-sm font-medium tabular-nums'>
                    账号 {idx + 1}
                  </span>
                  <BatchProxySelect
                    value={choice}
                    onChange={(next) =>
                      setOverrides((prev) => ({ ...prev, [idx]: next }))
                    }
                    state={proxyState}
                    disabled={start.isPending}
                    ariaLabel={`账号 ${idx + 1} 的代理`}
                    className='w-full min-w-0 sm:w-64'
                  />
                </li>
              ))}
            </ul>
          </div>
        ) : null}
      </form>
      <ErrorText error={start.error} />
      <form
        autoComplete='off'
        className='space-y-1.5'
        onSubmit={(event) => {
          event.preventDefault()
          setProblems(submitCallbacks(client, callbacks))
          setCallbacks('')
        }}
      >
        <Label htmlFor='codex-batch-callbacks'>
          回调地址（一行一条，顺序不限）
        </Label>
        <Textarea
          id='codex-batch-callbacks'
          rows={5}
          spellCheck={false}
          autoComplete='off'
          className='font-mono text-xs'
          placeholder='http://localhost:1455/auth/callback?code=...&state=...'
          value={callbacks}
          onChange={(event) => setCallbacks(event.target.value)}
        />
        <Button type='submit' disabled={!callbacks.trim()}>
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

function FilePanel({ proxyState }: { proxyState: BatchProxyOptionsState }) {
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
      startFileBatch(client, preview, proxyChoices),
    onSuccess: reset,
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
      {row.status === 'failed' && row.vmId && !row.credentialed ? (
        <p className='text-[11px] whitespace-normal text-amber-700 dark:text-amber-300'>
          如需换代理，请先清理空槽再重试
        </p>
      ) : null}
    </div>
  )
}

function Results({
  rows,
  proxyState,
}: {
  rows: BatchRow[]
  proxyState: BatchProxyOptionsState
}) {
  const client = useQueryClient()
  const [confirming, setConfirming] = useState(false)
  const count = (status: BatchRow['status']) =>
    rows.filter((row) => row.status === status).length
  const leftovers = leftoverRows(rows).length
  const cleanup = useMutation({
    mutationFn: () => removeLeftovers(client),
    onSettled: () => setConfirming(false),
  })
  const summary = [
    `成功 ${count('done')} / ${rows.length}`,
    ...(['failed', 'skipped', 'waiting', 'running'] as const).flatMap(
      (status) =>
        count(status) ? [`${ROW_TONE[status].text} ${count(status)}`] : []
    ),
  ].join(' · ')
  return (
    <Step n={3} title='结果'>
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <p role='status' className='text-sm text-muted-foreground tabular-nums'>
          {summary}
        </p>
        <div className='flex flex-wrap gap-2'>
          {leftovers ? (
            <Button
              size='sm'
              variant='outline'
              onClick={() => setConfirming(true)}
            >
              清理空槽 {leftovers}
            </Button>
          ) : null}
          <Button
            size='sm'
            variant='outline'
            disabled={leftovers > 0 || count('running') > 0}
            onClick={() => useCodexBatch.setState({ rows: [] })}
          >
            清空列表
          </Button>
        </div>
      </div>

      <div className='hidden max-h-[32rem] overflow-auto rounded-md border md:block'>
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>账号</TableHead>
              <TableHead>代理</TableHead>
              <TableHead>槽位</TableHead>
              <TableHead>状态</TableHead>
              <TableHead>说明</TableHead>
              <TableHead className='text-end'>操作</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {rows.map((row) => (
              <TableRow key={row.key}>
                <TableCell className='font-medium'>{row.label}</TableCell>
                <TableCell>
                  <ProxyCell row={row} proxyState={proxyState} />
                </TableCell>
                <TableCell className='text-muted-foreground'>
                  {row.vmId ? <Link to='/vm'>{row.vmId}</Link> : '—'}
                </TableCell>
                <TableCell>
                  <StatusMark tone={ROW_TONE[row.status]} />
                </TableCell>
                <TableCell className='whitespace-normal text-muted-foreground'>
                  {row.status === 'waiting' && row.link
                    ? `${new Date(row.link.expiresAt).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })} 前有效`
                    : row.message}
                </TableCell>
                <TableCell>
                  <RowActions row={row} />
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </div>

      <ul className='max-h-[36rem] divide-y overflow-y-auto rounded-md border md:hidden'>
        {rows.map((row) => (
          <li key={row.key} className='space-y-2 p-3'>
            <div className='flex items-start justify-between gap-2'>
              <div className='min-w-0'>
                <p className='truncate text-sm font-medium'>{row.label}</p>
                {row.vmId ? (
                  <Link
                    to='/vm'
                    className='text-xs text-muted-foreground underline'
                  >
                    槽位：{row.vmId}
                  </Link>
                ) : null}
              </div>
              <StatusMark tone={ROW_TONE[row.status]} />
            </div>
            <ProxyCell row={row} proxyState={proxyState} />
            <p className='text-xs break-words text-muted-foreground'>
              {row.status === 'waiting' && row.link
                ? `${new Date(row.link.expiresAt).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })} 前有效`
                : row.message}
            </p>
            <RowActions row={row} alignStart />
          </li>
        ))}
      </ul>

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
    </Step>
  )
}

function RowActions({
  row,
  alignStart = false,
}: {
  row: BatchRow
  alignStart?: boolean
}) {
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
  const align = alignStart ? 'justify-start' : 'justify-end'
  if (row.status === 'waiting' && row.link) {
    const { url } = row.link
    return (
      <div className={`flex flex-wrap gap-1 ${align}`}>
        {url ? (
          <>
            <Button
              size='sm'
              variant='ghost'
              aria-label={`复制 ${row.label} 的链接`}
              onClick={() => void copyLinks([url])}
            >
              <Copy className='size-3.5' aria-hidden='true' />
              复制
            </Button>
            <Button size='sm' variant='ghost' asChild>
              <a href={url} target='_blank' rel='noreferrer'>
                <ExternalLink className='size-3.5' aria-hidden='true' />
                打开
              </a>
            </Button>
          </>
        ) : (
          <span className='text-xs'>可直接粘贴回调</span>
        )}
        <Button
          size='sm'
          variant='ghost'
          onClick={() => void retryRow(client, row)}
        >
          重新生成
        </Button>
      </div>
    )
  }
  if (row.status !== 'failed') return null
  const swappable = row.method === 'file' && !row.credentialed
  return (
    <div className={`flex flex-wrap gap-1 ${align}`}>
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
          onClick={() => void retryRow(client, row)}
        >
          {row.method === 'oauth' && !row.credentialed && row.vmId
            ? '重新生成链接'
            : '重试'}
        </Button>
      ) : null}
    </div>
  )
}
