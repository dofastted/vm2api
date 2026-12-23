import { storedUser } from '@/lib/session'
import type { SupplierFilterValue } from '@/features/afo/types'
import { VM_PLATFORMS } from './vm-platform'
import { VM_STATES, type VmZoneFilter } from './vm-rack-model'
import { VM_SORTS } from './vm-sort-options'
import type { VmKindFilter, VmSortKey } from './vm-table'

/** 简明巡检 / 详细运维。两种模式共用同一份筛选、搜索和勾选。 */
export const VM_LIST_MODES = ['brief', 'detail'] as const
export type VmListMode = (typeof VM_LIST_MODES)[number]

export type VmTableSort = { key: string; dir: 1 | -1 }

/**
 * 离开虚拟机列表页时的视图状态。同一个标签页里再回到本页——槽位详情的「列表」、
 * 浏览器后退——模式、筛选、搜索、页码、排序和滚动位置都还是离开时的样子。
 *
 * 平台由网址决定，这里的 `kind` 只用来判断页码和滚动位置还算不算数。
 *
 * 整份放 sessionStorage，跟着标签页走。筛选和排序另存一份到 localStorage，新开标签页时
 * 沿用上次的选择；搜索词、页码和滚动位置不跨标签页。键名带当前登录用户，换人登录读不到
 * 上一个人的内容。
 */
export type ListViewFilters = {
  mode: VmListMode
  q: string
  filter: VmZoneFilter
  kind: VmKindFilter
  supplierFilter: SupplierFilterValue
  page: number
  sort: VmSortKey
  dir: 'asc' | 'desc'
  /** 详细表格的排序列，靠前的优先。 */
  tableSort: VmTableSort[]
}

export type ListViewState = ListViewFilters & {
  /** 离开页面那一刻的滚动位置：简明巡检是整页的，详细运维是表格里的。 */
  scrollY: number
}

const BASE_KEY = 'kin.vm.list-view-state'

function viewKey(): string {
  const name = (storedUser() || '').trim()
  return name ? `${BASE_KEY}:${name}` : BASE_KEY
}

const ZONE_FILTERS: readonly string[] = [
  'all',
  'focus',
  'available',
  'unavailable',
  ...Object.keys(VM_STATES),
]
const KINDS: readonly string[] = ['all', ...VM_PLATFORMS]
const SORTS: readonly string[] = VM_SORTS.map(([key]) => key)

const oneOf = <T extends string>(
  allowed: readonly string[],
  value: unknown
): T | null =>
  typeof value === 'string' && allowed.includes(value) ? (value as T) : null

/** 旧版本只存一列（单个对象），按一列的数组读。 */
function parseTableSort(raw: unknown): VmTableSort[] {
  const out: VmTableSort[] = []
  for (const entry of Array.isArray(raw) ? raw : [raw]) {
    const { key, dir } = (entry ?? {}) as Partial<VmTableSort>
    if (typeof key !== 'string' || (dir !== 1 && dir !== -1)) continue
    if (!out.some((sort) => sort.key === key)) out.push({ key, dir })
  }
  return out
}

/** 把存储里的原文还原成视图状态；缺项或类型不对的按默认值算，整份读不懂返回 null。 */
export function parseListViewState(raw: string | null): ListViewState | null {
  if (!raw) return null
  let parsed: unknown
  try {
    parsed = JSON.parse(raw)
  } catch {
    return null
  }
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed))
    return null
  const o = parsed as Record<string, unknown>
  const text = (value: unknown) => (typeof value === 'string' ? value : null)
  const positive = (value: unknown, integer: boolean) =>
    typeof value === 'number' &&
    Number.isFinite(value) &&
    value > 0 &&
    (!integer || Number.isInteger(value))
  return {
    mode: oneOf<VmListMode>(VM_LIST_MODES, o.mode) ?? 'brief',
    q: text(o.q) ?? '',
    filter: oneOf<VmZoneFilter>(ZONE_FILTERS, o.filter) ?? 'all',
    kind: oneOf<VmKindFilter>(KINDS, o.kind) ?? 'all',
    supplierFilter: text(o.supplierFilter) ?? 'all',
    page: positive(o.page, true) ? (o.page as number) : 1,
    sort: oneOf<VmSortKey>(SORTS, o.sort) ?? 'slot',
    dir: o.dir === 'desc' ? 'desc' : 'asc',
    tableSort: parseTableSort(o.tableSort),
    scrollY: positive(o.scrollY, false) ? (o.scrollY as number) : 0,
  }
}

