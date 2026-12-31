import { useState } from 'react'
import { cn } from '@/lib/utils'
import { PROXY_RANDOM, type AccountProxyOption } from './account-proxy'

export function AccountProxySelect({
  options,
  value,
  onChange,
  ariaLabel = '选择代理',
  id,
  disabled,
  className,
  gemini,
  keepCurrent,
}: {
  options: readonly AccountProxyOption[]
  value: string
  onChange: (value: string) => void
  ariaLabel?: string
  id?: string
  disabled?: boolean
  className?: string
  gemini?: boolean
  keepCurrent?: boolean
}) {
  const [query, setQuery] = useState('')
  const selected = value || (keepCurrent ? '__keep__' : PROXY_RANDOM)
  const q = query.trim().toLowerCase()
  const group = gemini ? 'Gemini' : 'Claude / Codex'
  const random = options.some((p) => p.random)
  const selectedOption = options.find((p) => p.id === selected)
  return (
    <div className={cn('max-w-full min-w-0 space-y-1', className)}>
      {options.length > 10 && (
        <input
          className='h-8 w-full rounded-md border border-input bg-background px-2 text-sm'
          type='search'
          aria-label='筛选代理'
          value={query}
          placeholder='筛选名称、地址或地区'
          disabled={disabled}
          onChange={(e) => setQuery(e.target.value)}
        />
      )}
      <select
        id={id}
        aria-label={ariaLabel}
        className='block h-9 w-full min-w-0 truncate rounded-md border border-input bg-background ps-2 pe-6 text-sm text-foreground shadow-xs focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none disabled:opacity-50 pointer-coarse:min-h-11'
        disabled={disabled}
        value={selected}
        onChange={(event) => {
          setQuery('')
          onChange(event.target.value === '__keep__' ? '' : event.target.value)
        }}
      >
        {keepCurrent && (
          <option value='__keep__'>保持目标槽位当前出口代理</option>
        )}
        <option value={PROXY_RANDOM} disabled={!random}>
          随机代理{random ? '（自动分散）' : '（无可用外部代理，不会直连）'}
        </option>
        {value &&
          value !== PROXY_RANDOM &&
          !options.some((p) => p.id === value) && (
            <option disabled value={value}>
              已满或不可用，请重新选择
            </option>
          )}
        {options
          .filter(
            (p) =>
              options.length <= 10 ||
              p.id === selected ||
              p.label.toLowerCase().includes(q)
          )
          .map((p) => (
            <option
              key={p.id}
              value={p.id}
            >{`${group} ${p.limit === null ? '占用未知' : `${p.used}/${p.limit} · 余 ${Math.max(0, p.limit - p.used)}`} · ${p.label}`}</option>
          ))}
      </select>
      {selectedOption && (
        <p className='text-xs break-all text-muted-foreground md:hidden'>
          {selectedOption.label}
        </p>
      )}
    </div>
  )
}
