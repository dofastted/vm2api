import { useEffect, useId, useMemo, useRef, useState } from 'react'
import { Link } from '@tanstack/react-router'
import {
  Check,
  ChevronsUpDown,
  Search,
  Square,
  SquareCheck,
} from 'lucide-react'
import { cn } from '@/lib/utils'
import { useIsMobile } from '@/hooks/use-mobile'
import { useVirtualizer } from '@/hooks/use-virtualizer'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from '@/components/ui/popover'
import {
  Sheet,
  SheetContent,
  SheetTitle,
  SheetTrigger,
} from '@/components/ui/sheet'
import { PROXY_RANDOM } from './account-proxy'
import {
  matchingProxies,
  orderedProxies,
  proxySummary,
  type ProxyAction,
  type ProxyChoice,
} from './proxy-choices'
import { proxySearchEndpoint } from './proxy-sort'

type Props = {
  id?: string
  label: string
  className?: string
  disabled?: boolean
  status?: 'pending' | 'success' | 'error'
  value: string
  currentId?: string
  actions: readonly ProxyAction[]
  choices: readonly ProxyChoice[]
  onChange: (id: string) => void
  onRetry?: () => void
}

function Health({ status }: { status: string }) {
  return (
    <span
      className={cn(
        'shrink-0',
        status === '连通'
          ? 'text-[color:var(--status-ok)]'
          : status !== '未测' && 'text-[color:var(--status-bad)]'
      )}
    >
      {status}
    </span>
  )
}

type MenuProps = Pick<Props, 'choices' | 'status' | 'onChange' | 'onRetry'> & {
  actions?: readonly ProxyAction[]
  currentId?: string
  value?: string
  multiple?: {
    selected: ReadonlySet<string>
    onToggleAll: (rows: readonly ProxyChoice[], checked: boolean) => void
  }
}

