import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  listShortcut,
  parseListViewState,
  readListViewState,
  rememberListView,
  trackListViewScroll,
  type ListViewFilters,
  type ListViewState,
} from './list-view-state'
import { VM_SORTS } from './vm-sort-options'

const KEY = 'kin.vm.list-view-state'
const DEFAULTS: ListViewState = {
  mode: 'brief',
  q: '',
  filter: 'all',
  kind: 'all',
  supplierFilter: 'all',
  page: 1,
  sort: 'slot',
  dir: 'asc',
  tableSort: [],
  scrollY: 0,
}
/** 筛选项与页码；滚动位置由 trackListViewScroll 从窗口上记，不在这份里。 */
const FILTERS: ListViewFilters = {
  mode: 'detail',
  q: 'vm-14',
  filter: 'unavailable',
  kind: 'gpt',
  supplierFilter: 'vendor-a',
  page: 3,
  sort: 'remain',
  dir: 'desc',
  tableSort: [
    { key: 'health', dir: 1 },
    { key: 'today', dir: -1 },
  ],
}
const FULL: ListViewState = { ...FILTERS, scrollY: 1840 }
const parseOf = (value: unknown) => parseListViewState(JSON.stringify(value))

describe('parseListViewState', () => {
  it('round-trips a saved view', () => {
    expect(parseOf(FULL)).toEqual(FULL)
  })

  it('reads the single sort column older versions stored', () => {
    expect(parseOf({ ...FULL, tableSort: { key: 'health', dir: -1 } })).toEqual(
      { ...FULL, tableSort: [{ key: 'health', dir: -1 }] }
    )
    expect(
      parseOf({
        tableSort: [
          { key: 'health', dir: 1 },
          { key: 'today', dir: 0 },
          null,
          { key: 'health', dir: -1 },
        ],
      })
    ).toEqual({ ...DEFAULTS, tableSort: [{ key: 'health', dir: 1 }] })
  })

  it('returns null when there is nothing readable', () => {
    for (const raw of [null, '', 'null', '{not json', '[]', '"text"']) {
      expect(parseListViewState(raw)).toBeNull()
    }
  })

  it('falls back field by field instead of trusting what was stored', () => {
    expect(
      parseOf({
        mode: 'grid',
        tableSort: 'health',
        q: 7,
        filter: 'no-such-zone',
        kind: 'toString',
        supplierFilter: ['x'],
        page: 2.5,
        sort: 'bogus',
        dir: 'up',
        scrollY: -3,
      })
    ).toEqual(DEFAULTS)
    expect(parseOf({ page: 0, scrollY: Number.NaN })).toEqual(DEFAULTS)
    expect(parseOf({ scrollY: '120' })).toEqual(DEFAULTS)
    // 旧版本存下的视图没有页码，从第一页看起
    expect(parseOf({ q: 'vm-14' })).toEqual({ ...DEFAULTS, q: 'vm-14' })
    expect(parseOf({ dir: 'desc' })).toEqual({ ...DEFAULTS, dir: 'desc' })
  })

  it('keeps every zone, vendor tab and sort the list offers', () => {
    for (const filter of [
      'all',
      'focus',
      'normal',
      'restricted',
      'available',
      'unavailable',
    ]) {
      expect(parseOf({ filter })).toEqual({ ...DEFAULTS, filter })
    }
    for (const kind of ['all', 'claude', 'gpt', 'gemini']) {
      expect(parseOf({ kind })).toEqual({ ...DEFAULTS, kind })
    }
    for (const [sort] of VM_SORTS) {
      expect(parseOf({ sort })).toEqual({ ...DEFAULTS, sort })
    }
  })
})

type Session = {
  getItem: (k: string) => string | null
  setItem: (k: string, v: string) => void
}

function sessionStorage(): Session & { map: Map<string, string> } {
  const map = new Map<string, string>()
  return {
    map,
    getItem: (k: string) => map.get(k) ?? null,
    setItem: (k: string, v: string) => void map.set(k, v),
  }
}

/** 登录用户名放在 localStorage 的 kin_console_user 里（见 lib/session）。 */
function signIn(name: string | null) {
  vi.stubGlobal('localStorage', {
    getItem: (k: string) => (name && k === 'kin_console_user' ? name : null),
  })
}

/** 假窗口：scrollY 由测试直接改，改完要自己发 scroll 事件。 */
function mountWindow(session: Session | null = null) {
  const listeners = new Map<string, Set<() => void>>()
  const win = {
    innerHeight: 900,
    sessionStorage: session,
    scrollY: 0,
    scrollTo: (y: number) => {
      win.scrollY = y
    },
    addEventListener: (type: string, fn: () => void) => {
      listeners.set(type, (listeners.get(type) ?? new Set()).add(fn))
    },
    removeEventListener: (type: string, fn: () => void) =>
      void listeners.get(type)?.delete(fn),
    /** 只发给登记了 scroll 的监听器，登记错事件名就收不到。 */
    scrolled: () => {
      for (const fn of listeners.get('scroll') ?? []) fn()
    },
    listenerCount: () =>
      [...listeners.values()].reduce((count, set) => count + set.size, 0),
  }
  vi.stubGlobal('window', win)
  return win
}

