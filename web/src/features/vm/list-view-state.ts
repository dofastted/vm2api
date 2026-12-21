import { storedUser } from '@/lib/session'
import type { SupplierFilterValue } from '@/features/afo/types'
import { ZONES, type VmZoneFilter } from './vm-rack-model'
import { VM_SORTS } from './vm-sort-options'
import type { VmKindFilter, VmSortKey } from './vm-table'

/**
 * 离开虚拟机列表页时的视图状态。同一个标签页里再回到本页——槽位详情的「虚拟机列表」、
 * 浏览器后退——筛选、搜索、排序和滚动位置都还是离开时的样子。
 *
 * 放 sessionStorage：跟着标签页走，关掉即清。键名带当前登录用户，换人登录读不到上一个人
 * 搜过的内容。
 */
export type ListViewFilters = {
  q: string
  filter: VmZoneFilter
  kind: VmKindFilter
  supplierFilter: SupplierFilterValue
  page: number
  sort: VmSortKey
  dir: 'asc' | 'desc'
  tableSort?: { key: string; dir: 1 | -1 }
}

export type ListViewState = ListViewFilters & {
  /** 离开页面那一刻的窗口滚动位置。 */
  scrollY: number
}

const BASE_KEY = 'kin.vm.list-view-state'

function listViewStateKey(user?: string | null): string {
  const name = (user || '').trim()
  return name ? `${BASE_KEY}:${name}` : BASE_KEY
}

const ZONE_FILTERS: readonly string[] = [
  'all',
  ...ZONES.map((zone) => zone.key),
]
const KINDS: readonly string[] = ['all', 'claude', 'gpt', 'gemini']
const SORTS: readonly string[] = VM_SORTS.map(([key]) => key)

const oneOf = <T extends string>(
  allowed: readonly string[],
  value: unknown
): T | null =>
  typeof value === 'string' && allowed.includes(value) ? (value as T) : null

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
  const column = o.tableSort as Partial<ListViewFilters['tableSort']> | null
  const text = (value: unknown) => (typeof value === 'string' ? value : null)
  const positive = (value: unknown, integer: boolean) =>
    typeof value === 'number' &&
    Number.isFinite(value) &&
    value > 0 &&
    (!integer || Number.isInteger(value))
  return {
    q: text(o.q) ?? '',
    filter: oneOf<VmZoneFilter>(ZONE_FILTERS, o.filter) ?? 'all',
    kind: oneOf<VmKindFilter>(KINDS, o.kind) ?? 'all',
    supplierFilter: text(o.supplierFilter) ?? 'all',
    page: positive(o.page, true) ? (o.page as number) : 1,
    sort: oneOf<VmSortKey>(SORTS, o.sort) ?? 'slot',
    dir: o.dir === 'desc' ? 'desc' : 'asc',
    ...(typeof column?.key === 'string' &&
    (column.dir === 1 || column.dir === -1)
      ? { tableSort: { key: column.key, dir: column.dir } }
      : {}),
    scrollY: positive(o.scrollY, false) ? (o.scrollY as number) : 0,
  }
}

/** 读上次离开本页时留下的视图状态；没有、读不懂或浏览器不让读，都返回 null。 */
export function readListViewState(): ListViewState | null {
  try {
    return parseListViewState(
      window.sessionStorage.getItem(listViewStateKey(storedUser()))
    )
  } catch {
    // 隐私模式 / 禁用了存储：这次不恢复，页面照常可用
    return null
  }
}

function writeListViewState(view: ListViewState) {
  try {
    window.sessionStorage.setItem(
      listViewStateKey(storedUser()),
      JSON.stringify(view)
    )
  } catch {
    // 写不进去只影响下次回到本页时的恢复
  }
}

/**
 * 记住窗口的滚动位置，页面卸载时连同筛选一起留下。给 `useEffect` 当副作用用：
 *
 *     useEffect(() => trackListViewScroll(() => viewRef.current), [])
 *
 * 滚动位置要边滚边记。卸载的时候本页内容已经从文档里拿掉、新页面还没撑开，那时再去读
 * `window.scrollY`，读到的是被夹小之后的位置。
 */
export function trackListViewScroll(view: () => ListViewFilters): () => void {
  if (typeof window === 'undefined') return () => {}
  const win = window
  let scrollY = win.scrollY
  const remember = () => {
    scrollY = win.scrollY
  }
  win.addEventListener('scroll', remember, { passive: true })
  return () => {
    win.removeEventListener('scroll', remember)
    writeListViewState({ ...view(), scrollY })
  }
}
