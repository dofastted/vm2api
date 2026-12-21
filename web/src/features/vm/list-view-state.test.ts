import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  parseListViewState,
  readListViewState,
  trackListViewScroll,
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
const FULL: ListViewState = { ...FILTERS, scrollY: 1840 }
const parseOf = (value: unknown) => parseListViewState(JSON.stringify(value))

describe('parseListViewState', () => {
  it('round-trips a saved view', () => {
    expect(parseOf(FULL)).toEqual(FULL)
    const sorted = { ...FULL, tableSort: { key: 'health', dir: -1 } }
    expect(parseOf(sorted)).toEqual(sorted)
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
    expect(readListViewState()).toEqual(FULL)

    signIn('bob')
    expect(readListViewState()).toBeNull()
    trackListViewScroll(() => ({ ...FILTERS, q: 'bob-view' }))()
    expect(readListViewState()?.q).toBe('bob-view')

    signIn('alice')
    expect(readListViewState()).toEqual(FULL)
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
    expect(readListViewState()).toBeNull()
    expect(() => trackListViewScroll(() => FILTERS)()).not.toThrow()
    vi.stubGlobal('window', undefined)
    expect(readListViewState()).toBeNull()
    expect(() => trackListViewScroll(() => FILTERS)()).not.toThrow()
  })
})

describe('平台弹窗的视图状态', () => {
  afterEach(() => vi.unstubAllGlobals())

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
    expect(readListViewState('claude')).toEqual({ ...FILTERS, scrollY: 260 })
    expect(readListViewState('gpt')).toBeNull()
    expect(readListViewState()).toBeNull()
  })
})
