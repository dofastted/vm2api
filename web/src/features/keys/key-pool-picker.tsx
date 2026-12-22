import { useState } from 'react'
import { Link } from '@tanstack/react-router'
import type { KeyScopePreview } from '@/types/panel-keys'
import type { SchedulerPool } from '@/types/panel-pools'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Skeleton } from '@/components/ui/skeleton'
import { ProviderScopeBadge } from '@/features/pools/pool-badges'

type PoolCount = KeyScopePreview['pools'][number]

/** 这个池相对其余选择能多出什么。 */
function extraText(count: PoolCount): string {
  if (!count.account_count && !count.channel_count)
    return '没有这把密钥能用的资源'
  const extra = [
    count.accounts_extra ? `${count.accounts_extra} 个账号` : '',
    count.channels_extra ? `${count.channels_extra} 个 API 渠道` : '',
  ].filter(Boolean)
  return extra.length ? `多 ${extra.join('、')}` : '已包含在其他选择里'
}

export function KeyPoolPicker({
  pools,
  loading,
  failed,
  onRetry,
  selected,
  poolName,
  counts,
  onChange,
}: {
  pools?: SchedulerPool[]
  loading: boolean
  failed: boolean
  onRetry: () => void
  selected: string[]
  poolName: (id: string) => string
  counts?: PoolCount[]
  onChange: (ids: string[]) => void
}) {
  const [search, setSearch] = useState('')
  const listed = (pools ?? []).filter((p) => !p.id.startsWith('__virtual_'))
  const shown = listed.filter((p) =>
    p.name.toLowerCase().includes(search.trim().toLowerCase())
  )
  const missing = pools
    ? selected.filter((id) => !listed.some((p) => p.id === id))
    : []
  const toggle = (id: string, on: boolean) =>
    onChange(on ? [...selected, id] : selected.filter((x) => x !== id))

  return (
    <fieldset>
      <legend className='sr-only'>分组池</legend>
      <div className='mb-2 flex flex-wrap items-center justify-between gap-2'>
        <span aria-hidden='true' className='text-sm font-medium'>
          再加上分组池
          <span className='font-normal text-muted-foreground'>
            （可选，池里的 API 渠道也能用）
          </span>
        </span>
        {listed.length > 5 ? (
          <Input
            type='search'
            aria-label='搜索分组池'
            placeholder='搜索分组池'
            className='h-8 w-full sm:w-44 pointer-coarse:h-11'
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Enter') e.preventDefault()
            }}
          />
        ) : null}
      </div>
      <div className='divide-y rounded-lg border bg-card sm:max-h-60 sm:overflow-y-auto'>
        {missing.map((id) => (
          <div
            key={id}
            className='flex flex-wrap items-center justify-between gap-2 px-3 py-2 text-sm'
          >
            <span className='break-all'>{poolName(id)} · 已不存在</span>
            <Button
              type='button'
              size='sm'
              variant='outline'
              onClick={() => toggle(id, false)}
            >
              移除分组池
            </Button>
          </div>
        ))}
        {loading ? (
          <div aria-busy='true' className='space-y-2 p-3'>
            <Skeleton className='h-5 w-full' />
            <Skeleton className='h-5 w-4/5' />
          </div>
        ) : failed && !pools ? (
          <div
            role='alert'
            className='flex flex-wrap items-center justify-between gap-2 p-3 text-sm text-destructive'
          >
            分组池没有加载出来。
            <Button type='button' size='sm' variant='outline' onClick={onRetry}>
              重新加载分组池
            </Button>
          </div>
        ) : !shown.length ? (
          <p className='p-3 text-sm text-muted-foreground'>
            {listed.length ? (
              '没有匹配的分组池'
            ) : (
              <>
                还没有分组池，
                <Link to='/pools' className='text-primary underline'>
                  去分组池页创建
                </Link>
              </>
            )}
          </p>
        ) : (
          shown.map((pool) => {
            const checked = selected.includes(pool.id)
            const count = counts?.find((c) => c.id === pool.id)
            return (
              <label
                key={pool.id}
                className={cn(
                  'flex min-h-10 flex-wrap items-center gap-x-2.5 gap-y-1 px-3 py-2 text-sm pointer-coarse:min-h-11',
                  checked && 'bg-select-surface',
                  pool.enabled || checked
                    ? 'cursor-pointer hover:bg-muted/60'
                    : 'cursor-not-allowed text-muted-foreground'
                )}
              >
                <input
                  type='checkbox'
                  className='size-4 shrink-0'
                  checked={checked}
                  disabled={!pool.enabled && !checked}
                  onChange={(e) => toggle(pool.id, e.target.checked)}
                />
                <span className='min-w-0 font-medium break-all'>
                  {pool.name}
                </span>
                <ProviderScopeBadge
                  scope={pool.provider_scope}
                  className='px-1.5 py-0 text-[10px]'
                />
                {count?.channel_count ? (
                  <Badge variant='outline' className='px-1.5 py-0 text-[10px]'>
                    含 {count.channel_count} 个 API 渠道
                  </Badge>
                ) : null}
                <span
                  className={cn(
                    'ms-auto text-xs text-muted-foreground tabular-nums',
                    checked && 'text-select-fg'
                  )}
                >
                  {!pool.enabled
                    ? '已停用，暂不提供资源'
                    : count
                      ? extraText(count)
                      : ''}
                </span>
              </label>
            )
          })
        )}
      </div>
    </fieldset>
  )
}