export function ProxyMenu({
  actions = [],
  choices,
  status,
  currentId,
  value,
  onChange,
  onRetry,
  multiple,
}: MenuProps) {
  const listId = useId()
  const search = useRef<HTMLInputElement>(null)
  const scroll = useRef<HTMLDivElement>(null)
  const [query, setQuery] = useState('')
  const [source, setSource] = useState<'typed' | 'paste'>('typed')
  const [cursor, setCursor] = useState<string>()
  const ordered = useMemo(
    () => orderedProxies(choices, currentId),
    [choices, currentId]
  )
  const rows = useMemo(
    () => matchingProxies(ordered, query, source),
    [ordered, query, source]
  )
  const missingEndpoint = !rows.length && !!proxySearchEndpoint(query)
  const selectable = multiple ? rows.filter((row) => !row.reason) : []
  const allChecked =
    selectable.length > 0 &&
    selectable.every((row) => multiple?.selected.has(row.id))
  const items = [...actions, ...rows]
  const target = cursor ?? (query.trim() ? undefined : value)
  const active = items.findIndex(
    (item, index) =>
      !item.reason &&
      (target === undefined ? index >= actions.length : item.id === target)
  )
  const virtual = useVirtualizer({
    count: rows.length,
    getScrollElement: () => scroll.current,
    estimateSize: () => 60,
    initialRect: { width: 420, height: 360 },
    overscan: 4,
  })
  useEffect(() => {
    if (active >= actions.length) virtual.scrollToIndex(active - actions.length)
  }, [active, actions.length, virtual])
  const message =
    status === 'pending'
      ? '正在加载代理…'
      : status === 'error'
        ? '代理加载失败，请刷新重试'
        : missingEndpoint
          ? '代理池里没有这条'
          : !choices.length
            ? '还没有代理'
            : !rows.length
              ? '没有匹配的代理，试试其他关键词'
              : ''

  function updateQuery(text: string, input: typeof source = 'typed') {
    setQuery(text)
    setSource(input)
    setCursor(undefined)
    if (scroll.current) scroll.current.scrollTop = 0
  }

  function move(step: number) {
    const from = active === -1 && step < 0 ? items.length : active
    for (let index = from + step; items[index]; index += step) {
      if (items[index].reason) continue
      setCursor(items[index].id)
      return
    }
  }

  function option(index: number, className?: string) {
    const item = items[index]
    return {
      id: `${listId}-${index}`,
      role: 'option',
      'aria-selected': multiple
        ? multiple.selected.has(item.id)
        : value === item.id,
      'aria-disabled': !!item.reason,
      'aria-posinset': index + 1,
      'aria-setsize': items.length,
      className: cn(
        'flex min-h-11 items-center gap-2 rounded-md px-2 text-sm',
        item.reason
          ? 'cursor-not-allowed text-muted-foreground'
          : 'cursor-pointer hover:bg-accent',
        index === active &&
          'bg-accent text-accent-foreground ring-1 ring-ring/50 ring-inset',
        className
      ),
      onMouseDown: (event: React.MouseEvent) => event.preventDefault(),
      onClick: () => {
        if (!item.reason) onChange(item.id)
      },
    }
  }

  return (
    <>
      <div className='relative mx-3 mt-3 mb-2 shrink-0'>
        <Search
          aria-hidden
          className='pointer-events-none absolute start-3 top-1/2 size-4 -translate-y-1/2 text-muted-foreground'
        />
        <Input
          ref={search}
          role='combobox'
          aria-label='搜索代理'
          aria-expanded
          aria-autocomplete='list'
          aria-controls={listId}
          aria-activedescendant={
            active >= 0 ? `${listId}-${active}` : undefined
          }
          className='h-11 ps-9'
          placeholder='搜名称、地址、端口、地区或出口 IP'
          value={query}
          onPaste={(e) => {
            const address = proxySearchEndpoint(
              e.clipboardData.getData('text/plain')
            )
            if (!address) return
            e.preventDefault()
            updateQuery(address, 'paste')
          }}
          onChange={(e) => updateQuery(e.target.value)}
          onKeyDown={(e) => {
            if (e.nativeEvent.isComposing || e.keyCode === 229) return
            if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
              e.preventDefault()
              move(e.key === 'ArrowDown' ? 1 : -1)
            }
            if (e.key === 'Enter') {
              e.preventDefault()
              if (active >= 0) onChange(items[active].id)
            }
          }}
        />
      </div>
      {onRetry && (
        <div className='mx-3 flex shrink-0 items-center justify-between gap-2 text-xs text-muted-foreground'>
          <span role='status'>部分 Gemini 名额仍未知</span>
          <Button
            type='button'
            variant='outline'
            className='min-h-11 shrink-0'
            onMouseDown={(event) => event.preventDefault()}
            onClick={() => {
              search.current?.focus({ preventScroll: true })
              onRetry()
            }}
          >
            重新读取
          </Button>
        </div>
      )}
      {multiple && (
        <Button
          type='button'
          variant='outline'
          className='mx-3 min-h-11 shrink-0'
          disabled={!selectable.length}
          onClick={() => multiple.onToggleAll(selectable, !allChecked)}
        >
          {allChecked ? '取消' : '勾选'}全部 {selectable.length} 个
          {query.trim() ? '搜索结果' : '节点'}
        </Button>
      )}
      <div
        id={listId}
        role='listbox'
        aria-multiselectable={multiple ? true : undefined}
        aria-label='代理选项'
        className='flex min-h-0 flex-col px-1.5 pb-1.5'
      >
        {!!actions.length && (
          <div role='group' aria-label='出口方式' className='shrink-0'>
            {actions.map((action, index) => (
              <div key={action.id} {...option(index)}>
                <span className='min-w-0 flex-1 truncate font-medium'>
                  {action.label}
                </span>
                {action.reason && (
                  <span className='text-end text-xs'>{action.reason}</span>
                )}
                {action.id === value && (
                  <Check aria-hidden className='size-4 shrink-0' />
                )}
              </div>
            ))}
          </div>
        )}
        <div className='mt-1 flex shrink-0 justify-between border-t px-2 py-2 text-xs text-muted-foreground'>
          <span>代理池</span>
          <span aria-live='polite'>{rows.length} 条</span>
        </div>
        <div
          ref={scroll}
          className='min-h-0 overflow-y-auto overscroll-contain md:max-h-90'
        >
          <div className='relative' style={{ height: virtual.getTotalSize() }}>
            {virtual.getVirtualItems().map(({ index, start, size }) => {
              const p = rows[index]
              const Mark = multiple?.selected.has(p.id) ? SquareCheck : Square
              return (
                <div
                  key={p.id}
                  {...option(
                    index + actions.length,
                    'absolute inset-x-0 top-0 justify-between'
                  )}
                  title={p.description ?? `${p.name} · ${p.detail}`}
                  style={{
                    height: size,
                    transform: `translateY(${start}px)`,
                  }}
                >
                  {multiple && <Mark aria-hidden className='size-4 shrink-0' />}
                  <div className='grid min-w-0 flex-1 gap-1'>
                    <div className='flex items-center gap-2'>
                      {p.id === value && (
                        <Check aria-hidden className='size-4 shrink-0' />
                      )}
                      <span className='truncate font-medium'>{p.name}</span>
                      <span className='max-w-[48%] shrink-0 truncate text-xs text-muted-foreground'>
                        {p.region}
                      </span>
                    </div>
                    <div className='flex items-center gap-2 text-xs text-muted-foreground'>
                      <span className='truncate'>{p.detail}</span>
                      <span className='shrink-0 tabular-nums'>
                        {p.row.latency_ms == null
                          ? '— ms'
                          : `${p.row.latency_ms} ms`}
                      </span>
                      <Health status={p.status} />
                    </div>
                  </div>
                  <span className='max-w-[46%] shrink-0 text-end text-xs font-medium tabular-nums'>
                    {multiple && p.remaining === 0
                      ? '名额已满'
                      : p.reason === p.status
                        ? '不可选'
                        : p.capacity}
                    {p.reason &&
                      p.remaining === undefined &&
                      p.reason !== '名额未知' && (
                        <span className='block text-muted-foreground'>
                          名额未知
                        </span>
                      )}
                    {p.reason && p.remaining != null && (
                      <span className='block text-muted-foreground'>
                        余 {p.remaining} 个
                      </span>
                    )}
                  </span>
                </div>
              )
            })}
          </div>
        </div>
      </div>
      {message && (
        <div
          role='status'
          className='px-4 py-5 text-center text-sm text-muted-foreground'
        >
          {message}
          {(!choices.length || missingEndpoint) &&
            status !== 'pending' &&
            status !== 'error' && (
              <Link
                className='ms-3 inline-flex min-h-11 items-center text-select-fg underline'
                to='/proxies'
              >
                去代理页添加
              </Link>
            )}
        </div>
      )}
    </>
  )
}

