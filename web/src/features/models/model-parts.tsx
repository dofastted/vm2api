import type { ReactNode } from 'react'
import type { Price, PriceSource } from '@/types/panel-pricing'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Label } from '@/components/ui/label'
import {
  fmtCacheWrite,
  fmtOauthMultiplier,
  fmtPerM,
  modeKeys,
  priceSourceLabel,
  priceSourceVariant,
  tiersSummary,
} from './price-display'

export function Panel({
  title,
  icon,
  compact,
  children,
}: {
  title: string
  icon: ReactNode
  compact?: boolean
  children: ReactNode
}) {
  return (
    <div className='rounded-xl border border-border/70 bg-background/70 p-3'>
      <div className='mb-3 flex items-center gap-2 text-sm font-semibold'>
        <span className='text-muted-foreground'>{icon}</span>
        {title}
      </div>
      <div className={cn('space-y-3', compact && 'space-y-2')}>{children}</div>
    </div>
  )
}

export function EditorRow({
  label,
  htmlFor,
  children,
}: {
  label: string
  htmlFor?: string
  children: ReactNode
}) {
  return (
    <div className='grid gap-1.5 sm:grid-cols-[8rem_minmax(0,1fr)] sm:items-center'>
      {htmlFor ? (
        <Label
          htmlFor={htmlFor}
          className='text-xs font-medium text-muted-foreground'
        >
          {label}
        </Label>
      ) : (
        <span className='text-xs font-medium text-muted-foreground'>
          {label}
        </span>
      )}
      <div className='flex min-w-0 flex-wrap items-center gap-2'>
        {children}
      </div>
    </div>
  )
}

export function Metric({
  label,
  value,
  strong,
}: {
  label: string
  value: string
  strong?: boolean
}) {
  return (
    <div className='min-w-0 rounded-lg bg-muted/45 px-2.5 py-2'>
      <div className='text-[11px] leading-4 text-muted-foreground'>{label}</div>
      <div
        className={cn(
          'field-count mt-0.5 leading-snug break-words',
          strong && 'font-semibold'
        )}
      >
        {value}
      </div>
    </div>
  )
}

/** Shared card price summary across Anthropic, OpenAI, Google, and API channels. */
export function PriceSummary({
  price,
  source,
  oauthMultiplier,
  apiDirect = false,
}: {
  price: Price | null | undefined
  source: PriceSource | null | undefined
  oauthMultiplier?: number | null
  apiDirect?: boolean
}) {
  const multLabel = apiDirect ? null : fmtOauthMultiplier(oauthMultiplier)
  return (
    <div className='space-y-1.5 rounded-lg border border-border/50 bg-muted/25 px-2.5 py-2'>
      <div className='flex flex-wrap items-center gap-1.5'>
        <Badge variant={priceSourceVariant(source)}>
          {priceSourceLabel(source)}
        </Badge>
        {multLabel ? (
          <Badge
            variant='outline'
            className='font-mono tabular-nums'
            title='上方为原价，订阅账号实际按此倍率扣费；API 直连渠道不乘'
          >
            订阅账号 {multLabel}
          </Badge>
        ) : null}
        {price ? (
          <span className='ms-auto text-[10px] text-muted-foreground'>
            USD / 1M
          </span>
        ) : null}
      </div>
      {price ? (
        <div className='grid grid-cols-3 gap-2 font-mono text-[11px] tabular-nums'>
          <div className='min-w-0'>
            <div className='font-sans text-[10px] text-muted-foreground'>
              输入
            </div>
            <div className='truncate font-medium'>{fmtPerM(price.input)}</div>
          </div>
          <div className='min-w-0'>
            <div className='font-sans text-[10px] text-muted-foreground'>
              输出
            </div>
            <div className='truncate font-medium'>{fmtPerM(price.output)}</div>
          </div>
          <div className='min-w-0'>
            <div className='font-sans text-[10px] text-muted-foreground'>
              缓存读
            </div>
            <div className='truncate font-medium'>
              {fmtPerM(price.cache_read)}
            </div>
          </div>
        </div>
      ) : null}
    </div>
  )
}

/** Shared dialog price breakdown with unified labels and field order. */
export function PriceFactsPanel({
  price,
  source,
  platform,
  oauthMultiplier,
  apiDirect = false,
}: {
  price: Price | null | undefined
  source: PriceSource | null | undefined
  platform: 'anthropic' | 'openai' | 'google'
  oauthMultiplier?: number | null
  apiDirect?: boolean
}) {
  const multLabel = apiDirect ? null : fmtOauthMultiplier(oauthMultiplier)
  const modes = modeKeys(price)
  return (
    <>
      <Fact label='价格来源' value={priceSourceLabel(source)} />
      {apiDirect ? null : multLabel ? (
        <Fact label='订阅账号倍率' value={`${multLabel}（上方为原价）`} mono />
      ) : null}
      {price ? (
        <>
          <Fact label='输入 / 1M' value={fmtPerM(price.input)} mono />
          <Fact label='输出 / 1M' value={fmtPerM(price.output)} mono />
          <Fact label='缓存读 / 1M' value={fmtPerM(price.cache_read)} mono />
          <Fact
            label={platform === 'anthropic' ? '缓存写入 5m / 1h' : '缓存写入'}
            value={fmtCacheWrite(price, platform)}
            mono
          />
          <Fact label='长上下文' value={tiersSummary(price)} />
          <Fact
            label='服务档位价'
            value={modes.length ? modes.join(' / ') : '—'}
            mono
          />
        </>
      ) : (
        <Fact label='价格明细' value='未定价' />
      )}
    </>
  )
}

export function Fact({
  label,
  value,
  mono,
}: {
  label: string
  value: string
  mono?: boolean
}) {
  return (
    <div className='flex items-start justify-between gap-3 text-xs'>
      <span className='text-muted-foreground'>{label}</span>
      <span className={cn('text-right', mono && 'font-mono')}>{value}</span>
    </div>
  )
}