describe('readListViewState / trackListViewScroll', () => {
  afterEach(() => vi.unstubAllGlobals())

  it('stores the filters with the scroll position, per signed-in user', () => {
    const session = sessionStorage()
    const win = mountWindow(session)
    signIn('alice')
    const leave = trackListViewScroll(() => FILTERS)
    win.scrollTo(FULL.scrollY)
    win.scrolled()
    leave()
    expect([...session.map.keys()]).toEqual([`${KEY}:alice`])
    expect(readListViewState('gpt', 'detail')).toEqual(FULL)

    signIn('bob')
    expect(readListViewState('gpt', 'detail')).toBeNull()
    trackListViewScroll(() => ({ ...FILTERS, q: 'bob-view' }))()
    expect(readListViewState('gpt', 'detail')?.q).toBe('bob-view')

    signIn('alice')
    expect(readListViewState('gpt', 'detail')).toEqual(FULL)
  })

  it('keeps the position the user scrolled to even if the page has shrunk by unmount', () => {
    // 离开列表页时列表已经从文档里拿掉、新页面还没撑开，窗口的滚动位置会被夹小；
    // 这一下夹小不经过 scroll 事件，留下的必须是用户真正滚到过的位置。
    const win = mountWindow(sessionStorage())
    signIn('alice')
    const leave = trackListViewScroll(() => FILTERS)
    win.scrollTo(FULL.scrollY)
    win.scrolled()
    win.scrollTo(111)
    leave()
    expect(readListViewState('gpt', 'detail')?.scrollY).toBe(FULL.scrollY)
  })

  it('stops listening once the page is gone', () => {
    const win = mountWindow()
    const leave = trackListViewScroll(() => FILTERS)
    expect(win.listenerCount()).toBe(1)
    leave()
    expect(win.listenerCount()).toBe(0)
  })

  it('stays usable when the browser refuses storage or has no window', () => {
    signIn('alice')
    mountWindow({
      getItem: () => {
        throw new Error('SecurityError')
      },
      setItem: () => {
        throw new Error('QuotaExceededError')
      },
    })
    expect(readListViewState('gpt', 'detail')).toBeNull()
    expect(() => trackListViewScroll(() => FILTERS)()).not.toThrow()
    vi.stubGlobal('window', undefined)
    expect(readListViewState('gpt', 'detail')).toBeNull()
    expect(() => trackListViewScroll(() => FILTERS)()).not.toThrow()
  })
})

describe('换平台后的视图状态', () => {
  afterEach(() => vi.unstubAllGlobals())

  it('页码和滚动位置只对离开时的平台有效，其余筛选照旧', () => {
    const win = mountWindow(sessionStorage())
    signIn('alice')
    const leave = trackListViewScroll(() => FILTERS)
    win.scrollTo(260)
    win.scrolled()
    leave()
    expect(readListViewState('gpt', 'detail')).toEqual({
      ...FILTERS,
      scrollY: 260,
    })
    for (const kind of ['all', 'claude'] as const) {
      expect(readListViewState(kind, 'detail')).toEqual({
        ...FILTERS,
        kind,
        page: 1,
        scrollY: 0,
      })
    }
  })

  it('换了模式也从第一页顶部看起，筛选和搜索照旧', () => {
    const win = mountWindow(sessionStorage())
    signIn('alice')
    const leave = trackListViewScroll(() => FILTERS)
    win.scrollTo(260)
    win.scrolled()
    leave()
    expect(readListViewState('gpt', 'brief')).toEqual({
      ...FILTERS,
      mode: 'brief',
      page: 1,
      scrollY: 0,
    })
  })
})

describe('选择当场就存', () => {
  afterEach(() => vi.unstubAllGlobals())

  /** 同一个浏览器里的一个标签页：localStorage 共用，sessionStorage 各有一份。 */
  function openTab(shared: Session, name = 'alice') {
    const win = mountWindow(sessionStorage())
    Object.assign(win, { localStorage: shared })
    vi.stubGlobal('localStorage', {
      getItem: (k: string) => (k === 'kin_console_user' ? name : null),
    })
  }

  it('刷新后全部还在；新标签页沿用筛选和排序，不带搜索词和页码', () => {
    const shared = sessionStorage()
    openTab(shared)
    rememberListView(FILTERS)
    // 没有经过卸载，和刷新页面一样。
    expect(readListViewState('gpt', 'detail')).toEqual({
      ...FILTERS,
      scrollY: 0,
    })

    openTab(shared)
    expect(readListViewState('gpt', 'detail')).toEqual({
      ...FILTERS,
      q: '',
      page: 1,
      scrollY: 0,
    })
    openTab(shared, 'bob')
    expect(readListViewState('gpt', 'detail')).toBeNull()
  })

  it('浏览器不让写时不报错', () => {
    mountWindow(null)
    expect(() => rememberListView(FILTERS)).not.toThrow()
  })
})

describe('列表页快捷键', () => {
  const page = (overlay = false) =>
    ({ querySelector: () => (overlay ? {} : null) }) as unknown as Document
  const press = (key: string, over: Record<string, unknown> = {}) => ({
    key,
    altKey: false,
    ctrlKey: false,
    metaKey: false,
    repeat: false,
    isComposing: false,
    defaultPrevented: false,
    target: null,
    ...over,
  })

  it('/ 搜索，V 换模式，T 换主题，其余按键不管', () => {
    expect(listShortcut(press('/'), page())).toBe('search')
    expect(listShortcut(press('v'), page())).toBe('mode')
    expect(listShortcut(press('V'), page())).toBe('mode')
    expect(listShortcut(press('t'), page())).toBe('theme')
    expect(listShortcut(press('x'), page())).toBeNull()
  })

  it('组合键、长按、输入法、正在输入或有弹层时不响应', () => {
    for (const over of [
      { ctrlKey: true },
      { metaKey: true },
      { altKey: true },
      { repeat: true },
      { isComposing: true },
      { defaultPrevented: true },
      { target: { closest: () => ({}) } },
    ]) {
      expect(listShortcut(press('v', over), page())).toBeNull()
    }
    expect(listShortcut(press('/'), page(true))).toBeNull()
  })
})
