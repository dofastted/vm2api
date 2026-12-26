import { useMemo, useRef, useState } from 'react'
import { Link } from '@tanstack/react-router'
import { BadgeDollarSign, ExternalLink, SlidersHorizontal } from 'lucide-react'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { CopyChip } from '@/components/copy-chip'
import { EmptyState } from '@/components/empty-state'
import { ModelVendorIcon } from '@/components/model-vendor-icon'
import { QueryGate } from '@/components/query-gate'
import {
  Fact,
  Metric,
  Panel,
  PriceFactsPanel,
  PriceSummary,
} from './model-parts'
import {
  type ApiChannelView,
  type FlattenedApiModel,
  apiModelStatus,
  flattenApiModels,
  protocolLabel,
} from './policy'

function pricingPlatform(
  platform: string | undefined,
  protocol: string
): 'anthropic' | 'openai' | 'google' {
  const p = String(platform || protocol || '').toLowerCase()
  if (p === 'anthropic' || p === 'claude') return 'anthropic'
  if (p === 'google' || p === 'gemini') return 'google'
  return 'openai'
}

export function ApiChannelsTab({
  items,
  isLoading,
  error,
  onRetry,
  qtext,
  onQtextChange,
  onlyLive,
  onOnlyLiveChange,
}: {
  items: ApiChannelView[] | undefined
  isLoading: boolean
  error: Error | null
  onRetry: () => void
  qtext: string
  onQtextChange: (next: string) => void
  onlyLive: boolean
  onOnlyLiveChange: (next: boolean) => void
}) {
  const [protocolFilter, setProtocolFilter] = useState('all')
  const [openKey, setOpenKey] = useState<string | null>(null)

  const rows = useMemo(() => flattenApiModels(items), [items])
  const protocols = useMemo(() => {
    const set = new Set<string>()
    for (const r of rows) set.add(r.protocol || 'custom')
    return ['all', ...[...set].sort()]
  }, [rows])

  const visible = useMemo(() => {
    const needle = qtext.trim().toLowerCase()
    return rows.filter((r) => {
      const status = apiModelStatus(r)
      if (onlyLive && !status.live) return false
      if (protocolFilter !== 'all' && r.protocol !== protocolFilter) {
        return false
      }
      if (!needle) return true
      const hay = [
        r.publicId,
        r.name,
        r.alias,
        r.channelName,
        r.protocol,
        r.prefix,
      ]
        .join(' ')
        .toLowerCase()
      return hay.includes(needle)
    })
  }, [rows, qtext, onlyLive, protocolFilter])

  return (
    <QueryGate
      loading={isLoading}
      error={error}
      onRetry={onRetry}
      skeleton={
        <div className='grid gap-3 md:grid-cols-2 xl:grid-cols-3'>
          {Array.from({ length: 6 }).map((_, i) => (
            <div
              key={i}
              className='h-44 rounded-xl bg-muted motion-safe:animate-pulse'
            />
          ))}
        </div>
      }
    >
      <div className='space-y-4'>
        <section className='rounded-2xl border border-border/70 bg-card p-3 shadow-sm'>
          <div className='grid gap-2 lg:grid-cols-[18rem_minmax(0,1fr)_auto] lg:items-center'>
            <search>
              <Input
                className='w-full'
                type='search'
                placeholder='搜索模型 / 别名 / 渠道…'
                aria-label='搜索 API 渠道模型'
                value={qtext}
                onChange={(e) => onQtextChange(e.target.value)}
              />
            </search>
            <div className='flex flex-wrap gap-1.5'>
              <div
                role='group'
                aria-label='按协议筛选'
                className='flex flex-wrap gap-1.5'
              >
                {protocols.map((p) => (
                  <Button
                    key={p}
                    size='sm'
                    className='cursor-pointer'
                    variant={protocolFilter === p ? 'default' : 'outline'}
                    aria-pressed={protocolFilter === p}
                    onClick={() => setProtocolFilter(p)}
                  >
                    {p === 'all' ? '全部' : protocolLabel(p)}
                  </Button>
                ))}
              </div>
              <Button
                size='sm'
                className='cursor-pointer'
                variant={onlyLive ? 'secondary' : 'ghost'}
                aria-pressed={onlyLive}
                onClick={() => onOnlyLiveChange(!onlyLive)}
              >
                只看可用
              </Button>
            </div>
            <div className='flex flex-wrap gap-1.5 lg:justify-end'>
              <Button asChild size='sm' variant='outline'>
                <Link to='/api' className='gap-1.5'>
                  管理 API 渠道
                  <ExternalLink className='size-3.5' aria-hidden='true' />
                </Link>
              </Button>
            </div>
          </div>
        </section>

        {visible.length === 0 ? (
          <EmptyState
            reason={
              qtext || protocolFilter !== 'all' || onlyLive
                ? '无匹配模型。改搜索或筛选条件。'
                : '暂无 API 渠道模型。可前往「API」页面添加渠道与模型。'
            }
          />
        ) : (
          <div className='grid gap-3 md:grid-cols-2 xl:grid-cols-3'>
            {visible.map((row) => (
              <ApiModelCard
                key={row.key}
                row={row}
                open={openKey === row.key}
                onOpenChange={(next) => setOpenKey(next ? row.key : null)}
              />
            ))}
          </div>
        )}
      </div>
    </QueryGate>
  )
}

