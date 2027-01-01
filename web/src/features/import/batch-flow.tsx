import { useEffect, useId, useRef, useState, type ReactNode } from 'react'
import {
  useMutation,
  useQuery,
  useQueryClient,
  type QueryClient,
} from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import {
  Check,
  ChevronLeft,
  ChevronRight,
  Copy,
  ExternalLink,
} from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { copyText } from '@/lib/clipboard'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Textarea } from '@/components/ui/textarea'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { useRefreshProxies } from '@/features/proxies/queries'
import { VM_LOCALES, VM_REGIONS } from '@/features/vm/create-options'
import { normalizeVmConfig } from '@/features/vm/machine-spec'
import { vmCreateOptionsQueryOptions } from '@/features/vm/queries'
import { needsLink, type Progress } from './batch-progress'
import { PROXY_RANDOM, type BatchProxyChoice } from './batch-proxy'
import {
  BatchApplyAllProxyBar,
  BatchProxyPoolBanner,
  BatchProxySelect,
  type BatchProxyOptionsState,
} from './batch-proxy-select'
import type { BatchSpec } from './batch-slot'

function specLabel(spec?: BatchSpec) {
  const label = (items: string[][], key?: string) =>
    items.find(([v]) => v === key)?.[1] || key || '默认'
  return `GPT 宿主机 · ${label(VM_REGIONS, spec?.region)} · ${label(VM_LOCALES, spec?.locale)}`
}

export function BatchSteps({ step }: { step: number }) {
  return (
    <ol
      aria-label='批量导入进度'
      className='grid grid-cols-4 gap-1 rounded-lg border bg-card p-1 text-xs sm:text-sm'
    >
      {['账号', '代理和规格', '登录', '上线验证'].map((label, i) => (
        <li
          key={label}
          aria-current={step === i + 1 ? 'step' : undefined}
          className='flex flex-col items-center justify-center gap-1 rounded-md px-1 py-2 text-muted-foreground aria-[current=step]:bg-accent aria-[current=step]:font-medium aria-[current=step]:text-accent-foreground sm:flex-row sm:gap-2'
        >
          <span className='inline-flex size-5 items-center justify-center rounded-full border bg-background text-foreground'>
            {step > i + 1 ? <Check className='size-3.5' aria-hidden /> : i + 1}
          </span>
          {label}
        </li>
      ))}
    </ol>
  )
}

function AddProxy({ disabled }: { disabled: boolean }) {
  const id = useId()
  const [text, setText] = useState('')
  const refresh = useRefreshProxies()
  const add = useMutation({
    gcTime: 0,
    mutationFn: async () => {
      const result = await api<{ added?: number; skipped?: number }>(
        '/api/panel/proxies/import',
        { method: 'POST', body: JSON.stringify({ text: text.trim() }) }
      )
      await refresh()
      if (!result.added)
        throw new Error('未添加代理，请检查格式或是否已在代理池中')
      setText('')
      toast.success(`已添加 ${result.added} 条代理，请确认可用名额`)
    },
  })
  return (
    <div className='space-y-2'>
      <Label htmlFor={id}>粘贴添加代理（SOCKS5 / HTTP）</Label>
      <Textarea
        id={id}
        value={text}
        onChange={(e) => setText(e.target.value)}
        rows={2}
        spellCheck={false}
        autoComplete='off'
        placeholder='每行一条代理地址'
        disabled={disabled || add.isPending}
      />
      <Button
        type='button'
        variant='outline'
        disabled={disabled || !text.trim() || add.isPending}
        onClick={() => add.mutate()}
      >
        添加到代理池
      </Button>
      {add.error ? <p role='alert'>{add.error.message}</p> : null}
    </div>
  )
}