export function ProxySheetContent({
  open,
  label,
  children,
}: {
  open: boolean
  label: string
  children: React.ReactNode
}) {
  const sheet = useRef<HTMLDivElement>(null)
  useEffect(() => {
    const viewport = window.visualViewport
    const el = sheet.current
    if (!open || !viewport || !el) return
    const fit = () => {
      const bottom = Math.max(
        0,
        window.innerHeight - viewport.offsetTop - viewport.height
      )
      el.style.bottom = `${bottom}px`
      el.style.maxHeight = `${Math.min(window.innerHeight * 0.85, viewport.height)}px`
    }
    fit()
    viewport.addEventListener('resize', fit)
    viewport.addEventListener('scroll', fit)
    return () => {
      viewport.removeEventListener('resize', fit)
      viewport.removeEventListener('scroll', fit)
    }
  }, [open])
  return (
    <SheetContent
      ref={sheet}
      side='bottom'
      aria-describedby={undefined}
      className='max-h-[85dvh] gap-0 rounded-t-xl [&>button.absolute]:end-1 [&>button.absolute]:top-1 [&>button.absolute]:m-0 [&>button.absolute]:grid [&>button.absolute]:size-11 [&>button.absolute]:place-items-center'
    >
      <SheetTitle className='px-4 pt-4 text-sm'>{label}</SheetTitle>
      {children}
    </SheetContent>
  )
}

