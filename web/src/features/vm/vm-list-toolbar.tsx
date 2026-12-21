import { useEffect, useRef, type ReactNode } from 'react'
import {
  ArrowDownUp,
  CheckSquare,
  Ellipsis,
  Filter,
  RefreshCw,
  Search,
} from 'lucide-react'
import { Button } from '@/components/ui/button'
import {
  DropdownMenu,
  DropdownMenuCheckboxItem,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { Input } from '@/components/ui/input'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { defaultPreferences, type ListPreferences } from './vm-list-columns'
import { VmListSettings } from './vm-list-settings'
import {
  VM_STATES,
  type VmKindFilter,
  type VmSortKey,
  type VmZoneFilter,
} from './vm-table'

const sorts = [
  ['default', '默认排序', 'asc'],
  ['status', '异常优先', 'desc'],
  ['rate', '成功率最低', 'asc'],
  ['requests', '今日请求', 'desc'],
  ['today', '今日花费 · 北京时间', 'desc'],
  ['queue', '排队', 'desc'],
  ['inflight', '在途', 'desc'],
  ['seats', '会话占用', 'desc'],
  ['tokens', '7 天 Token', 'desc'],
  ['perReq', '7 天每请求花费', 'desc'],
  ['slot', '编号顺序', 'asc'],
  ['name', '邮箱 / 名称', 'asc'],
  ['expiry', '订阅到期', 'asc'],
  ['total', '全周期总消耗', 'desc'],
  ['cache', '缓存命中', 'desc'],
  ['remain', '5H 剩余', 'desc'],
  ['7d', '7D 用量', 'desc'],
  ['fable', 'Fable 用量', 'desc'],
  ['models', '可用模型数', 'desc'],
] as const

export function applicableSort(key: VmSortKey, kind: VmKindFilter) {
  if (key === 'models') return kind === 'gemini'
  if (key === 'fable') return kind === 'claude'
  return true
}

export function VmListToolbar({
  kind,
  layout,
  onLayout,
  q,
  onSearch,
  filter,
  onFilter,
  sort,
  dir,
  onSort,
  canBatch,
  batchMode,
  onBatch,
  refreshing,
  onRefresh,
  children,
}: {
  kind: VmKindFilter
  layout: ListPreferences
  onLayout: (next: ListPreferences) => void
  q: string
  onSearch: (q: string) => void
  filter: VmZoneFilter
  onFilter: (filter: VmZoneFilter) => void
  sort: VmSortKey
  dir: 'asc' | 'desc'
  onSort: (sort: VmSortKey, dir: 'asc' | 'desc') => void
  canBatch: boolean
  batchMode: boolean
  onBatch: () => void
  refreshing: boolean
  onRefresh: () => void
  children: ReactNode
}) {
  const input = useRef<HTMLInputElement>(null)
  const toolbar = useRef<HTMLElement>(null)
  useEffect(() => {
    const bar = toolbar.current
    const section = bar?.parentElement
    if (!bar || !section) return
    // 供应商筛选与排序方向都会让吸顶栏换行。
    const observer = new ResizeObserver(() => {
      section.style.setProperty('--vm-toolbar-height', `${bar.offsetHeight}px`)
    })
    observer.observe(bar)
    return () => observer.disconnect()
  }, [])
  const options = sorts
    .filter(([key]) => applicableSort(key, kind))
    .map(([key, label, direction]) => ({
      key,
      label: key === 'seats' && kind === 'gemini' ? '并发占用' : label,
      direction,
    }))
  useEffect(() => {
    function search(event: KeyboardEvent) {
      if (
        event.key !== '/' ||
        event.ctrlKey ||
        event.metaKey ||
        event.altKey ||
        event.defaultPrevented ||
        event.isComposing
      )
        return
      if (
        event.target instanceof Element &&
        event.target.closest(
          'input,textarea,select,[contenteditable],[role=dialog],[role=menu],[role=listbox]'
        )
      )
        return
      if (
        document.querySelector(
          '[aria-modal=true],[role=dialog],[role=alertdialog]'
        )
      )
        return
      event.preventDefault()
      input.current?.focus()
    }
    document.addEventListener('keydown', search)
    return () => document.removeEventListener('keydown', search)
  }, [])
  const batchLabel = batchMode ? '退出批量' : '批量操作'
  const trigger =
    'w-11 justify-center bg-card px-0 max-sm:data-[size=default]:h-11 max-sm:[&>span]:hidden! max-sm:[&>svg:last-child]:hidden sm:w-auto sm:gap-2 sm:px-3 data-[active=true]:border-primary'
  return (
    <search
      ref={toolbar}
      aria-label='筛选与排序'
      className='sticky top-[var(--app-header-height)] z-10 mb-3 flex flex-wrap items-center gap-2 bg-background py-1.5 md:top-16 @min-[920px]/vms:static @min-[920px]/vms:mb-0 @min-[920px]/vms:bg-transparent @min-[920px]/vms:px-5 @min-[920px]/vms:py-4'
    >
      <div className='relative min-w-0 flex-1 sm:max-w-80'>
        <Search
          aria-hidden
          className='absolute start-3 top-1/2 size-4 -translate-y-1/2 text-muted-foreground'
        />
        <Input
          ref={input}
          className='h-11 bg-card ps-9 text-sm sm:h-9 sm:pe-8'
          type='search'
          name='vm-filter'
          autoComplete='off'
          data-1p-ignore
          data-lpignore='true'
          data-bwignore
          aria-label='搜索槽位'
          aria-keyshortcuts='/'
          placeholder='名称、编号或邮箱'
          value={q}
          onChange={(event) => onSearch(event.target.value)}
        />
        {!q && (
          <kbd className='pointer-events-none absolute end-3 top-1/2 hidden -translate-y-1/2 rounded border px-1 text-xs text-muted-foreground sm:block'>
            /
          </kbd>
        )}
      </div>
      <Select value={filter} onValueChange={(v) => onFilter(v as VmZoneFilter)}>
        <SelectTrigger
          aria-label='状态筛选'
          className={trigger}
          data-active={filter !== 'all'}
        >
          <Filter />
          <SelectValue />
        </SelectTrigger>
        <SelectContent>
          <SelectItem value='all'>全部状态</SelectItem>
          <SelectItem value='available'>可用（含受限）</SelectItem>
          {Object.entries(VM_STATES).map(([key, { label }]) => (
            <SelectItem key={key} value={key}>
              {label}
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
      {children}
      <div className='flex gap-2 sm:ms-auto'>
        <Select
          value={sort}
          onValueChange={(v) => {
            const item = options.find(({ key }) => key === v)
            if (item) onSort(item.key, item.direction)
          }}
        >
          <SelectTrigger
            className={trigger}
            aria-label={`排序字段，${options.find((item) => item.key === sort)?.label}`}
          >
            <ArrowDownUp />
            <SelectValue />
          </SelectTrigger>
          <SelectContent align='end'>
            {options.map(({ key, label }) => (
              <SelectItem key={key} value={key}>
                {label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        {sort !== 'default' && (
          <Button
            variant='outline'
            onClick={() => onSort(sort, dir === 'asc' ? 'desc' : 'asc')}
            className='size-11 sm:h-9'
          >
            {dir === 'asc' ? '升序' : '降序'}
          </Button>
        )}
        {canBatch && (
          <Button
            variant={batchMode ? 'default' : 'outline'}
            aria-pressed={batchMode}
            onClick={onBatch}
            className='hidden sm:inline-flex'
          >
            <CheckSquare />
            {batchLabel}
          </Button>
        )}
        <Button
          variant='outline'
          size='icon'
          className='hidden sm:inline-flex'
          aria-label='刷新槽位'
          disabled={refreshing}
          onClick={onRefresh}
        >
          <RefreshCw />
        </Button>
        <VmListSettings kind={kind} value={layout} onChange={onLayout} />
        <DropdownMenu>
          <DropdownMenuTrigger asChild>
            <Button
              variant='outline'
              size='icon'
              className='size-11 sm:hidden'
              aria-label='列表操作'
            >
              <Ellipsis />
            </Button>
          </DropdownMenuTrigger>
          <DropdownMenuContent align='end'>
            {canBatch && (
              <DropdownMenuItem onSelect={onBatch}>
                <CheckSquare />
                {batchLabel}
              </DropdownMenuItem>
            )}
            <DropdownMenuItem disabled={refreshing} onSelect={onRefresh}>
              <RefreshCw />
              刷新槽位
            </DropdownMenuItem>
            <DropdownMenuCheckboxItem
              checked={layout.showCode}
              onCheckedChange={(showCode) => onLayout({ ...layout, showCode })}
            >
              显示槽位编号
            </DropdownMenuCheckboxItem>
            <DropdownMenuItem
              onSelect={() => onLayout(defaultPreferences(kind))}
            >
              恢复默认列表
            </DropdownMenuItem>
          </DropdownMenuContent>
        </DropdownMenu>
      </div>
    </search>
  )
}
