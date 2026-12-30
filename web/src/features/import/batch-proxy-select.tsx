/* eslint-disable react-refresh/only-export-components */
import { useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { VmProxySnap } from '@/types/panel-vm'
import type { LocalProxyLabelOpts } from '@/lib/vm-status'
import { Button } from '@/components/ui/button'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { meQueryOptions } from '@/features/auth/queries'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import { useLocalProxyLabelOpts } from '@/features/proxies/use-vps-ip'
import {
  batchProxyOptionLabel,
  codexSelectableProxies,
  extractBatchProxyPool,
  PROXY_RANDOM,
  type BatchProxyChoice,
  type BatchProxyPool,
} from './batch-proxy'

export type BatchProxyOptionsState = {
  isLoading: boolean
  isError: boolean
  pool: BatchProxyPool
  selectable: VmProxySnap[]
  randomEligible: VmProxySnap[]
  randomSeats: number
  labelOpts: LocalProxyLabelOpts
}

export function useBatchProxyOptions(): BatchProxyOptionsState {
  const me = useQuery(meQueryOptions())
  const isAdmin = me.data?.role === 'admin'
  const px = useQuery({
    ...proxiesQueryOptions(),
    enabled: isAdmin,
  })
  const pool = extractBatchProxyPool(px.data)
  const { selectable, randomEligible, randomSeats } =
    codexSelectableProxies(pool)
  const labelOpts = useLocalProxyLabelOpts(null)
  return {
    isLoading: px.isLoading,
    isError: px.isError,
    pool,
    selectable,
    randomEligible,
    randomSeats,
    labelOpts,
  }
}

export function BatchProxyPoolBanner({
  state,
}: {
  state: BatchProxyOptionsState
}) {
  if (state.isLoading) {
    return <p className='text-xs text-muted-foreground'>正在读取可用代理…</p>
  }
  if (state.isError) {
    return (
      <p role='alert' className='text-xs text-destructive'>
        读取代理列表失败，请刷新重试。
      </p>
    )
  }
  if (state.randomEligible.length === 0) {
    return (
      <p
        role='status'
        className='rounded-md border border-amber-500/40 bg-amber-500/10 px-3 py-2 text-xs text-amber-800 dark:text-amber-200'
      >
        当前没有可用于“随机代理”的外部代理（已满、探测失败或未添加）。随机代理不会自动直连；请先添加可用代理，或手动为对应账号指定代理。
      </p>
    )
  }
  return (
    <p role='status' className='text-xs text-muted-foreground tabular-nums'>
      随机代理池：{state.randomEligible.length} 条可用外部代理，共剩{' '}
      {state.randomSeats}{' '}
      个空位（每个账号可单独指定，同一批默认分散分配，不自动直连）。
    </p>
  )
}

export function BatchProxySelect({
  value,
  onChange,
  state,
  disabled,
  ariaLabel = '选择代理',
  className,
}: {
  value: BatchProxyChoice
  onChange: (next: BatchProxyChoice) => void
  state: BatchProxyOptionsState
  disabled?: boolean
  ariaLabel?: string
  className?: string
}) {
  const known =
    value === PROXY_RANDOM || state.selectable.some((p) => p.id === value)
  return (
    <Select
      value={value}
      onValueChange={(next) => onChange(next as BatchProxyChoice)}
      disabled={disabled}
    >
      <SelectTrigger
        aria-label={ariaLabel}
        size='sm'
        className={className ?? 'w-full min-w-0 sm:w-56'}
      >
        <SelectValue placeholder='随机代理' />
      </SelectTrigger>
      <SelectContent>
        <SelectItem value={PROXY_RANDOM}>随机代理（自动分散）</SelectItem>
        {!known ? (
          <SelectItem value={value}>{value}（已满或不可用）</SelectItem>
        ) : null}
        {state.selectable.map((p) => (
          <SelectItem key={p.id} value={p.id || ''}>
            {batchProxyOptionLabel(p, state.pool.poolLimit, state.labelOpts)}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  )
}

/** 快捷操作：一键将当前列表里所有账号设为同一项代理（或全部恢复随机）。 */
export function BatchApplyAllProxyBar({
  state,
  onApplyAll,
  disabled,
  count,
}: {
  state: BatchProxyOptionsState
  onApplyAll: (choice: BatchProxyChoice) => void
  disabled?: boolean
  count: number
}) {
  const [bulkChoice, setBulkChoice] = useState<BatchProxyChoice>(PROXY_RANDOM)
  if (count <= 0) return null
  return (
    <div className='flex flex-col gap-2 rounded-md border border-border/70 bg-muted/30 p-2.5 sm:flex-row sm:items-center'>
      <span className='shrink-0 text-xs font-medium text-muted-foreground'>
        全部设为同一项
      </span>
      <div className='flex flex-1 flex-wrap items-center gap-2'>
        <BatchProxySelect
          value={bulkChoice}
          onChange={setBulkChoice}
          state={state}
          disabled={disabled}
          ariaLabel='批量统一代理选项'
          className='w-full min-w-0 sm:w-64'
        />
        <Button
          type='button'
          size='sm'
          variant='outline'
          disabled={disabled}
          onClick={() => onApplyAll(bulkChoice)}
        >
          应用到全部 {count} 项
        </Button>
      </div>
    </div>
  )
}
