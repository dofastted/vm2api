import { lazy, Suspense, useId, useMemo, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type { PricingEntry } from '@/types/panel-pricing'
import { RefreshCw } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { fmtAgo, fmtNum } from '@/lib/format'
import { cn } from '@/lib/utils'
import { Badge, badgeVariants } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from '@/components/ui/dialog'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { EmptyState } from '@/components/empty-state'
import { QueryGate } from '@/components/query-gate'
import { CardMore } from '@/features/mobile/card-more'
import {
  fmtBaseRates,
  fmtImageRates,
  fmtPerM,
  modeKeys,
  openaiServiceModes,
  priceSourceLabel,
  priceSourceVariant,
  tiersSummary,
} from '@/features/models/price-display'
import {
  invalidatePricing,
  pricingQueryOptions,
} from '@/features/models/queries'
import { type ModelsDevSyncResult, modelsDevSyncOutcome } from './page-messages'

const PriceOverrideDialog = lazy(() =>
  import('./price-override-dialog').then((m) => ({
    default: m.PriceOverrideDialog,
  }))
)

const RepriceDialog = lazy(() =>
  import('@/features/models/reprice-dialog').then((m) => ({
    default: m.RepriceDialog,
  }))
)

function modelsDevCopy(status: {
  fetched_at: string | null
  status: 'ok' | 'error' | 'never'
  error: string | null
  models: number
}): { title: string; detail: string } {
  if (status.status === 'never') {
    return { title: '从未同步', detail: '尚未拉过 models.dev，计价走内置表。' }
  }
  const when = status.fetched_at
    ? fmtAgo(status.fetched_at) || status.fetched_at
    : '未知时间'
  if (status.status === 'ok') {
    return {
      title: `已同步 · ${when}`,
      detail: `${fmtNum(status.models)} 个模型`,
    }
  }
  return {
    title: `失败 · ${when}`,
    detail: status.error || '拉取失败，保留上一份快照。',
  }
}

export function DiffMark({ entry }: { entry: PricingEntry }) {
  const [open, setOpen] = useState(false)
  if (!entry.diff) return null
  return (
    <Dialog open={open} onOpenChange={setOpen}>
      <DialogTrigger asChild>
        <button
          type='button'
          aria-expanded={open}
          aria-label={`差异：查看 ${entry.id} 内置与 models.dev 价格差异`}
          className={cn(
            badgeVariants({ variant: 'outline' }),
            'relative cursor-pointer overflow-visible font-mono after:absolute after:-inset-1 pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2'
          )}
        >
          差异
        </button>
      </DialogTrigger>
      <DialogContent className='sm:max-w-sm'>
        <DialogHeader>
          <DialogTitle className='font-mono text-base'>{entry.id}</DialogTitle>
          <DialogDescription>内置价目与 models.dev 价格对比</DialogDescription>
        </DialogHeader>
        <div className='space-y-1.5 text-sm'>
          <p>内置 {fmtBaseRates(entry.builtin)}</p>
          <p>models.dev {fmtBaseRates(entry.models_dev)}</p>
        </div>
      </DialogContent>
    </Dialog>
  )
}

function RateCell({
  label,
  value,
}: {
  label: string
  value: number | null | undefined
}) {
  return (
    <TableCell
      data-label={label}
      className='text-end font-mono text-xs tabular-nums'
    >
      {fmtPerM(value)}
    </TableCell>
  )
}

function CatalogTable({
  title,
  rows,
  openai = false,
  google = false,
  onEdit,
}: {
  title: string
  rows: PricingEntry[]
  /** OpenAI terms: cached input, one cache-write rate, service tiers, image tokens. */
  openai?: boolean
  /** Google Gemini terms: input / output / cache read + long-context tiers. */
  google?: boolean
  onEdit: (entry: PricingEntry) => void
}) {
  const switchId = useId()
  const [inPolicyOnly, setInPolicyOnly] = useState(true)
  const visible = inPolicyOnly ? rows.filter((r) => r.in_policy) : rows
  return (
    <section className='space-y-3 rounded-2xl border border-border/70 bg-card p-4 shadow-sm'>
      <div className='flex flex-wrap items-center justify-between gap-3'>
        <div>
          <h3 className='text-lg font-semibold tracking-tight'>{title}</h3>
          <p className='text-xs text-muted-foreground'>
            {inPolicyOnly
              ? `策略内 ${visible.length} / 目录 ${rows.length}`
              : `全部 ${visible.length}`}
          </p>
        </div>
        <div className='flex items-center gap-2'>
          <Switch
            id={switchId}
            checked={inPolicyOnly}
            onCheckedChange={setInPolicyOnly}
          />
          <Label
            htmlFor={switchId}
            className='min-h-6 cursor-pointer text-sm font-normal pointer-coarse:min-h-11'
          >
            仅策略内
          </Label>
        </div>
      </div>
      {visible.length === 0 ? (
        <EmptyState reason='没有符合筛选的模型。' />
      ) : (
        <Table density='compact' className='m-cards'>
          <caption className='sr-only'>{title} 模型计价表</caption>
          <TableHeader>
            <TableRow>
              <TableHead scope='col'>id</TableHead>
              <TableHead scope='col'>名称</TableHead>
              {openai ? (
                <>
                  <TableHead scope='col' className='text-end'>
                    input
                  </TableHead>
                  <TableHead scope='col' className='text-end'>
                    cached input
                  </TableHead>
                  <TableHead scope='col' className='text-end'>
                    output
                  </TableHead>
                  <TableHead scope='col' className='text-end'>
                    cache write
                  </TableHead>
                  <TableHead scope='col'>长上下文</TableHead>
                  <TableHead scope='col'>服务档位</TableHead>
                  <TableHead scope='col'>图像 token</TableHead>
                </>
              ) : google ? (
                <>
                  <TableHead scope='col' className='text-end'>
                    input
                  </TableHead>
                  <TableHead scope='col' className='text-end'>
                    output
                  </TableHead>
                  <TableHead scope='col' className='text-end'>
                    cache read
                  </TableHead>
                  <TableHead scope='col'>长上下文</TableHead>
                </>
              ) : (
                <>
                  <TableHead scope='col' className='text-end'>
                    input
                  </TableHead>
                  <TableHead scope='col' className='text-end'>
                    output
                  </TableHead>
                  <TableHead scope='col' className='text-end'>
                    cache read
                  </TableHead>
                  <TableHead scope='col' className='text-end'>
                    5m write
                  </TableHead>
                  <TableHead scope='col' className='text-end'>
                    1h write
                  </TableHead>
                  <TableHead scope='col'>档位</TableHead>
                  <TableHead scope='col'>modes</TableHead>
                </>
              )}
              <TableHead scope='col'>来源</TableHead>
              <TableHead scope='col'>
                <span className='sr-only'>操作</span>
              </TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {visible.map((row) => {
              const price = row.effective
              return (
                <TableRow key={`${row.platform}/${row.id}`}>
                  <TableCell data-m='head' className='font-mono text-xs'>
                    {row.id}
                    {price?.image && (
                      <div className='mt-1 text-muted-foreground'>
                        每张 ${price.per_call?.image_output ?? '—'} · 每次 $
                        {price.per_call?.image_request ?? '—'} · 图片输出 $
                        {price.image.output}/百万
                      </div>
                    )}
                  </TableCell>
                  <TableCell
                    data-m='more'
                    data-label='名称'
                    data-full
                    className='max-w-[10rem] truncate'
                  >
                    {row.name || '—'}
                  </TableCell>
                  {openai ? (
                    <>
                      <RateCell label='input' value={price?.input} />
                      <RateCell
                        label='cached input'
                        value={price?.cache_read}
                      />
                      <RateCell label='output' value={price?.output} />
                      <RateCell label='cache write' value={price?.cache_5m} />
                      <TableCell
                        data-m='more'
                        data-label='长上下文'
                        data-full
                        className='text-xs'
                      >
                        {tiersSummary(price)}
                      </TableCell>
                      <TableCell
                        data-m='more'
                        data-label='服务档位'
                        className='font-mono text-xs'
                      >
                        {openaiServiceModes(price).join(' / ') || '—'}
                      </TableCell>
                      <TableCell
                        data-m='more'
                        data-label='图像 token'
                        data-full
                        className='font-mono text-xs tabular-nums'
                      >
                        {fmtImageRates(price)}
                      </TableCell>
                    </>
                  ) : google ? (
                    <>
                      <RateCell label='input' value={price?.input} />
                      <RateCell label='output' value={price?.output} />
                      <RateCell label='cache read' value={price?.cache_read} />
                      <TableCell
                        data-m='more'
                        data-label='长上下文'
                        data-full
                        className='text-xs'
                      >
                        {tiersSummary(price)}
                      </TableCell>
                    </>
                  ) : (
                    <>
                      <RateCell label='input' value={price?.input} />
                      <RateCell label='output' value={price?.output} />
                      <RateCell label='cache read' value={price?.cache_read} />
                      <RateCell label='5m write' value={price?.cache_5m} />
                      <RateCell label='1h write' value={price?.cache_1h} />
                      <TableCell
                        data-m='more'
                        data-label='档位'
                        data-full
                        className='text-xs'
                      >
                        {tiersSummary(price)}
                      </TableCell>
                      <TableCell data-m='more' data-label='modes' data-full>
                        <div className='flex flex-wrap gap-1'>
                          {modeKeys(price).map((mode) => (
                            <Badge
                              key={mode}
                              variant='outline'
                              className='font-mono'
                              title={
                                row.mode_sources[mode]
                                  ? `${mode} · ${priceSourceLabel(row.mode_sources[mode])}`
                                  : mode
                              }
                            >
                              {mode}
                            </Badge>
                          ))}
                          {modeKeys(price).length === 0 ? (
                            <span className='text-xs text-muted-foreground'>
                              —
                            </span>
                          ) : null}
                        </div>
                      </TableCell>
                    </>
                  )}
                  <TableCell data-m='end'>
                    <div className='flex flex-wrap items-center gap-1'>
                      <Badge variant={priceSourceVariant(row.source)}>
                        {priceSourceLabel(row.source)}
                      </Badge>
                      <DiffMark entry={row} />
                    </div>
                  </TableCell>
                  <TableCell data-m='more' data-full>
                    <Button
                      type='button'
                      size='sm'
                      variant='ghost'
                      aria-label={`覆盖 ${row.id} 价格`}
                      onClick={() => onEdit(row)}
                    >
                      <svg
                        viewBox='0 0 24 24'
                        fill='none'
                        stroke='currentColor'
                        strokeWidth='2'
                        strokeLinecap='round'
                        strokeLinejoin='round'
                        className='size-3.5'
                        aria-hidden='true'
                      >
                        <path d='M21.174 6.812a1 1 0 0 0-3.986-3.987L3.842 16.174a2 2 0 0 0-.5.83l-1.321 4.352a.5.5 0 0 0 .623.622l4.353-1.32a2 2 0 0 0 .83-.497z' />
                        <path d='m15 5 4 4' />
                      </svg>
                      覆盖
                    </Button>
                  </TableCell>
                  <CardMore label={row.id} />
                </TableRow>
              )
            })}
          </TableBody>
        </Table>
      )}
    </section>
  )
}

export function PricingTab() {
  const qc = useQueryClient()
  const q = useQuery(pricingQueryOptions())
  const [edit, setEdit] = useState<PricingEntry | null>(null)
  const [repriceOpen, setRepriceOpen] = useState(false)

  const sync = useMutation({
    mutationFn: () =>
      api<ModelsDevSyncResult>('/api/panel/pricing/sync', {
        method: 'POST',
        body: '{}',
      }),
    onSuccess: async (data) => {
      const out = modelsDevSyncOutcome(data)
      if (out.ok) toast.success(out.text)
      else toast.error(out.text)
      await invalidatePricing(qc)
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const grouped = useMemo(() => {
    const models = q.data?.models || []
    return {
      anthropic: models.filter((m) => m.platform === 'anthropic'),
      openai: models.filter((m) => m.platform === 'openai'),
      google: models.filter((m) => m.platform === 'google'),
    }
  }, [q.data?.models])

  const modelsDev = q.data?.models_dev
  const md = modelsDev ? modelsDevCopy(modelsDev) : null
  const unpriced = q.data?.unpriced || []

  return (
    <QueryGate loading={q.isLoading} error={q.error}>
      <div className='space-y-4'>
        <section className='grid gap-3 lg:grid-cols-[minmax(0,1fr)_auto]'>
          <div className='rounded-2xl border border-border/70 bg-card p-4 shadow-sm'>
            <div className='flex flex-wrap items-start justify-between gap-3'>
              <div className='space-y-1'>
                <h3 className='font-semibold'>models.dev</h3>
                <p className='text-sm text-muted-foreground'>
                  {md ? `${md.title} · ${md.detail}` : '—'}
                </p>
                {modelsDev?.status === 'error' && modelsDev.error ? (
                  <p className='text-xs text-[color:var(--status-warn)]'>
                    {modelsDev.error}
                  </p>
                ) : null}
              </div>
              <Button
                type='button'
                variant='outline'
                className='cursor-pointer'
                loading={sync.isPending}
                onClick={() => sync.mutate()}
              >
                <RefreshCw className='size-4' aria-hidden='true' />
                同步 models.dev
              </Button>
            </div>
          </div>
          <div className='flex items-center rounded-2xl border border-border/70 bg-card p-4 shadow-sm'>
            <Button
              variant='outline'
              className='cursor-pointer'
              onClick={() => setRepriceOpen(true)}
            >
              按当前价重算
            </Button>
          </div>
        </section>

        {unpriced.length ? (
          <section className='rounded-2xl border border-[color:var(--status-caution)]/40 bg-card p-4 shadow-sm'>
            <h3 className='font-semibold'>未定价模型</h3>
            <p className='mt-1 text-xs text-muted-foreground'>
              窗口估算遇到这些请求会标 unpriced，不出总量。
            </p>
            <ul className='mt-3 space-y-1.5 text-sm'>
              {unpriced.map((row) => (
                <li
                  key={row.model}
                  className='flex flex-wrap items-baseline justify-between gap-2 font-mono text-xs'
                >
                  <span>{row.model || '（空）'}</span>
                  <span className='text-muted-foreground'>
                    {fmtNum(row.requests)} 次
                    {row.last_seen
                      ? ` · ${fmtAgo(row.last_seen) || row.last_seen}`
                      : ''}
                  </span>
                </li>
              ))}
            </ul>
          </section>
        ) : null}

        <CatalogTable
          title='Anthropic'
          rows={grouped.anthropic}
          onEdit={setEdit}
        />
        <CatalogTable
          title='OpenAI'
          rows={grouped.openai}
          openai
          onEdit={setEdit}
        />
        <CatalogTable
          title='Google'
          rows={grouped.google}
          google
          onEdit={setEdit}
        />
      </div>

      {edit && (
        <Suspense fallback={<p role='status'>正在加载价格编辑器…</p>}>
          <PriceOverrideDialog
            entry={edit}
            open
            onOpenChange={(next) => {
              if (!next) setEdit(null)
            }}
          />
        </Suspense>
      )}
      {repriceOpen ? (
        <Suspense fallback={null}>
          <RepriceDialog open onOpenChange={setRepriceOpen} />
        </Suspense>
      ) : null}
    </QueryGate>
  )
}
