import { storedUser } from '@/lib/session'
import type { SupplierFilterValue } from '@/features/afo/types'
import { VM_PLATFORMS, type VmPlatform } from './vm-platform'
import { VM_STATES, ZONES, type VmZoneFilter } from './vm-rack-model'
import { VM_SORTS } from './vm-sort-options'
import type { VmKindFilter, VmSortKey } from './vm-table'

/**
 * 离开虚拟机列表页时的视图状态。`/vm` 页面只在「回来」时接着用：浏览器后退/前进回到了
 * 离开时的那个历史条目，或者从槽位详情页点「列表」——前提是那个详情页是从列表点进去的。
 * 后退/前进有两条判据，对上一条就算：离开的那一条的键，或者离开以后浏览器确实后退/前进过
 * 并且落在列表上（地址栏改 hash 进来的列表没有条目键，只能靠后者）。
 * 这时筛选、搜索、页码、排序和滚动位置都还是离开时的样子。从导航栏、其它页面的链接
 * 重新进来，或者刷新本页，看到的是初始视图：上次的筛选不该让新进的页面找不到刚建的槽。
 * 三个平台弹窗各存一份，和主列表互不影响；弹窗不是路由页面，关了再开照旧接着上次的视图。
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
  /**
   * 离开时所在的历史条目。路由器给每个条目一个键，写在 `history.state` 里，推入新页面就
   * 换一个；后退/前进回到同一个键才算回来。平台弹窗恒为空串。
   */
  entryKey: string
  /**
   * 离开列表去的那一条。从列表点进槽位详情页时详情页就开在这一条上，它的「列表」才算
   * 回来；在详情页里切换节点后，是切过去的那一条。平台弹窗恒为空串。
   */
  detailKey: string
}

/** 路由器的历史里本模块用得到的那一点；传 `router.history`。 */
export type ListHistory = {
  location: { pathname: string; state?: { __TSR_key?: string } | null }
  subscribe: (
    listener: (event: {
      location: ListHistory['location']
      /** 这次导航是路由器推入/替换的，还是浏览器后退/前进；旧一点的历史实现不带。 */
      action?:
        | { type: 'PUSH' | 'REPLACE' | 'FORWARD' | 'BACK' }
        | { type: 'GO'; index: number }
    }) => void
  ) => () => void
}

const BASE_KEY = 'kin.vm.list-view-state'

function viewKey(platform?: VmPlatform): string {
  const base = platform ? `${BASE_KEY}.${platform}` : BASE_KEY
  const name = (storedUser() || '').trim()
  return name ? `${base}:${name}` : base
}

/** 历史条目的键；读不到算空串。 */
function entryKeyOf(state: unknown): string {
  const { __TSR_key, key } = (state ?? {}) as {
    __TSR_key?: unknown
    key?: unknown
  }
  if (typeof __TSR_key === 'string') return __TSR_key
  return typeof key === 'string' ? key : ''
}

/** 当前历史条目的键。 */
function currentEntryKey(): string {
  return entryKeyOf(window.history?.state)
}

const ZONE_FILTERS: readonly string[] = [
  'all',
  ...ZONES.map((zone) => zone.key),
  ...Object.keys(VM_STATES),
]
const KINDS: readonly string[] = ['all', ...VM_PLATFORMS]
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
    entryKey: text(o.entryKey) ?? '',
    detailKey: text(o.detailKey) ?? '',
  }
}

// 详情页的「列表」是个普通链接，推入的是新条目，键对不上，只能靠这个标记认；
// 列表页挂载时读一次就清（见 consumeListViewState），所以一次点击至多让一次进入算作回来。
let returnViaLink = false
// 当前这串详情页（含在里面切换过的节点）是从槽位列表点进来的；每回到详情页重新判断。
let detailFromList = false
// 离开列表以后浏览器后退/前进过、并且落在列表上：这次进列表是回到离开的那一条。
// 为什么不能只认条目键：地址栏改 hash 进来的列表，那一条没有路由器的键——库里每次读都
// 现编一个，存下的和回来时读到的对不上。
let returnViaPop = false
let stopWatching: (() => void) | undefined

/** 存下的视图被用掉了（恢复过一次，或者列表重新挂载）：不再盯着，标记作废。 */
function stopWatchingForReturn(): void {
  returnViaPop = false
  stopWatching?.()
  stopWatching = undefined
}

/**
 * 离开列表后盯着历史，直到存下的视图被用掉或列表重新挂载（见 consumeListViewState）。
 *
 * 其间路由器推入一个新页面就不是回来；浏览器后退/前进落在列表上才算。地址栏里改 hash
 * 也是浏览器发起的导航，库里同样报成后退，区别只在它会新开一条历史（长度加一）——
 * 这种不算回来。
 */
function watchForReturn(listPathname: string, history: ListHistory): void {
  stopWatchingForReturn()
  let length = window.history.length
  stopWatching = history.subscribe(({ location, action }) => {
    const type = action?.type
    if (type === 'PUSH' || type === 'REPLACE') {
      // 路由器的推入/替换到下一个微任务才真正写进历史，长度也要那时再记
      queueMicrotask(() => {
        length = window.history.length
      })
      // 推入是重新进入；替换后还停在列表上的（比如路由器整理地址）不改变原来的判断
      if (type === 'PUSH' || location.pathname !== listPathname) {
        returnViaPop = false
      }
      return
    }
    // 后退/前进不会让历史变长
    const opened = window.history.length > length
    returnViaPop = !opened && location.pathname === listPathname
  })
}

