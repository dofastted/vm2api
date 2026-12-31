import { type ReactNode, useEffect, useMemo, useRef } from 'react'
import type { Vm, VmProxySnap } from '@/types/panel-vm'
import {
  ArrowDown,
  ArrowDownWideNarrow,
  ArrowUp,
  ArrowUpNarrowWide,
  Search,
  X,
} from 'lucide-react'
import { cn } from '@/lib/utils'
import { useIsMobile } from '@/hooks/use-mobile'
import {
  DEFAULT_VIRTUAL_WINDOW_RECT,
  LIST_VIRTUALIZE_THRESHOLD,
  useElementScrollMargin,
  useWindowVirtualizer,
} from '@/hooks/use-virtualizer'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import { Input } from '@/components/ui/input'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import type { GeminiSeats } from '@/features/import/gemini-operations'
import type { ProxyBatchSelection } from './proxy-batch-model'
import { proxyInGeminiFilter } from './proxy-gemini-seats'
import {
  consumeLocateRequest,
  PROXY_DESKTOP_ROW_HEIGHT,
  PROXY_MOBILE_ROW_HEIGHT,
  type ProxyHover,
  type ProxyLocateRequest,
} from './proxy-hover'
import {
  PROXY_ROW_GRID,
  PROXY_ROW_GRID_SELECT,
  AnthropicHeader,
  ProxyRow,
  type ProxyRowActions,
  type ProxyRowPending,
} from './proxy-row'
import {
  PROXY_HEALTH_LABEL,
  type ProxyFilter,
  type ProxySortKey,
  proxyInFilter,
} from './proxy-sort'

const SORT_LABEL: Record<ProxySortKey, string> = {
  status: '状态',
  latency: '延迟',
  seats: '已绑数',
  geo: '出口地区',
  host: '地址',
  label: '名称',
}

const SEAT_FILTERS: { key: ProxyFilter; label: string }[] = [
  { key: 'all', label: '全部' },
  { key: 'open', label: '有空位' },
  { key: 'full', label: '已满' },
]

/** 表头：可排序的列给按钮，其余只是标签。顺序与 `PROXY_ROW_GRID` 一一对应。 */
const COLUMNS: { label: string; sort?: ProxySortKey }[] = [
  { label: '节点', sort: 'host' },
  { label: '地区', sort: 'geo' },
  { label: '状态', sort: 'status' },
  { label: '延迟', sort: 'latency' },
  { label: 'Anthropic' },
  { label: '绑定名额 · 分开计算', sort: 'seats' },
  { label: '已绑账号' },
  { label: '操作' },
]

