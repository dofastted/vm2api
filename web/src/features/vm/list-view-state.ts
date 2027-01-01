import { storedUser } from '@/lib/session'
import type { SupplierFilterValue } from '@/features/afo/types'
import { VM_PLATFORMS } from './vm-platform'
import { VM_STATES, type VmZoneFilter } from './vm-rack-model'
import { VM_SORTS } from './vm-sort-options'
import type { VmKindFilter, VmSortKey } from './vm-table'

export const VM_LIST_MODES = ['brief', 'detail'] as const
export type VmListMode = (typeof VM_LIST_MODES)[number]

export type VmTableSort = { key: string; dir: 1 | -1 }

export type ListViewFilters = {
  mode: VmListMode
  q: string
  filter: VmZoneFilter
  kind: VmKindFilter
  supplierFilter: SupplierFilterValue
  page: number
  sort: VmSortKey
  dir: 'asc' | 'desc'
  tableSort: VmTableSort[]
}

export type ListViewState = ListViewFilters & {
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

function parseTableSort(raw: unknown): VmTableSort[] {
  const out: VmTableSort[] = []
  for (const entry of Array.isArray(raw) ? raw : [raw]) {
    const { key, dir } = (entry ?? {}) as Partial<VmTableSort>
    if (typeof key !== 'string' || (dir !== 1 && dir !== -1)) continue
    if (!out.some((sort) => sort.key === key)) out.push({ key, dir })
  }
  return out
}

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
    return null
  }
}

function writeListViewState(view: ListViewState) {
  try {
    window.sessionStorage.setItem(viewKey(), JSON.stringify(view))
  } catch {
    // ignore
  }
}

export function rememberListView(view: ListViewFilters) {
  writeListViewState({ ...view, scrollY: 0 })
  const { filter, supplierFilter, sort, dir, tableSort } = view
  try {
    window.localStorage.setItem(
      viewKey(),
      JSON.stringify({ filter, supplierFilter, sort, dir, tableSort })
    )
  } catch {
    // ignore
  }
}

export function trackListViewScroll(view: () => ListViewFilters): () => void {
  if (typeof window === 'undefined') return () => {}
  let last = { mode: view().mode, y: window.scrollY }
  const remember = (event?: Event) => {
    const el = event?.target as Partial<HTMLElement> | null | undefined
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

const TYPING =
  '[role="combobox"], input, textarea, select, [contenteditable]:not([contenteditable="false"])'
const OVERLAY =
  '[role="dialog"], [role="alertdialog"], [role="menu"], [role="listbox"]'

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