/**
 * 判断这串详情页是不是从槽位列表点进来的；是的话，在它里面点「列表」算回来。
 *
 * 列表离开时记下了去的那个条目（`detailKey`），进到详情页（`entered`）时就开在这一条上
 * 才算从列表去的；从别的页面进到详情页，对不上，不算。切换节点（`entered` 为 false）
 * 会推入新条目，这一串仍然算从列表来的，把记下的那一条挪到新的上。
 */
export function trackDetailEntry(entered: boolean): void {
  try {
    const here = currentEntryKey()
    const state = parseListViewState(window.sessionStorage.getItem(viewKey()))
    if (entered) {
      detailFromList = here !== '' && state?.detailKey === here
    } else if (
      detailFromList &&
      state &&
      here !== '' &&
      state.detailKey !== here
    ) {
      writeListViewState({ ...state, detailKey: here })
    }
  } catch {
    // 隐私模式 / 禁用了存储：认不出来，之后的「列表」按重新进入算
    detailFromList = false
  }
}

/** 详情页「列表」的 onClick：从列表点进来的详情页上，普通点击才标记回来，新标签页打开的不算。 */
export function markListViewReturnOnNavigate(event: {
  defaultPrevented: boolean
  button: number
  metaKey: boolean
  ctrlKey: boolean
  shiftKey: boolean
  altKey: boolean
}): void {
  if (
    event.defaultPrevented ||
    event.button !== 0 ||
    event.metaKey ||
    event.ctrlKey ||
    event.shiftKey ||
    event.altKey
  )
    return
  returnViaLink = detailFromList
}

/**
 * 上次离开本页时留下的视图状态。`/vm` 页面仅当这次是「回来」才有值；没有、读不懂、
 * 不是回来，或浏览器不让读，都返回 null。平台弹窗不受这条限制。
 *
 * 只读不清，可以重复调用；清掉要另调 `consumeListViewState`（留给挂载后的副作用去做，
 * 初始化 state 的函数得是纯的）。
 */
export function readListViewState(platform?: VmPlatform): ListViewState | null {
  try {
    const state = parseListViewState(
      window.sessionStorage.getItem(viewKey(platform))
    )
    if (!state) return null
    // 平台弹窗关了再开照旧接着上次的视图；详情页的「列表」由 markListViewReturnOnNavigate 认过
    if (platform || returnViaLink) return state
    // 浏览器后退/前进：离开以后确实后退/前进过（见 watchForReturn），或者回到了离开时的
    // 那一条才算回来。存下的没有条目键（旧版本存的）对不上。
    return returnViaPop ||
      (state.entryKey !== '' && state.entryKey === currentEntryKey())
      ? state
      : null
  } catch {
    // 隐私模式 / 禁用了存储：这次不恢复，页面照常可用
    return null
  }
}

/** 恢复只算一次：清掉存下的视图和回来标记，不再盯着历史。之后刷新本页、从导航栏再进都是初始视图。 */
export function consumeListViewState(platform?: VmPlatform): void {
  returnViaLink = false
  stopWatchingForReturn()
  try {
    window.sessionStorage.removeItem(viewKey(platform))
  } catch {
    // 清不掉只影响下次回到本页时的恢复
  }
}

function writeListViewState(view: ListViewState, platform?: VmPlatform) {
  try {
    window.sessionStorage.setItem(viewKey(platform), JSON.stringify(view))
  } catch {
    // 写不进去只影响下次回到本页时的恢复
  }
}

/**
 * 记住窗口的滚动位置，页面卸载时连同筛选一起留下。给 `useEffect` 当副作用用：
 *
 *     useEffect(() => trackListViewScroll(() => viewRef.current, undefined, undefined, router.history), [])
 *
 * 滚动位置要边滚边记。卸载的时候本页内容已经从文档里拿掉、新页面还没撑开，那时再去读
 * `window.scrollY`，读到的是被夹小之后的位置。平台弹窗传自己的滚动元素。
 *
 * 所在的历史条目同样要在还挂着的时候记，原因相同：路由器先推入新条目、后卸载本页，
 * 卸载那一刻 `history.state` 里已经是去的那一条的键了。本页挂着期间条目也会换
 * （开关平台弹窗：打开推入一条，关闭替换一条），所以要传路由器的历史，换了就跟着记。
 *
 * 传了路由器的历史，卸载后还会盯着它，认出浏览器后退/前进回到列表（见 watchForReturn）；
 * 盯梢跟着存下的视图一起，由页面挂载后调 `consumeListViewState` 收掉。
 */
export function trackListViewScroll(
  view: () => ListViewFilters,
  platform?: VmPlatform,
  scroller?: HTMLElement | null,
  history?: ListHistory
): () => void {
  if (typeof window === 'undefined') return () => {}
  const source = scroller ?? window
  const position = () => (scroller ? scroller.scrollTop : window.scrollY)
  const where = () =>
    entryKeyOf(history?.location.state ?? window.history?.state)
  let entryKey = platform ? '' : where()
  const pathname = history?.location.pathname
  const unsubscribe =
    platform || !history
      ? undefined
      : history.subscribe(({ location }) => {
          if (location.pathname === pathname) {
            entryKey = entryKeyOf(location.state)
          }
        })
  let scrollY = position()
  const remember = () => {
    scrollY = position()
  }
  source.addEventListener('scroll', remember, { passive: true })
  return () => {
    unsubscribe?.()
    source.removeEventListener('scroll', remember)
    // 去的那一条也记下：详情页开在这一条上，就是从列表点进去的
    const detailKey = platform ? '' : where()
    writeListViewState({ ...view(), scrollY, entryKey, detailKey }, platform)
    // 离开以后盯着历史：浏览器后退/前进回来时，那一条可能没有键可对（见 readListViewState）
    if (!platform && history && pathname) watchForReturn(pathname, history)
  }
}