export function ProxySelect(props: Props) {
  const { value, choices, status, label, disabled } = props
  const mobile = useIsMobile()
  const summaryId = useId()
  const [open, setOpen] = useState(false)
  const chosen = choices.find((p) => p.id === value)
  const selected = chosen && proxySummary(chosen)
  const fallback =
    status === 'pending'
      ? '正在加载代理…'
      : status === 'error'
        ? '代理加载失败'
        : '已满或不可用，请重新选择'
  const actions =
    status === 'pending' || status === 'error'
      ? props.actions.map((a) =>
          a.id === PROXY_RANDOM ? { ...a, reason: fallback } : a
        )
      : props.actions
  const action = actions.find((a) => a.id === value)
  const trigger = (
    <button
      type='button'
      id={props.id}
      aria-label={label}
      aria-describedby={summaryId}
      aria-disabled={disabled}
      aria-invalid={
        !!chosen?.reason ||
        !!action?.reason ||
        (!chosen && !action && status !== 'pending')
      }
      className={cn(
        'flex min-h-11 w-full min-w-0 items-center gap-2 rounded-md border border-input bg-background px-3 py-2 text-start text-sm shadow-xs hover:bg-accent focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none aria-disabled:opacity-50',
        props.className
      )}
      title={selected?.name}
    >
      {selected ? (
        <span id={summaryId} className='grid min-w-0 flex-1 gap-0.5'>
          <span className='truncate font-medium max-md:wrap-anywhere max-md:whitespace-normal'>
            {selected.name}
          </span>
          <span className='flex flex-wrap items-center gap-x-2 text-xs text-muted-foreground'>
            {selected.detail === chosen?.id && (
              <span className='truncate'>{selected.detail}</span>
            )}
            <span>{selected.region}</span>
            <Health status={selected.status} />
            {chosen?.reason &&
              chosen.remaining === undefined &&
              selected.capacity !== '名额未知' && <span>名额未知</span>}
            {selected.status !== selected.capacity && (
              <span>{selected.capacity}</span>
            )}
          </span>
        </span>
      ) : (
        <span id={summaryId} className='min-w-0 flex-1'>
          {action?.label ?? fallback}
          {action?.reason && (
            <span className='ms-2 text-xs text-muted-foreground'>
              {action.reason}
            </span>
          )}
        </span>
      )}
      <ChevronsUpDown
        className='size-4 shrink-0 text-muted-foreground'
        aria-hidden
      />
    </button>
  )
  const menu = (
    <ProxyMenu
      {...props}
      actions={actions}
      onChange={(next) => {
        setOpen(false)
        if (next !== value && !disabled) props.onChange(next)
      }}
    />
  )
  const control = {
    open,
    onOpenChange: (next: boolean) => setOpen(next && !disabled),
  }
  if (mobile)
    return (
      <Sheet {...control}>
        <SheetTrigger asChild>{trigger}</SheetTrigger>
        <ProxySheetContent open={open} label={label}>
          {menu}
        </ProxySheetContent>
      </Sheet>
    )
  return (
    <Popover modal {...control}>
      <PopoverTrigger asChild>{trigger}</PopoverTrigger>
      <PopoverContent
        align='start'
        aria-label={label}
        collisionPadding={12}
        className='flex max-h-[min(32rem,var(--radix-popover-content-available-height,32rem))] w-[clamp(27rem,var(--radix-popover-trigger-width,27rem),34rem)] max-w-[calc(100vw-1.5rem)] flex-col overflow-hidden p-0 motion-reduce:animate-none'
      >
        {menu}
      </PopoverContent>
    </Popover>
  )
}