/**
 * 读上次离开本页时留下的视图状态；没有、读不懂或浏览器不让读，都返回 null。
 * 这次打开的平台或模式和离开时不同，列表就不是同一份，从第一页顶部看起，其余筛选照旧。
 */
export function readListViewState(
  kind: VmKindFilter,
  mode: VmListMode
): ListViewState | null {
  try {
    const saved =
      parseListViewState(window.sessionStorage.getItem(viewKey())) ??
      parseListViewState(window.localStorage?.getItem(viewKey()) ?? null)
    return !saved || (saved.kind === kind && saved.mode === mode)
      ? saved
      : { ...saved, kind, mode, page: 1, scrollY: 0 }
  } catch {
    // 隐私模式 / 禁用了存储：这次不恢复，页面照常可用
    return null
  }
}

function writeListViewState(view: ListViewState) {
  try {
    window.sessionStorage.setItem(viewKey(), JSON.stringify(view))
  } catch {
    // 写不进去只影响下次回到本页时的恢复
  }
}

/** 每次改了筛选或排序就存，刷新和新开标签页都能接着用。 */
export function rememberListView(view: ListViewFilters) {
  writeListViewState({ ...view, scrollY: 0 })
  const { filter, supplierFilter, sort, dir, tableSort } = view
  try {
    window.localStorage.setItem(
      viewKey(),
      JSON.stringify({ filter, supplierFilter, sort, dir, tableSort })
    )
  } catch {
    // 写不进去时只在本标签页内记住
  }
}

/**
 * 记住列表滚到了哪里，页面卸载时连同筛选一起留下。给 `useEffect` 当副作用用：
 *
 *     useEffect(() => trackListViewScroll(() => viewRef.current), [])
 *
 * 滚动位置要边滚边记。卸载的时候本页内容已经从文档里拿掉、新页面还没撑开，那时再去读
 * `window.scrollY`，读到的是被夹小之后的位置。
 *
 * 简明巡检是整页滚动，详细运维是表格自己滚动。元素的滚动事件不冒泡，所以在捕获阶段听；
 * 换过模式之后还没滚动的，按顶部算。
 */
export function trackListViewScroll(view: () => ListViewFilters): () => void {
  if (typeof window === 'undefined') return () => {}
  let last = { mode: view().mode, y: window.scrollY }
  const remember = (event?: Event) => {
    const el = event?.target as Partial<HTMLElement> | null | undefined
    // 整页滚动的事件来自 document，它没有 hasAttribute；抽屉和菜单里的滚动不算。
    const inside = typeof el?.hasAttribute === 'function'
    if (inside && !el?.hasAttribute?.('data-vm-table')) return
    const y = inside ? el?.scrollTop : window.scrollY
    last = { mode: view().mode, y: y ?? 0 }
  }
  const options = { passive: true, capture: true }
  window.addEventListener('scroll', remember, options)
  return () => {
    window.removeEventListener('scroll', remember, options)
    const now = view()
    writeListViewState({ ...now, scrollY: last.mode === now.mode ? last.y : 0 })
  }
}

type ShortcutEvent = Pick<
  KeyboardEvent,
  | 'key'
  | 'altKey'
  | 'ctrlKey'
  | 'metaKey'
  | 'repeat'
  | 'isComposing'
  | 'defaultPrevented'
> & { target: unknown }

// 下拉框获得焦点后按字母是在选选项，也算正在输入。
const TYPING =
  '[role="combobox"], input, textarea, select, [contenteditable]:not([contenteditable="false"])'
const OVERLAY =
  '[role="dialog"], [role="alertdialog"], [role="menu"], [role="listbox"]'

/** 列表页的单键快捷键：`/` 搜索，`V` 换模式，`T` 换主题。正在输入，或有弹窗、菜单、抽屉开着时不响应。 */
export function listShortcut(
  event: ShortcutEvent,
  root: Pick<Document, 'querySelector'>
): 'search' | 'mode' | 'theme' | null {
  if (
    event.altKey ||
    event.ctrlKey ||
    event.metaKey ||
    event.repeat ||
    event.isComposing ||
    event.defaultPrevented
  )
    return null
  const action =
    event.key === '/'
      ? 'search'
      : event.key.toLowerCase() === 'v'
        ? 'mode'
        : event.key.toLowerCase() === 't'
          ? 'theme'
          : null
  if (!action) return null
  const target = event.target as Partial<Element> | null
  if (target?.closest?.(TYPING) || root.querySelector(OVERLAY)) return null
  return action
}
