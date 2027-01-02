import { useEffect, useId, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { UsageLogFilterOptions } from '@/types/panel-usage-logs'
import {
  Command,
  CommandEmpty,
  CommandGroup,
  CommandItem,
  CommandList,
} from '@/components/ui/command'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Popover, PopoverAnchor, PopoverContent } from '@/components/ui/popover'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { usageLogSessionSuggestionsQueryOptions } from '../queries'
import type { LogsFilterState } from '../search'
import { FilterCombobox } from './filter-combobox'

const ALL = '__all__'

function SessionIdInput({
  id,
  value,
  onChange,
}: {
  id: string
  value: string | undefined
  onChange: (value: string | undefined) => void
}) {
  const [open, setOpen] = useState(false)
  const [term, setTerm] = useState('')
  const draft = value ?? ''
  useEffect(() => {
    const id = setTimeout(() => setTerm(draft.trim()), 300)
    return () => clearTimeout(id)
  }, [draft])
  const suggestions = useQuery({
    ...usageLogSessionSuggestionsQueryOptions(term),
    enabled: open && term.length >= 2,
  })

  return (
    <Popover open={open && draft.trim().length >= 2} onOpenChange={setOpen}>
      <PopoverAnchor asChild>
        <Input
          id={id}
          value={draft}
          placeholder='搜索 Session ID...'
          onFocus={() => setOpen(true)}
          onChange={(event) => {
            onChange(event.target.value.trim() || undefined)
            setOpen(true)
          }}
        />
      </PopoverAnchor>
      <PopoverContent
        className='w-[min(320px,calc(100vw-2rem))] max-w-[calc(100vw-2rem)] p-0'
        align='start'
        onOpenAutoFocus={(event) => event.preventDefault()}
      >
        <Command shouldFilter={false}>
          <CommandList className='max-h-[250px] overflow-y-auto'>
            {suggestions.isFetching && !suggestions.data ? (
              <div className='p-2 text-center text-sm text-muted-foreground'>
                加载中...
              </div>
            ) : suggestions.isError && !suggestions.data ? (
              <div className='p-2 text-center text-sm text-destructive'>
                {suggestions.error instanceof Error && suggestions.error.message
                  ? `Session 建议加载失败：${suggestions.error.message}`
                  : 'Session 建议加载失败'}
              </div>
            ) : (
              <CommandEmpty>未找到匹配的 Session ID</CommandEmpty>
            )}
            <CommandGroup>
              {(suggestions.data ?? []).map((id) => (
                <CommandItem
                  key={id}
                  value={id}
                  onSelect={() => {
                    onChange(id)
                    setOpen(false)
                  }}
                  className='cursor-pointer'
                >
                  <span className='flex-1 truncate font-mono text-xs'>
                    {id}
                  </span>
                </CommandItem>
              ))}
            </CommandGroup>
          </CommandList>
        </Command>
      </PopoverContent>
    </Popover>
  )
}

export function IdentityFilters({
  isAdmin,
  filters,
  options,
  optionsLoading,
  onChange,
}: {
  isAdmin: boolean
  filters: LogsFilterState
  options: UsageLogFilterOptions | undefined
  optionsLoading: boolean
  onChange: (filters: LogsFilterState) => void
}) {
  const keys = (options?.keys ?? []).filter(
    (key) => !filters.userId || key.userId === filters.userId
  )
  const vmOptions = (options?.vms ?? []).map((vm) => {
    const code = vm.displayCode?.trim() || vm.code?.trim()
    const original = vm.code && vm.code !== code ? `原号 ${vm.code}` : ''
    const email = vm.email?.trim()
    const baseName = vm.name?.trim()
    const label = code
      ? email
        ? `${code} (${email})`
        : baseName &&
            baseName !== code &&
            baseName !== vm.code &&
            baseName !== vm.id
          ? `${code} · ${baseName}`
          : code
      : email
        ? baseName && baseName !== email
          ? `${email} · ${baseName}`
          : email
        : baseName || vm.id
    return {
      id: vm.id,
      name: vm.displayCode
        ? [label, original, vm.id].filter(Boolean).join(' · ')
        : label,
      searchText: [code, vm.code, email, baseName, vm.id]
        .filter(Boolean)
        .join(' '),
    }
  })
  const id = useId()
  return (
    <div className='grid gap-3 sm:grid-cols-2 sm:gap-4'>
      {isAdmin ? (
        <div className='min-w-0 space-y-2'>
          <Label htmlFor={`${id}-u`}>用户</Label>
          <FilterCombobox
            id={`${id}-u`}
            ariaLabel='用户'
            value={filters.userId}
            options={options?.users ?? []}
            allLabel='全部用户'
            searchPlaceholder='搜索用户...'
            emptyLabel='未找到匹配的用户'
            loading={optionsLoading}
            onChange={(userId) =>
              onChange({ ...filters, userId, keyId: undefined })
            }
          />
        </div>
      ) : null}
      <div className='min-w-0 space-y-2'>
        <Label htmlFor={`${id}-k`}>API 密钥</Label>
        <Select
          value={filters.keyId ?? ALL}
          disabled={optionsLoading}
          onValueChange={(value) =>
            onChange({ ...filters, keyId: value === ALL ? undefined : value })
          }
        >
          <SelectTrigger id={`${id}-k`} className='w-full'>
            <SelectValue
              placeholder={optionsLoading ? '加载中...' : '全部密钥'}
            />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value={ALL}>全部密钥</SelectItem>
            {keys.map((key) => (
              <SelectItem key={key.id} value={key.id}>
                {key.name}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </div>
      {isAdmin ? (
        <div className='min-w-0 space-y-2'>
          <Label htmlFor={`${id}-v`}>虚拟机</Label>
          <FilterCombobox
            id={`${id}-v`}
            ariaLabel='虚拟机'
            value={filters.vmId}
            options={vmOptions}
            allLabel='全部虚拟机'
            searchPlaceholder='搜索编号 / 邮箱 / 虚拟机...'
            emptyLabel='未找到匹配的虚拟机'
            loading={optionsLoading}
            onChange={(vmId) => onChange({ ...filters, vmId })}
          />
        </div>
      ) : null}
      <div className='min-w-0 space-y-2'>
        <Label htmlFor={`${id}-s`}>Session ID</Label>
        <SessionIdInput
          id={`${id}-s`}
          value={filters.sessionId}
          onChange={(sessionId) => onChange({ ...filters, sessionId })}
        />
      </div>
    </div>
  )
}