export function ProxyList({
  all,
  rows,
  vms,
  vmById,
  ownerOf,
  poolLimit,
  query,
  onQuery,
  filter,
  onFilter,
  regionText,
  onClearRegion,
  sortKey,
  sortDir,
  onSort,
  onSortKey,
  onSortDir,
  hover,
  dragVm,
  pending,
  actions,
  toolbarAction,
  batchBar,
  selection,
  gemini,
  geminiFilter,
  onGeminiFilter,
  locateRequest,
}: {
  /** 已排序全集，用于筛选计数。 */
  all: VmProxySnap[]
  /** 筛选 + 搜索后的可见行。 */
  rows: VmProxySnap[]
  vms: Vm[]
  vmById: Map<string, Vm>
  ownerOf: Map<string, VmProxySnap>
  poolLimit: number
  query: string
  onQuery: (next: string) => void
  filter: ProxyFilter
  onFilter: (next: ProxyFilter) => void
  /** 当前地区筛选的显示名；空串表示不限地区。 */
  regionText: string
  onClearRegion: () => void
  sortKey: ProxySortKey
  sortDir: 'asc' | 'desc'
  /** 点表头：同一列翻转方向，换列落到该列的自然方向。 */
  onSort: (key: ProxySortKey) => void
  onSortKey: (next: ProxySortKey) => void
  onSortDir: () => void
  hover: ProxyHover
  dragVm: string
  pending: ProxyRowPending
  actions: ProxyRowActions
  toolbarAction?: ReactNode
  batchBar?: ReactNode
  selection?: ProxyBatchSelection
  gemini?: GeminiSeats | null
  geminiFilter?: boolean
  onGeminiFilter?: (on: boolean) => void
  locateRequest?: ProxyLocateRequest | null
}) {
  const searchRef = useRef<HTMLInputElement>(null)
  const isMobile = useIsMobile()
  const healthFilter = !SEAT_FILTERS.some((f) => f.key === filter)
  const narrowed = !!query || filter !== 'all' || !!regionText
  const rowIds = useMemo(
    () => rows.map((p) => p.id || '').filter(Boolean),
    [rows]
  )
  const seatCounts = useMemo(() => {
    let open = 0
    let full = 0
    for (const p of all) {
      if (gemini && geminiFilter) {
        if (proxyInGeminiFilter(p, 'open', gemini)) open += 1
        if (proxyInGeminiFilter(p, 'full', gemini)) full += 1
      } else {
        if (proxyInFilter(p, 'open', poolLimit)) open += 1
        if (proxyInFilter(p, 'full', poolLimit)) full += 1
      }
    }
    return { all: all.length, open, full }
  }, [all, gemini, geminiFilter, poolLimit])
  const selectedVisibleCount = useMemo(
    () =>
      selection
        ? rowIds.filter((id) => selection.selectedIds.has(id)).length
        : 0,
    [selection, rowIds]
  )
  const allVisibleSelected =
    rowIds.length > 0 && selectedVisibleCount === rowIds.length
  const someVisibleSelected = selectedVisibleCount > 0 && !allVisibleSelected
  const virtualized = rows.length > LIST_VIRTUALIZE_THRESHOLD
  const handledLocateSeqRef = useRef(0)

  useEffect(() => {
    if (virtualized) return
    const index = consumeLocateRequest(locateRequest, rows, handledLocateSeqRef)
    if (index < 0 || !locateRequest) return
    const targetId = locateRequest.id
    const frame = requestAnimationFrame(() => {
      const el = document.getElementById(`proxy-row-${targetId}`)
      if (!el) return
      const reduce = window.matchMedia('(prefers-reduced-motion: reduce)')
      el.scrollIntoView({
        block: 'center',
        behavior: reduce.matches ? 'auto' : 'smooth',
      })
      hover.set(targetId)
    })
    return () => cancelAnimationFrame(frame)
  }, [locateRequest, rows, virtualized, hover])

  // `/` 聚焦搜索，和日志页、命令面板的习惯一致；输入框里按 `/` 不拦截。
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== '/' || e.metaKey || e.ctrlKey || e.altKey) return
      const el = e.target as HTMLElement | null
      if (el?.closest('input, textarea, select, [contenteditable="true"]')) {
        return
      }
      e.preventDefault()
      searchRef.current?.focus()
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [])

  return (
    <section
      aria-label='代理列表'
      className='@container/plist min-w-0 rounded-xl border bg-card'
    >
      <div className='flex flex-wrap items-center gap-2 border-b px-4 py-3'>
        <search className='relative min-w-[200px] flex-1'>
          <Search
            aria-hidden='true'
            className='pointer-events-none absolute top-1/2 left-2.5 size-4 -translate-y-1/2 text-muted-foreground'
          />
          <Input
            ref={searchRef}
            type='search'
            value={query}
            onChange={(e) => onQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Escape' && query) {
                e.preventDefault()
                onQuery('')
              }
            }}
            placeholder='按 IP / 出口 IP、地址、名称、槽位、国家或时区搜索'
            aria-label='按 IP 或关键词搜索代理节点'
            className='h-8 ps-8 pe-8 text-sm'
          />
          <kbd className='pointer-events-none absolute top-1/2 right-2 hidden -translate-y-1/2 rounded border bg-muted px-1 font-mono text-[10px] text-muted-foreground sm:block'>
            /
          </kbd>
        </search>

        {gemini && onGeminiFilter && (
          <Select
            value={geminiFilter ? 'gemini' : 'vm'}
            onValueChange={(v) => onGeminiFilter(v === 'gemini')}
          >
            <SelectTrigger size='sm' aria-label='按哪份名额筛选'>
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value='vm'>Claude / Codex</SelectItem>
              <SelectItem value='gemini'>Gemini</SelectItem>
            </SelectContent>
          </Select>
        )}
        <div
          role='group'
          aria-label='按槽位绑定筛选'
          className='flex items-center gap-0.5 rounded-lg bg-muted/60 p-0.5'
        >
          {SEAT_FILTERS.map((f) => {
            const n =
              f.key === 'all'
                ? seatCounts.all
                : f.key === 'open'
                  ? seatCounts.open
                  : seatCounts.full
            const on = filter === f.key
            return (
              <button
                key={f.key}
                type='button'
                aria-pressed={on}
                onClick={() => onFilter(f.key)}
                className={cn(
                  'inline-flex h-7 items-center gap-1 rounded-md px-2 text-xs transition-colors',
                  on
                    ? 'bg-background font-medium text-foreground shadow-sm'
                    : 'text-muted-foreground hover:text-foreground'
                )}
              >
                {f.label}
                <span className='tabular-nums opacity-70'>{n}</span>
              </button>
            )
          })}
        </div>

        {healthFilter ? (
          <ClearChip
            label={
              PROXY_HEALTH_LABEL[filter as keyof typeof PROXY_HEALTH_LABEL]
            }
            onClear={() => onFilter('all')}
          />
        ) : null}
        {regionText ? (
          <ClearChip label={regionText} onClear={onClearRegion} />
        ) : null}

        {toolbarAction}

        {/* 名称和地址共用节点列，宽屏也需要完整的排序菜单。 */}
        <div className='ms-auto flex items-center gap-1'>
          <Select
            value={sortKey}
            onValueChange={(v) => onSortKey(v as ProxySortKey)}
          >
            <SelectTrigger
              className='h-8 w-[112px] text-xs'
              aria-label='排序字段'
            >
              <SelectValue />
            </SelectTrigger>
            <SelectContent align='end'>
              {(Object.keys(SORT_LABEL) as ProxySortKey[]).map((k) => (
                <SelectItem key={k} value={k}>
                  按{SORT_LABEL[k]}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
          <Tooltip>
            <TooltipTrigger asChild>
              <Button
                size='icon'
                variant='outline'
                className='size-8'
                onClick={onSortDir}
                aria-label={
                  sortDir === 'asc'
                    ? '当前升序，切换为降序'
                    : '当前降序，切换为升序'
                }
              >
                {sortDir === 'asc' ? (
                  <ArrowUpNarrowWide aria-hidden='true' />
                ) : (
                  <ArrowDownWideNarrow aria-hidden='true' />
                )}
              </Button>
            </TooltipTrigger>
            <TooltipContent>
              {sortDir === 'asc'
                ? '当前升序（点切降序）'
                : '当前降序（点切升序）'}
            </TooltipContent>
          </Tooltip>
        </div>
      </div>

      {batchBar}

      {rows.length ? (
        <div role='table' aria-label='代理列表' aria-rowcount={rows.length + 1}>
          <div role='rowgroup'>
            <div
              role='row'
              aria-rowindex={1}
              className={cn(
                'hidden border-b bg-muted/30 px-4 py-1 text-[11px] font-medium text-muted-foreground',
                selection ? PROXY_ROW_GRID_SELECT : PROXY_ROW_GRID
              )}
            >
              {selection ? (
                <div
                  role='columnheader'
                  className='flex items-center justify-center'
                >
                  <Checkbox
                    aria-label='全选当前列表代理'
                    className='data-[state=indeterminate]:border-primary data-[state=indeterminate]:bg-primary/20 data-[state=indeterminate]:text-primary'
                    checked={
                      allVisibleSelected
                        ? true
                        : someVisibleSelected
                          ? 'indeterminate'
                          : false
                    }
                    disabled={rowIds.length === 0}
                    onCheckedChange={() =>
                      selection.onToggleMany?.(rowIds, !allVisibleSelected)
                    }
                  />
                </div>
              ) : null}
              {COLUMNS.map((c) =>
                c.sort ? (
                  <div
                    key={c.label}
                    role='columnheader'
                    aria-sort={
                      sortKey === c.sort
                        ? sortDir === 'asc'
                          ? 'ascending'
                          : 'descending'
                        : 'none'
                    }
                    className={c.sort === 'host' ? 'ms-[18px]' : undefined}
                  >
                    <SortHeader
                      label={c.label}
                      active={sortKey === c.sort}
                      dir={sortDir}
                      // 行首有展开箭头，表头文字对齐到名称上。
                      onClick={() => onSort(c.sort as ProxySortKey)}
                    />
                  </div>
                ) : c.label === 'Anthropic' ? (
                  <span key={c.label} role='columnheader'>
                    <AnthropicHeader label={c.label} />
                  </span>
                ) : (
                  <span
                    key={c.label}
                    role='columnheader'
                    className={cn(c.label === '操作' && 'sr-only')}
                  >
                    {c.label}
                  </span>
                )
              )}
            </div>
          </div>
          {virtualized ? (
            <ProxyVirtualRows
              rows={rows}
              rowHeight={
                isMobile ? PROXY_MOBILE_ROW_HEIGHT : PROXY_DESKTOP_ROW_HEIGHT
              }
              locateRequest={locateRequest}
              handledLocateSeqRef={handledLocateSeqRef}
              hover={hover}
              render={(p, index, measure) => (
                <ProxyRow
                  gemini={gemini}
                  key={p.id}
                  proxy={p}
                  vms={vms}
                  vmById={vmById}
                  ownerOf={ownerOf}
                  poolLimit={poolLimit}
                  hover={hover}
                  dragVm={dragVm}
                  pending={pending}
                  actions={actions}
                  rowRef={measure}
                  dataIndex={index}
                  rowIndex={index + 2}
                  selected={
                    selection
                      ? selection.selectedIds.has(p.id || '')
                      : undefined
                  }
                  onToggleSelect={selection?.onToggle}
                />
              )}
            />
          ) : (
            <ul role='rowgroup' className='divide-y divide-border/60'>
              {rows.map((p, index) => (
                <ProxyRow
                  gemini={gemini}
                  key={p.id}
                  proxy={p}
                  vms={vms}
                  vmById={vmById}
                  ownerOf={ownerOf}
                  poolLimit={poolLimit}
                  hover={hover}
                  dragVm={dragVm}
                  pending={pending}
                  actions={actions}
                  rowIndex={index + 2}
                  selected={
                    selection
                      ? selection.selectedIds.has(p.id || '')
                      : undefined
                  }
                  onToggleSelect={selection?.onToggle}
                />
              ))}
            </ul>
          )}
        </div>
      ) : (
        <div className='flex flex-col items-center gap-3 px-6 py-16 text-center'>
          <p className='text-sm text-muted-foreground'>
            {all.length
              ? '没有符合条件的代理。'
              : '还没有代理。点右上角「添加代理」粘贴 SOCKS5 行导入，或添加本地代理。'}
          </p>
          {all.length && narrowed ? (
            <Button
              size='sm'
              variant='outline'
              onClick={() => {
                onQuery('')
                onFilter('all')
                onClearRegion()
              }}
            >
              清除筛选
            </Button>
          ) : null}
        </div>
      )}

      <p className='border-t px-4 py-2 text-[11px] text-muted-foreground'>
        {rows.length === all.length
          ? `${all.length} 条`
          : `显示 ${rows.length} / ${all.length} 条`}
        。账密不在列表里回显，「复制」按需取回并直接写入剪贴板。
      </p>
    </section>
  )
}

function ProxyVirtualRows({
  rows,
  rowHeight,
  locateRequest,
  handledLocateSeqRef,
  hover,
  render,
}: {
  rows: VmProxySnap[]
  rowHeight: number
  locateRequest?: ProxyLocateRequest | null
  handledLocateSeqRef: { current: number }
  hover: ProxyHover
  render: (
    proxy: VmProxySnap,
    index: number,
    measure: (el: HTMLLIElement | null) => void
  ) => ReactNode
}) {
  const listRef = useRef<HTMLUListElement>(null)
  const scrollMargin = useElementScrollMargin(listRef, true)
  const virtualizer = useWindowVirtualizer<HTMLLIElement>({
    count: rows.length,
    estimateSize: () => rowHeight,
    getItemKey: (index) => rows[index]?.id || index,
    overscan: 8,
    scrollMargin,
    initialRect: DEFAULT_VIRTUAL_WINDOW_RECT,
  })
  const virtualizerRef = useRef(virtualizer)
  virtualizerRef.current = virtualizer

  useEffect(() => {
    const index = consumeLocateRequest(locateRequest, rows, handledLocateSeqRef)
    if (index < 0 || !locateRequest) return
    const targetId = locateRequest.id
    const frame = requestAnimationFrame(() => {
      const reduce =
        typeof window !== 'undefined' &&
        window.matchMedia('(prefers-reduced-motion: reduce)').matches
      virtualizerRef.current.scrollToIndex(index, {
        align: 'center',
        behavior: reduce ? 'auto' : 'smooth',
      })
      hover.set(targetId)
    })
    return () => cancelAnimationFrame(frame)
  }, [locateRequest, rows, handledLocateSeqRef, hover])

  const items = virtualizer.getVirtualItems()
  const total = virtualizer.getTotalSize()
  const first = items[0]
  const last = items[items.length - 1]
  const before = first ? Math.max(0, first.start - scrollMargin) : 0
  const after = last ? Math.max(0, total - (last.end - scrollMargin)) : total

  return (
    <ul ref={listRef} role='rowgroup' className='divide-y divide-border/60'>
      {before > 0 ? (
        <li
          aria-hidden='true'
          role='presentation'
          className='!border-0'
          style={{ height: before }}
        />
      ) : null}
      {items.map((item) => {
        const proxy = rows[item.index]
        return proxy
          ? render(
              proxy,
              item.index,
              virtualizer.measureElement as (el: HTMLLIElement | null) => void
            )
          : null
      })}
      {after > 0 ? (
        <li
          aria-hidden='true'
          role='presentation'
          className='!border-0'
          style={{ height: after }}
        />
      ) : null}
    </ul>
  )
}

function ClearChip({ label, onClear }: { label: string; onClear: () => void }) {
  return (
    <button
      type='button'
      onClick={onClear}
      className='relative inline-flex h-7 items-center gap-1 rounded-md bg-primary/10 px-2 text-xs font-medium text-primary transition-colors hover:bg-primary/15 pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:size-full pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2'
      aria-label={`清除筛选：${label}`}
    >
      {label}
      <X className='size-3' aria-hidden='true' />
    </button>
  )
}

function SortHeader({
  label,
  active,
  dir,
  className,
  onClick,
}: {
  label: string
  active: boolean
  dir: 'asc' | 'desc'
  className?: string
  onClick: () => void
}) {
  const Arrow = dir === 'asc' ? ArrowUp : ArrowDown
  return (
    <button
      type='button'
      onClick={onClick}
      aria-label={
        active
          ? `按${label}排序，当前${dir === 'asc' ? '升序' : '降序'}，点击翻转`
          : `按${label}排序`
      }
      className={cn(
        'group relative -mx-1 inline-flex h-6 w-fit items-center gap-1 rounded px-1 text-start transition-colors hover:text-foreground pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:size-full pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2',
        active && 'text-foreground',
        className
      )}
    >
      {label}
      <Arrow
        aria-hidden='true'
        className={cn(
          'size-3 transition-opacity',
          active ? 'opacity-100' : 'opacity-0 group-hover:opacity-50'
        )}
      />
    </button>
  )
}