export function BatchSettings({
  state,
  spec,
  change,
  disabled,
  count,
  children,
}: {
  state: BatchProxyOptionsState
  spec: BatchSpec
  change: (s: BatchSpec) => void
  disabled: boolean
  count: number
  children?: ReactNode
}) {
  const options = useQuery(vmCreateOptionsQueryOptions())
  const defaults = normalizeVmConfig(options.data?.vm)
  const [editing, setEditing] = useState(false)
  const missing =
    !state.isLoading && !state.isError && state.randomSeats < count
  return (
    <section className='space-y-3 rounded-lg border bg-card/50 p-3 sm:p-4'>
      <div className='flex flex-wrap items-center justify-between gap-1'>
        <h3 className='text-sm font-semibold'>代理和规格</h3>
        <Button
          type='button'
          size='sm'
          variant='outline'
          aria-expanded={editing}
          onClick={() => setEditing(!editing)}
        >
          {editing ? '收起设置' : '调整代理和规格'}
        </Button>
      </div>
      <p className='text-sm'>
        {specLabel({
          locale: spec.locale || defaults.default_locale,
          region: spec.region || defaults.default_region,
        })}{' '}
        · {count} 个账号
      </p>
      <BatchProxyPoolBanner state={state} />
      {missing || editing ? <AddProxy disabled={disabled} /> : null}
      {editing ? (
        <div className='space-y-3'>
          <div className='flex flex-wrap gap-3'>
            {(['region', 'locale'] as const).map((k) => (
              <label key={k} className='flex items-center gap-2 text-sm'>
                {k === 'region' ? '区域' : '语言'}
                <select
                  className='min-h-10 rounded-md border bg-background px-2'
                  value={spec[k] ?? ''}
                  disabled={disabled}
                  onChange={(e) => change({ ...spec, [k]: e.target.value })}
                >
                  <option value=''>使用默认</option>
                  {(k === 'region' ? VM_REGIONS : VM_LOCALES).map(([v, l]) => (
                    <option key={v} value={v}>
                      {l}
                    </option>
                  ))}
                </select>
              </label>
            ))}
          </div>
          <p className='text-xs text-muted-foreground'>
            只应用于这批新槽，不修改全局设置。
          </p>
          {children}
        </div>
      ) : null}
    </section>
  )
}

export function BatchSetup({
  kind,
  max,
  proxyState,
  onStart,
  children,
}: {
  kind: 'codex' | 'siwc'
  max: number
  proxyState: BatchProxyOptionsState
  onStart: (choices: string[], spec: BatchSpec) => Promise<void>
  children?: ReactNode
}) {
  const [count, setCount] = useState('3')
  const [overrides, setOverrides] = useState<Record<number, BatchProxyChoice>>(
    {}
  )
  const [spec, setSpec] = useState<BatchSpec>({})
  const n = Number(count)
  const valid = Number.isInteger(n) && n > 0 && n <= max
  const choices = Array.from(
    { length: valid ? n : 0 },
    (_, i) => overrides[i] ?? PROXY_RANDOM
  )
  const start = useMutation({ mutationFn: () => onStart(choices, spec) })
  const id = `${kind}-batch-count`
  return (
    <form
      autoComplete='off'
      className='space-y-3'
      onSubmit={(event) => {
        event.preventDefault()
        if (valid && !start.isPending) start.mutate()
      }}
    >
      <div className='flex flex-wrap items-center gap-3'>
        <Label htmlFor={id}>
          {kind === 'siwc' ? '新建槽位数' : '账号数'}（最多 {max}）
        </Label>
        <Input
          id={id}
          type='number'
          min={1}
          max={max}
          value={count}
          onChange={(e) => setCount(e.target.value)}
          className='w-24'
        />
        {children}
      </div>
      <BatchSettings
        state={proxyState}
        spec={spec}
        change={setSpec}
        count={choices.length}
        disabled={start.isPending}
      >
        <BatchApplyAllProxyBar
          state={proxyState}
          count={choices.length}
          disabled={start.isPending}
          onApplyAll={(choice) =>
            setOverrides(Object.fromEntries(choices.map((_, i) => [i, choice])))
          }
        />
        <ul className='max-h-64 divide-y overflow-auto'>
          {choices.map((value, i) => (
            <li
              key={i}
              className='flex flex-wrap items-center justify-between gap-2 py-2 text-sm'
            >
              账号 {i + 1}
              <BatchProxySelect
                state={proxyState}
                value={value}
                disabled={start.isPending}
                ariaLabel={`账号 ${i + 1} 的代理`}
                onChange={(next) =>
                  setOverrides((prev) => ({ ...prev, [i]: next }))
                }
              />
            </li>
          ))}
        </ul>
      </BatchSettings>
      <div className='flex flex-wrap items-center gap-2'>
        <Button
          className='max-sm:min-h-11 max-sm:w-full'
          type='submit'
          disabled={
            !valid ||
            start.isPending ||
            proxyState.isLoading ||
            proxyState.isError
          }
          loading={start.isPending}
        >
          {kind === 'siwc' ? '建槽并生成链接' : '生成授权链接'}
        </Button>
        <span className='text-xs text-muted-foreground'>
          将新建 {choices.length} 个槽位并绑定代理。
        </span>
      </div>
      {start.error ? <p role='alert'>{start.error.message}</p> : null}
    </form>
  )
}

