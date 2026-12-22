import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  consumeListViewState,
  markListViewReturnOnNavigate,
  parseListViewState,
  readListViewState,
  trackDetailEntry,
  trackListViewScroll,
  type ListHistory,
  type ListViewFilters,
  type ListViewState,
} from './list-view-state'
import { ZONES } from './vm-rack-model'
import { VM_SORTS } from './vm-sort-options'

const KEY = 'kin.vm.list-view-state'
const DEFAULTS: ListViewState = {
  q: '',
  filter: 'all',
  kind: 'all',
  supplierFilter: 'all',
  page: 1,
  sort: 'slot',
  dir: 'asc',
  scrollY: 0,
  entryKey: '',
  detailKey: '',
}
/** 筛选项与页码；滚动位置由 trackListViewScroll 从窗口上记，不在这份里。 */
const FILTERS: ListViewFilters = {
  q: 'vm-14',
  filter: 'unavailable',
  kind: 'gpt',
  supplierFilter: 'vendor-a',
  page: 3,
  sort: 'remain',
  dir: 'desc',
}
const FULL: ListViewState = {
  ...FILTERS,
  scrollY: 1840,
  entryKey: '',
  detailKey: '',
}
const parseOf = (value: unknown) => parseListViewState(JSON.stringify(value))