function ApiModelCard({
  row,
  open,
  onOpenChange,
}: {
  row: FlattenedApiModel
  open: boolean
  onOpenChange: (open: boolean) => void
}) {
  const triggerRef = useRef<HTMLButtonElement>(null)
  const status = apiModelStatus(row)
  const price = row.pricing?.effective ?? null
  const source = row.pricing?.source ?? null
  const proto = protocolLabel(row.protocol)
  const hasDistinctAlias = row.alias !== row.name
  const callableIds = row.prefix ? [row.publicId, row.alias] : [row.publicId]

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <div
        className={cn(
          'group flex h-full flex-col gap-3 rounded-xl border border-border/70 bg-card p-3.5 text-sm shadow-sm transition-[border-color,box-shadow,transform,background-color] duration-200 hover:-translate-y-0.5 hover:border-primary/35 hover:bg-muted/15 hover:shadow-md motion-reduce:transition-none motion-reduce:hover:translate-y-0',
          row.channelDisabled && 'opacity-65'
        )}
      >
        <div className='flex items-start gap-3'>
          <div className='mt-0.5 grid size-9 shrink-0 place-items-center rounded-lg bg-muted/70 ring-1 ring-border/60'>
            <ModelVendorIcon modelId={row.name} className='size-5' />
          </div>
          <div className='min-w-0 flex-1'>
            <div className='flex flex-wrap items-center gap-1.5'>
              <h3 className='truncate text-base font-semibold tracking-tight'>
                {row.publicId}
              </h3>
              <Badge variant={status.variant}>{status.label}</Badge>
            </div>
            <div className='mt-1 flex flex-wrap items-center gap-1.5'>
              <CopyChip
                text={row.publicId}
                className='h-6 py-0.5 text-[11px]'
              />
              {row.prefix ? (
                <CopyChip
                  text={row.alias}
                  className='h-6 py-0.5 text-[11px] text-muted-foreground'
                />
              ) : null}
            </div>
            <p className='mt-1 truncate font-mono text-[11px] text-muted-foreground'>
              上游 {row.name}
            </p>
          </div>
          <span className='shrink-0 rounded-lg border border-border/60 bg-background/70 px-2 py-1 text-[11px] text-muted-foreground'>
            随渠道
          </span>
        </div>

        <PriceSummary price={price} source={source} apiDirect />

        <div className='grid grid-cols-2 gap-2 text-xs'>
          <Metric label='协议' value={proto} strong />
          <Metric label='所属渠道' value={row.channelName} />
        </div>

        <div className='mt-auto flex items-center justify-between gap-2 border-t border-border/50 pt-2.5'>
          <div className='flex min-w-0 flex-wrap gap-1'>
            {row.prefix ? (
              <Badge variant='outline' className='font-mono'>
                前缀 {row.prefix}
              </Badge>
            ) : null}
            {hasDistinctAlias ? (
              <Badge variant='outline' className='font-mono'>
                别名 {row.alias}
              </Badge>
            ) : null}
            {!row.prefix && !hasDistinctAlias ? (
              <span className='text-xs text-muted-foreground'>无前缀/别名</span>
            ) : null}
          </div>
          <DialogTrigger asChild>
            <Button
              ref={triggerRef}
              type='button'
              size='sm'
              variant='outline'
              className='shrink-0 gap-1.5'
              aria-label={`查看 ${row.publicId} 详情`}
            >
              <SlidersHorizontal className='size-3.5' aria-hidden='true' />
              详情
            </Button>
          </DialogTrigger>
        </div>
      </div>

      <DialogContent
        className='max-h-[min(92svh,760px)] overflow-y-auto sm:max-w-2xl'
        onCloseAutoFocus={(e) => {
          if (triggerRef.current?.isConnected) {
            e.preventDefault()
            triggerRef.current.focus()
          }
        }}
      >
        <DialogHeader className='gap-3'>
          <div className='flex items-start gap-3'>
            <div className='grid size-11 shrink-0 place-items-center rounded-xl bg-muted ring-1 ring-border/70'>
              <ModelVendorIcon modelId={row.name} className='size-6' />
            </div>
            <div className='min-w-0'>
              <DialogTitle className='truncate text-xl'>
                {row.publicId}
              </DialogTitle>
              <DialogDescription className='font-mono text-xs break-all'>
                上游模型名：{row.name}
              </DialogDescription>
              <div className='mt-1.5 flex flex-wrap gap-1.5'>
                {callableIds.map((id) => (
                  <CopyChip
                    key={id}
                    text={id}
                    className='h-6 py-0.5 text-[11px]'
                  />
                ))}
              </div>
            </div>
          </div>
        </DialogHeader>

        <div className='grid gap-4 sm:grid-cols-2'>
          <Panel
            title='渠道信息'
            icon={<SlidersHorizontal className='size-4' />}
            compact
          >
            <Fact label='对外名' value={row.publicId} mono />
            <Fact label='上游模型名' value={row.name} mono />
            <Fact label='别名' value={row.alias} mono />
            <Fact label='前缀' value={row.prefix || '无'} mono />
            <Fact label='所属渠道' value={row.channelName} />
            <Fact label='协议' value={proto} />
            <Fact
              label='开关控制'
              value={row.channelDisabled ? '渠道已停用' : '随渠道启用'}
            />
            <Fact label='目录状态' value={status.label} />
          </Panel>

          <Panel
            title='价格 / 计费'
            icon={<BadgeDollarSign className='size-4' />}
            compact
          >
            <PriceFactsPanel
              price={price}
              source={source}
              platform={pricingPlatform(row.pricing?.platform, row.protocol)}
              apiDirect
            />
          </Panel>
        </div>

        <DialogFooter className='items-center gap-2 sm:justify-between'>
          <Button asChild variant='outline' size='sm'>
            <Link to='/api' className='gap-1.5'>
              管理 API 渠道
              <ExternalLink className='size-3.5' aria-hidden='true' />
            </Link>
          </Button>
          <DialogClose asChild>
            <Button type='button' variant='outline'>
              完成
            </Button>
          </DialogClose>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
