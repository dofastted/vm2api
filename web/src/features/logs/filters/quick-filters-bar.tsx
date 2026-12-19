import { useEffect, useState } from 'react'
import {
  AlertCircle,
  Bug,
  Calendar,
  CalendarDays,
  RefreshCw,
  Search,
  X,
  XCircle,
  type LucideIcon,
} from 'lucide-react'
import { consumeSubmitEnter } from '@/lib/submit-enter'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import type { LogsFilterState } from '../search'
import { detectQuickTimePreset, getQuickTimeRange } from './time-range'

type Preset = {
  id: string
  label: string
  icon: LucideIcon
  active: boolean
  toggle: () => LogsFilterState
}

/**
 * hub 的四个快捷预设 + vm2api 的「Debug 采样」（只看 debug 模式落库的行）。
 * 激活态完全由筛选值推导，日期选择器改了也能保持同步；只改草稿，需「应用筛选」。
 */
export function QuickFiltersBar({
  filters,
  onChange,
  onSubmit,
}: {
  filters: LogsFilterState
  onChange: (filters: LogsFilterState) => void
  onSubmit?: (filters: LogsFilterState) => void
}) {
  const [searchTerm, setSearchTerm] = useState(filters.q ?? '')
  useEffect(() => {
    setSearchTerm(filters.q ?? '')
  }, [filters.q])
  useEffect(() => {
    const trimmed = searchTerm.trim() || undefined
    if (trimmed === (filters.q?.trim() || undefined)) return
    const timer = window.setTimeout(() => {
      onChange({ ...filters, q: trimmed })
    }, 300)
    return () => window.clearTimeout(timer)
  }, [searchTerm, filters, onChange])
  const timePreset = detectQuickTimePreset(filters.startTime, filters.endTime)
  const clearTime = { ...filters, startTime: undefined, endTime: undefined }
  const timeGroup: Preset[] = (['today', 'this-week'] as const).map((id) => ({
    id,
    label: id === 'today' ? '今天' : '本周',
    icon: id === 'today' ? Calendar : CalendarDays,
    active: timePreset === id,
    toggle: () =>
      timePreset === id ? clearTime : { ...filters, ...getQuickTimeRange(id) },
  }))
  const statusGroup: Preset[] = [
    {
      id: 'errors-only',
      label: '仅非 2xx',
      icon: AlertCircle,
      active: !!filters.excludeStatus200,
      toggle: () =>
        filters.excludeStatus200
          ? { ...filters, excludeStatus200: undefined }
          : { ...filters, excludeStatus200: true, statusCode: undefined },
    },
    {
      id: 'failed-only',
      label: '所有失败',
      icon: XCircle,
      active: !!filters.failedOnly,
      toggle: () =>
        filters.failedOnly
          ? { ...filters, failedOnly: undefined }
          : { ...filters, failedOnly: true, excludeStatus200: undefined },
    },
    {
      id: 'show-retries',
      label: '有重试',
      icon: RefreshCw,
      active: (filters.minRetry ?? 0) > 0,
      toggle: () => ({
        ...filters,
        minRetry: (filters.minRetry ?? 0) > 0 ? undefined : 1,
      }),
    },
  ]
  const modeGroup: Preset[] = [
    {
      id: 'debug',
      label: 'Debug 采样',
      icon: Bug,
      active: !!filters.debugOnly,
      toggle: () => ({
        ...filters,
        debugOnly: filters.debugOnly ? undefined : true,
      }),
    },
  ]

  return (
    <div className='mb-3 flex [scrollbar-width:none] flex-wrap items-center gap-2 overflow-x-auto pb-1'>
      {[timeGroup, statusGroup, modeGroup].map((group, index) => (
        <div key={index} className='contents'>
          {index > 0 ? (
            <div className='hidden h-5 w-px shrink-0 bg-border sm:block' />
          ) : null}
          {group.map((preset) => {
            const Icon = preset.icon
            return (
              <Button
                key={preset.id}
                type='button'
                size='sm'
                className='shrink-0'
                variant={preset.active ? 'default' : 'outline'}
                aria-pressed={preset.active}
                onClick={() => onChange(preset.toggle())}
              >
                <Icon className='mr-1.5 h-4 w-4' />
                {preset.label}
              </Button>
            )
          })}
        </div>
      ))}
      <search className='relative w-full min-w-0 basis-full sm:ml-auto sm:w-auto sm:max-w-[320px] sm:min-w-[220px] sm:flex-1 sm:basis-auto'>
        <Search
          className='pointer-events-none absolute top-1/2 left-2.5 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground'
          aria-hidden='true'
        />
        <Input
          type='search'
          value={searchTerm}
          onChange={(event) => setSearchTerm(event.target.value)}
          onKeyDown={(event) => {
            if (onSubmit && consumeSubmitEnter(event)) {
              const trimmed = searchTerm.trim() || undefined
              const next = { ...filters, q: trimmed }
              onChange(next)
              onSubmit(next)
            }
          }}
          placeholder='搜索路径 / request_id / 错误码 / 报错信息'
          aria-label='全文搜索日志'
          className='h-9 pr-8 pl-8 text-xs sm:h-8'
        />
        {searchTerm ? (
          <button
            type='button'
            aria-label='清空关键词'
            onClick={() => {
              setSearchTerm('')
              onChange({ ...filters, q: undefined })
            }}
            className='absolute top-1/2 right-1 inline-flex size-6 -translate-y-1/2 cursor-pointer items-center justify-center rounded-sm text-muted-foreground hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none pointer-coarse:after:absolute pointer-coarse:after:-inset-2.5'
          >
            <X className='h-3.5 w-3.5' aria-hidden='true' />
          </button>
        ) : null}
      </search>
    </div>
  )
}