describe('parseListViewState', () => {
  it('round-trips a saved view', () => {
    expect(parseOf(FULL)).toEqual(FULL)
    const sorted = { ...FULL, tableSort: { key: 'health', dir: -1 } }
    expect(parseOf(sorted)).toEqual(sorted)
    const located = {
      ...FULL,
      entryKey: 'entry-list',
      detailKey: 'entry-detail',
    }
    expect(parseOf(located)).toEqual(located)
  })

  it('returns null when there is nothing readable', () => {
    for (const raw of [null, '', 'null', '{not json', '[]', '"text"']) {
      expect(parseListViewState(raw)).toBeNull()
    }
  })

  it('falls back field by field instead of trusting what was stored', () => {
    expect(
      parseOf({
        q: 7,
        filter: 'no-such-zone',
        kind: 'toString',
        supplierFilter: ['x'],
        page: 2.5,
        sort: 'bogus',
        dir: 'up',
        scrollY: -3,
        entryKey: 42,
        detailKey: {},
      })
    ).toEqual(DEFAULTS)
    expect(parseOf({ page: 0, scrollY: Number.NaN })).toEqual(DEFAULTS)
    expect(parseOf({ scrollY: '120' })).toEqual(DEFAULTS)
    // 旧版本存下的视图没有页码，从第一页看起
    expect(parseOf({ q: 'vm-14' })).toEqual({ ...DEFAULTS, q: 'vm-14' })
    expect(parseOf({ dir: 'desc' })).toEqual({ ...DEFAULTS, dir: 'desc' })
  })

  it('keeps every zone, vendor tab and sort the list offers', () => {
    for (const filter of ['all', ...ZONES.map((zone) => zone.key)]) {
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
  removeItem: (k: string) => void
}

function sessionStorage(): Session & { map: Map<string, string> } {
  const map = new Map<string, string>()
  return {
    map,
    getItem: (k: string) => map.get(k) ?? null,
    setItem: (k: string, v: string) => void map.set(k, v),
    removeItem: (k: string) => void map.delete(k),
  }
}

/** 登录用户名放在 localStorage 的 kin_console_user 里（见 lib/session）。 */
function signIn(name: string | null) {
  vi.stubGlobal('localStorage', {
    getItem: (k: string) => (name && k === 'kin_console_user' ? name : null),
  })
}

/** 假窗口：scrollY 由测试直接改，改完要自己发 scroll 事件。`history.state` 是当前历史条目。 */
function mountWindow(session: Session | null = null, entry = 'entry-list') {
  const listeners = new Map<string, Set<() => void>>()
  const win = {
    innerHeight: 900,
    sessionStorage: session,
    history: {
      state: { __TSR_key: entry } as object | undefined,
      length: 4,
    },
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
    /** 浏览器后退/前进到了另一条：没人会通知路由器的订阅者，只有 history.state 变了。键为空=那一条没有状态。 */
    atEntry: (key: string) => {
      win.history.state = key ? { __TSR_key: key } : undefined
    },
  }
  vi.stubGlobal('window', win)
  return win
}

/** `keyless`：地址栏改 hash 进来的条目，浏览器里没有状态，路由器库里每次读都现编一个键。 */
type Where = { pathname: string; key: string; keyless?: boolean }
type HistoryEvent = Parameters<Parameters<ListHistory['subscribe']>[0]>[0]

/**
 * 假的路由器历史（真 `router.history` 的那一点）。真路由器推入、替换、后退时先换掉
 * `location` 再通知订阅者，浏览器的 `history.state` 晚一个微任务才跟上；这里两样一起换。
 */
function mountHistory(
  win: ReturnType<typeof mountWindow>,
  start: Where = { pathname: '/vm', key: 'entry-list' }
) {
  const listeners = new Set<(event: HistoryEvent) => void>()
  let madeUp = 0
  const arrive = (to: Where, action?: HistoryEvent['action']) => {
    const key = to.keyless ? `made-up-${++madeUp}` : to.key
    history.location = { pathname: to.pathname, state: { __TSR_key: key } }
    win.atEntry(to.keyless ? '' : to.key)
    for (const listener of listeners)
      listener({ location: history.location, action })
  }
  const history: ListHistory & {
    /** 路由器推入一条。 */
    go: (to: Where) => void
    /** 路由器替换当前这一条。 */
    replace: (to: Where) => void
    /** 浏览器后退/前进（或 history.go）到了另一条。 */
    pop: (to: Where, type?: 'BACK' | 'FORWARD' | 'GO') => void
    listenerCount: () => number
  } = {
    location: {
      pathname: start.pathname,
      state: { __TSR_key: start.keyless ? 'made-up-0' : start.key },
    },
    subscribe: (listener) => {
      listeners.add(listener)
      return () => void listeners.delete(listener)
    },
    listenerCount: () => listeners.size,
    go: (to) => arrive(to, { type: 'PUSH' }),
    replace: (to) => arrive(to, { type: 'REPLACE' }),
    pop: (to, type = 'BACK') =>
      arrive(to, type === 'GO' ? { type: 'GO', index: -1 } : { type }),
  }
  return history
}

describe('readListViewState / trackListViewScroll', () => {
  afterEach(() => {
    consumeListViewState()
    vi.unstubAllGlobals()
  })

  it('stores the filters with the scroll position, per signed-in user', () => {
    const session = sessionStorage()
    const win = mountWindow(session)
    signIn('alice')
    const leave = trackListViewScroll(() => FILTERS)
    win.scrollTo(FULL.scrollY)
    win.scrolled()
    leave()
    expect([...session.map.keys()]).toEqual([`${KEY}:alice`])
    // 没离开过本条目：所在的那一条和去的那一条是同一个
    expect(readListViewState()).toEqual({
      ...FULL,
      entryKey: 'entry-list',
      detailKey: 'entry-list',
    })

    signIn('bob')
    expect(readListViewState()).toBeNull()
    trackListViewScroll(() => ({ ...FILTERS, q: 'bob-view' }))()
    expect(readListViewState()?.q).toBe('bob-view')

    signIn('alice')
    expect(readListViewState()).toEqual({
      ...FULL,
      entryKey: 'entry-list',
      detailKey: 'entry-list',
    })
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
    expect(readListViewState()?.scrollY).toBe(FULL.scrollY)
  })

  it('stops listening once the page is gone', () => {
    const win = mountWindow()
    const history = mountHistory(win)
    const leave = trackListViewScroll(
      () => FILTERS,
      undefined,
      undefined,
      history
    )
    expect(win.listenerCount()).toBe(1)
    expect(history.listenerCount()).toBe(1)
    leave()
    expect(win.listenerCount()).toBe(0)
    // 历史上留着一个：离开以后盯着浏览器后退/前进。视图用掉（或列表再挂载）才撤
    expect(history.listenerCount()).toBe(1)
    consumeListViewState()
    expect(history.listenerCount()).toBe(0)

    const again = trackListViewScroll(
      () => FILTERS,
      undefined,
      undefined,
      history
    )
    expect(history.listenerCount()).toBe(1)
    again()
    expect(history.listenerCount()).toBe(1)
  })

  it('does not watch for the platform dialog, which is not a route page', () => {
    const win = mountWindow()
    const history = mountHistory(win)
    const stop = trackListViewScroll(() => FILTERS, 'gpt', undefined, history)
    expect(history.listenerCount()).toBe(0)
    stop()
    expect(history.listenerCount()).toBe(0)
  })

  it('stays usable when the browser refuses storage or has no window', () => {
    const plainClick = {
      defaultPrevented: false,
      button: 0,
      metaKey: false,
      ctrlKey: false,
      shiftKey: false,
      altKey: false,
    }
    signIn('alice')
    mountWindow({
      getItem: () => {
        throw new Error('SecurityError')
      },
      setItem: () => {
        throw new Error('QuotaExceededError')
      },
      removeItem: () => {
        throw new Error('SecurityError')
      },
    })
    expect(readListViewState()).toBeNull()
    expect(() => trackListViewScroll(() => FILTERS)()).not.toThrow()
    expect(() => trackDetailEntry(true)).not.toThrow()
    expect(() => markListViewReturnOnNavigate(plainClick)).not.toThrow()
    vi.stubGlobal('window', undefined)
    expect(readListViewState()).toBeNull()
    expect(() => trackListViewScroll(() => FILTERS)()).not.toThrow()
    expect(() => trackDetailEntry(true)).not.toThrow()
  })
})

describe('平台弹窗的视图状态', () => {
  afterEach(() => {
    consumeListViewState()
    vi.unstubAllGlobals()
  })

  it('按平台分开保存，并记录弹窗自己的滚动位置', () => {
    const store = new Map<string, string>()
    vi.stubGlobal('localStorage', { getItem: () => null })
    vi.stubGlobal('window', {
      sessionStorage: {
        getItem: (key: string) => store.get(key) ?? null,
        setItem: (key: string, value: string) => void store.set(key, value),
      },
    })
    const scroller = Object.assign(new EventTarget(), { scrollTop: 0 })
    const stop = trackListViewScroll(
      () => FILTERS,
      'claude',
      scroller as unknown as HTMLElement
    )
    scroller.scrollTop = 260
    scroller.dispatchEvent(new Event('scroll'))
    stop()
    expect(readListViewState('claude')).toEqual({
      ...FILTERS,
      scrollY: 260,
      entryKey: '',
      detailKey: '',
    })
    expect(readListViewState('gpt')).toBeNull()
    expect(readListViewState()).toBeNull()
  })
})

describe('the list view comes back only on a return', () => {
  const LIST: Where = { pathname: '/vm', key: 'entry-list' }
  const DETAIL: Where = { pathname: '/vm/vm-14', key: 'entry-detail' }
  /** 列表页没滚动过就离开了，所以滚动位置是 0。 */
  const SAVED: ListViewState = {
    ...FILTERS,
    scrollY: 0,
    entryKey: 'entry-list',
    detailKey: 'entry-detail',
  }
  const plainClick = {
    defaultPrevented: false,
    button: 0,
    metaKey: false,
    ctrlKey: false,
    shiftKey: false,
    altKey: false,
  }
  afterEach(() => {
    consumeListViewState()
    vi.unstubAllGlobals()
  })

  /** 列表页挂在 `from` 那一条、带着 FILTERS，然后去了 `to` 那一条。 */
  function leaveList(from: Where = LIST, to: Where = DETAIL) {
    const session = sessionStorage()
    const win = mountWindow(session, from.keyless ? '' : from.key)
    const history = mountHistory(win, from)
    signIn('alice')
    const leave = trackListViewScroll(
      () => FILTERS,
      undefined,
      undefined,
      history
    )
    history.go(to)
    leave()
    return { win, session, history }
  }

  it('comes back on browser back or forward, which land on the entry the list was left at', () => {
    const { win } = leaveList()
    // 路由器先推入详情页那一条、后卸载列表页：记下的必须是列表自己那一条，不是推入的那一条
    expect(readListViewState()).toBeNull()
    win.atEntry('entry-list')
    expect(readListViewState()).toEqual(SAVED)
    win.atEntry('entry-import')
    expect(readListViewState()).toBeNull()
  })

  it('follows the entry while the page stays mounted, as when the platform dialog opens and closes', () => {
    const session = sessionStorage()
    const win = mountWindow(session)
    const history = mountHistory(win)
    signIn('alice')
    const leave = trackListViewScroll(
      () => FILTERS,
      undefined,
      undefined,
      history
    )
    // 打开平台弹窗推入一条，关闭时替换成另一条；列表页一直挂着，没重新挂载
    history.go({ pathname: '/vm', key: 'entry-dialog' })
    history.go({ pathname: '/vm', key: 'entry-after-close' })
    history.go(DETAIL)
    leave()
    win.atEntry('entry-after-close')
    expect(readListViewState()).toEqual({
      ...SAVED,
      entryKey: 'entry-after-close',
    })
    for (const key of ['entry-list', 'entry-dialog']) {
      win.atEntry(key)
      expect(readListViewState()).toBeNull()
    }
  })

  it('comes back on browser back when the router reports it, even for a list opened from the address bar', () => {
    // 地址栏改 hash 进来的列表：那一条没有路由器的键，库里每次读都现编一个，键对不上
    const { history } = leaveList({ ...LIST, keyless: true })
    history.pop({ ...LIST, keyless: true })
    expect(readListViewState()).toEqual({
      ...SAVED,
      entryKey: 'made-up-0',
    })
  })

  it('does not come back when the router pushes the list as a new page, as the navbar does', () => {
    const { history } = leaveList({ ...LIST, keyless: true })
    history.pop({ ...LIST, keyless: true })
    history.go({ ...LIST, key: 'entry-from-navbar' })
    expect(readListViewState()).toBeNull()
  })

  it('counts only a back or forward that lands on the list', () => {
    const { history } = leaveList({ ...LIST, keyless: true })
    history.pop({ pathname: '/import', key: 'entry-import' })
    expect(readListViewState()).toBeNull()
    history.pop({ ...LIST, keyless: true }, 'FORWARD')
    expect(readListViewState()).toEqual({
      ...SAVED,
      entryKey: 'made-up-0',
    })
  })

  it('does not take an address-bar navigation for a back, though the history reports it as one', () => {
    // 在地址栏里把 hash 改回列表也是浏览器发起的导航，库里一样报成后退；
    // 区别只在它新开了一条历史（长度加一）
    const { win, history } = leaveList({ ...LIST, keyless: true })
    win.history.length = 5
    history.pop({ ...LIST, keyless: true })
    expect(readListViewState()).toBeNull()
  })

  it('lets a replace that stays on the list keep the return, and ends it when the replace goes elsewhere', () => {
    const { history } = leaveList({ ...LIST, keyless: true })
    history.pop({ ...LIST, keyless: true })
    history.replace({ ...LIST, key: 'entry-tidied' })
    expect(readListViewState()).toEqual({
      ...SAVED,
      entryKey: 'made-up-0',
    })

    history.pop({ pathname: '/vm/vm-15', key: 'entry-detail-2' })
    history.replace({ pathname: '/import', key: 'entry-import' })
    history.pop({ ...LIST, keyless: true })
    history.replace({ pathname: '/import', key: 'entry-import' })
    expect(readListViewState()).toBeNull()
  })

  it('keeps recognising a real back after the router pushed another page in between', async () => {
    // 路由器推入时先通知订阅者、下一个微任务才写进历史：长度得等它写完再记，
    // 不然紧跟其后的浏览器后退会被当成「历史变长了」
    const { win, history } = leaveList({ ...LIST, keyless: true })
    history.go({ pathname: '/import', key: 'entry-import' })
    win.history.length = 5
    await Promise.resolve()
    history.pop({ ...LIST, keyless: true })
    expect(readListViewState()).toEqual({
      ...SAVED,
      entryKey: 'made-up-0',
    })
  })

  it('clears the mark of a back once the view is used up', () => {
    const { win, history, session } = leaveList({ ...LIST, keyless: true })
    history.pop({ ...LIST, keyless: true })
    consumeListViewState()
    // 标记和盯梢都没了：之后存一份新的进来，也只认条目键
    expect(history.listenerCount()).toBe(0)
    session.map.set(`${KEY}:alice`, JSON.stringify(SAVED))
    win.atEntry('entry-list-again')
    expect(readListViewState()).toBeNull()
  })

  it('comes back through the detail page’s list link, which pushes a new entry', () => {
    const { win } = leaveList()
    trackDetailEntry(true)
    markListViewReturnOnNavigate(plainClick)
    win.atEntry('entry-list-again')
    expect(readListViewState()).toEqual(SAVED)
  })

  it('does not come back through the list link of a detail page that was not opened from the list', () => {
    // 从导入页进到详情页：详情页不在列表去的那一条上，它的「列表」只是重新进入
    const { win } = leaveList(LIST, {
      pathname: '/import',
      key: 'entry-import',
    })
    win.atEntry('entry-other-detail')
    trackDetailEntry(true)
    markListViewReturnOnNavigate(plainClick)
    win.atEntry('entry-list-again')
    expect(readListViewState()).toBeNull()
  })

  it('still comes back after switching slots inside the detail page', () => {
    const { win } = leaveList()
    trackDetailEntry(true)
    win.atEntry('entry-detail-2')
    trackDetailEntry(false)
    markListViewReturnOnNavigate(plainClick)
    win.atEntry('entry-list-again')
    expect(readListViewState()).toEqual({
      ...SAVED,
      detailKey: 'entry-detail-2',
    })
  })

  it('keeps counting the switched-to detail page as opened from the list', () => {
    // 记下的「去的那一条」跟着挪到了切过去的详情页上：离开详情页再回来，它仍然算从列表去的
    const { win } = leaveList()
    trackDetailEntry(true)
    win.atEntry('entry-detail-2')
    trackDetailEntry(false)
    win.atEntry('entry-import')
    win.atEntry('entry-detail-2')
    trackDetailEntry(true)
    markListViewReturnOnNavigate(plainClick)
    win.atEntry('entry-list-again')
    expect(readListViewState()).not.toBeNull()
  })

  it('does not follow slot switches of a detail page that was not opened from the list', () => {
    const { win } = leaveList(LIST, {
      pathname: '/import',
      key: 'entry-import',
    })
    win.atEntry('entry-other-detail')
    trackDetailEntry(true)
    win.atEntry('entry-other-detail-2')
    trackDetailEntry(false)
    markListViewReturnOnNavigate(plainClick)
    win.atEntry('entry-list-again')
    expect(readListViewState()).toBeNull()
  })

  it('ignores clicks that open the list in a new tab or were already handled', () => {
    for (const patch of [
      { metaKey: true },
      { ctrlKey: true },
      { shiftKey: true },
      { altKey: true },
      { button: 1 },
      { defaultPrevented: true },
    ]) {
      const { win } = leaveList()
      trackDetailEntry(true)
      markListViewReturnOnNavigate({ ...plainClick, ...patch })
      win.atEntry('entry-list-again')
      expect(readListViewState(), JSON.stringify(patch)).toBeNull()
    }
  })

  it('reads the same thing twice, and gives the saved view up once consumed', () => {
    const { win } = leaveList()
    win.atEntry('entry-list')
    expect(readListViewState()).toEqual(SAVED)
    expect(readListViewState()).toEqual(SAVED)
    consumeListViewState()
    expect(readListViewState()).toBeNull()
  })

  it('clears the return mark together with the view', () => {
    // 标记留着的话，下一次从导航栏进列表会被当成「点了列表」
    const { win } = leaveList()
    trackDetailEntry(true)
    markListViewReturnOnNavigate(plainClick)
    win.atEntry('entry-list-again')
    consumeListViewState()
    // 列表页在这一条上重新挂载又离开，存下一份新的
    const history = mountHistory(win, {
      pathname: '/vm',
      key: 'entry-list-again',
    })
    trackListViewScroll(() => FILTERS, undefined, undefined, history)()
    win.atEntry('entry-from-navbar')
    expect(readListViewState()).toBeNull()
  })

  it('does not restore a view that was saved without its entry', () => {
    const session = sessionStorage()
    session.map.set(`${KEY}:alice`, JSON.stringify(FULL))
    mountWindow(session)
    signIn('alice')
    expect(readListViewState()).toBeNull()
  })

  it('does not restore when the current entry cannot be read', () => {
    const { win } = leaveList()
    win.history.state = undefined
    expect(readListViewState()).toBeNull()
  })
})