export function BatchRepair({
  row,
  reset,
  forget,
  disabled,
}: {
  row: Progress & { key: string; vmId?: string; label: string }
  reset: (client: QueryClient, key: string) => Promise<void>
  forget: (key: string) => void
  disabled?: boolean
}) {
  const client = useQueryClient()
  const [confirming, setConfirming] = useState(false)
  if (row.recovery === 'unknown' && !row.vmId)
    return (
      <div className='flex flex-wrap items-center gap-2'>
        <Link to='/vm' className='underline'>
          去虚拟机列表核对
        </Link>
        <Button
          type='button'
          size='sm'
          variant='outline'
          onClick={() => forget(row.key)}
        >
          从列表移除
        </Button>
        <span className='text-xs text-muted-foreground'>
          仅移除此行记录，不删除槽位。
        </span>
      </div>
    )
  if (!row.vmId) return null
  return (
    <>
      <Button
        type='button'
        size='sm'
        variant='outline'
        disabled={disabled}
        onClick={() => setConfirming(true)}
      >
        换代理重试
      </Button>
      <ConfirmDialog
        open={confirming}
        onOpenChange={setConfirming}
        destructive
        title={`更换 ${row.label} 的代理`}
        desc={`仅在确认 ${row.vmId} 没有凭据后删除这个空槽，再为这一行选择代理并重试。其他账号和链接不受影响。`}
        confirmText='仅清理这一行'
        handleConfirm={() => {
          setConfirming(false)
          void reset(client, row.key)
        }}
      />
    </>
  )
}

const labels = {
  all: '全部',
  waiting: '待登录',
  failed: '失败',
  running: '进行中',
  done: '完成',
  skipped: '跳过',
}
type Filter = keyof typeof labels
export type FlowRow = {
  key: string
  label: string
  status: Exclude<Filter, 'all'>
  vmId?: string
  spec?: BatchSpec
  message?: string
  url?: string
  expiresAt?: number
  proxy: string
}
const PAGE = 8
export function BatchResults<T extends FlowRow>({
  rows,
  actions,
  callbacks,
  tools,
  complete,
  showTerms = false,
  regenerate,
}: {
  rows: T[]
  actions: (row: T, follow: () => void) => ReactNode
  callbacks: ReactNode
  tools: ReactNode
  complete: string
  showTerms?: boolean
  regenerate: () => Promise<void>
}) {
  const [filter, setFilter] = useState<Filter>('all')
  const [page, setPage] = useState(0)
  const [selected, select] = useState<Pick<FlowRow, 'key' | 'status'>>()
  const panel = useRef<HTMLDivElement>(null)
  const visible = rows.filter((r) => filter === 'all' || r.status === filter)
  const pending = rows.filter((r) => r.status === 'waiting')
  const now = useNow(1000)
  const usable = (r: T) => !!r.url && (!r.expiresAt || r.expiresAt > now)
  const missing = pending.filter(
    (row) => row.vmId && needsLink(row.status, row.url, row.expiresAt, now)
  ).length
  const bulk = useMutation({
    mutationFn: regenerate,
    onError: (error: Error) => toast.error(error.message),
  })
  const urls = pending.flatMap((r) => (usable(r) ? [r.url!] : []))
  const current =
    visible.find(
      (r) => r.key === selected?.key && r.status === selected.status
    ) ??
    visible.find(usable) ??
    visible.find((r) => r.status === 'waiting') ??
    visible.find((r) => r.status === 'failed') ??
    visible[0]
  const follow = () => {
    if (current) {
      setFilter('all')
      select({ key: current.key, status: 'waiting' })
    }
  }
  const last = Math.max(0, Math.ceil(visible.length / PAGE) - 1)
  const offset = Math.min(page, last) * PAGE
  const done = rows.filter((r) => r.status === 'done').length
  const scroll = () => panel.current?.scrollIntoView({ block: 'start' })
  useEffect(() => {
    scroll()
  }, [])
  return (
    <div
      ref={panel}
      className={
        showTerms ? 'scroll-mt-32 space-y-3' : 'scroll-mt-16 space-y-3'
      }
    >
      <BatchSteps
        step={
          pending.length ||
          rows.some((r) => r.status === 'running' || r.status === 'failed')
            ? 3
            : 4
        }
      />
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <p role='status' className='text-sm font-medium tabular-nums'>
          {complete} {done} / {rows.length}
        </p>
        <div className='flex flex-wrap gap-1'>
          {(Object.keys(labels) as Filter[]).map((k) => {
            const count =
              k === 'all'
                ? rows.length
                : rows.filter((r) => r.status === k).length
            return !count &&
              k !== 'failed' &&
              k !== 'waiting' &&
              filter !== k ? null : (
              <Button
                type='button'
                size='sm'
                key={k}
                variant={filter === k ? 'secondary' : 'ghost'}
                aria-pressed={filter === k}
                className='px-2'
                onClick={() => {
                  select(undefined)
                  setPage(0)
                  setFilter(k)
                }}
              >
                {labels[k]} {count}
              </Button>
            )
          })}
        </div>
      </div>
      {current ? (
        <section
          data-batch-current={current.key}
          aria-label='当前账号'
          className='space-y-2 rounded-lg border border-primary/50 bg-primary/5 p-3 wrap-anywhere'
        >
          <div className='flex flex-wrap items-center justify-between gap-2'>
            <h3 className='text-sm font-semibold' aria-live='polite'>
              {current.label} · {labels[current.status]}
            </h3>
            {current.vmId ? (
              <Link to='/vm' className='text-xs underline'>
                {current.vmId}
              </Link>
            ) : null}
          </div>
          <p className='text-sm'>{current.proxy}</p>
          <p className='text-xs text-muted-foreground'>
            {specLabel(current.spec)}
          </p>
          {usable(current) ? (
            <div className='flex flex-wrap gap-2'>
              <Button asChild className='max-sm:min-h-11'>
                <a href={current.url} target='_blank' rel='noreferrer'>
                  <ExternalLink aria-hidden />
                  打开登录页
                </a>
              </Button>
              <Button
                type='button'
                variant='outline'
                className='max-sm:min-h-11'
                onClick={async () => {
                  if (await copyText(current.url!)) toast.success('已复制链接')
                  else toast.error('复制失败')
                }}
              >
                <Copy aria-hidden />
                复制链接
              </Button>
            </div>
          ) : null}
          {usable(current) ? (
            <p className='text-xs text-muted-foreground'>
              请在使用上述代理的浏览器中登录，完成后粘贴地址栏里的完整回调地址。
            </p>
          ) : null}
          {current.url && !usable(current) ? (
            <p className='text-sm'>链接已过期，请重新生成。</p>
          ) : null}
          {actions(current, follow)}
        </section>
      ) : (
        <p role='status' className='text-sm'>
          没有符合筛选条件的账号。
        </p>
      )}
      <div className='flex flex-wrap gap-2'>
        {missing || bulk.isPending ? (
          <Button
            type='button'
            size='sm'
            variant='outline'
            disabled={
              bulk.isPending || rows.some((row) => row.status === 'running')
            }
            onClick={() => {
              setFilter('all')
              select(undefined)
              bulk.mutate()
            }}
          >
            {bulk.isPending
              ? '正在重新生成…'
              : `重新生成全部 ${missing} 条链接`}
          </Button>
        ) : null}
        {urls.length > 1 ? (
          <Button
            type='button'
            size='sm'
            variant='outline'
            onClick={async () => {
              if (await copyText(urls.join('\n')))
                toast.success(`已复制 ${urls.length} 条链接`)
              else toast.error('复制失败')
            }}
          >
            复制全部 {urls.length} 条链接
          </Button>
        ) : null}
      </div>
      {callbacks}
      <div className='space-y-2 rounded-lg border p-3'>
        <div className='flex flex-wrap items-center justify-between gap-2 text-sm'>
          <h3 className='font-medium'>账号列表 · {visible.length}</h3>
          {last ? (
            <div className='flex items-center gap-2 tabular-nums'>
              <Button
                size='icon'
                variant='outline'
                aria-label='上一页'
                disabled={!offset}
                onClick={() => setPage(offset / PAGE - 1)}
              >
                <ChevronLeft />
              </Button>
              {offset / PAGE + 1} / {last + 1}
              <Button
                size='icon'
                variant='outline'
                aria-label='下一页'
                disabled={offset / PAGE >= last}
                onClick={() => setPage(offset / PAGE + 1)}
              >
                <ChevronRight />
              </Button>
            </div>
          ) : null}
        </div>
        <ul className='divide-y'>
          {visible.slice(offset, offset + PAGE).map((r) => (
            <li key={r.key}>
              <button
                type='button'
                className='grid w-full grid-cols-[minmax(0,1fr)_auto] items-center gap-1 rounded-md p-2 text-start text-sm wrap-anywhere hover:bg-accent aria-current:bg-accent sm:grid-cols-[1fr_1.5fr_auto]'
                aria-current={r === current ? 'true' : undefined}
                onClick={() => {
                  select({ key: r.key, status: r.status })
                  scroll()
                }}
              >
                <span className='font-medium'>
                  {r.label}
                  {r.vmId ? ` · ${r.vmId}` : ''}
                </span>
                <span className='row-start-2 text-xs text-muted-foreground sm:row-start-auto'>
                  {r.proxy} · {specLabel(r.spec)}
                </span>
                <span
                  className={r.status === 'failed' ? 'text-destructive' : ''}
                >
                  {labels[r.status]}
                </span>
              </button>
            </li>
          ))}
        </ul>
      </div>
      <div className='flex flex-wrap gap-2'>{tools}</div>
    </div>
  )
}
