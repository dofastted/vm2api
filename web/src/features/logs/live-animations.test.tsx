import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import type { LiveMergeMeta } from './live-merge'
import { LogsFullscreen } from './logs-fullscreen'
import {
  VirtualizedLogsTable,
  type LiveAnimationBus,
} from './virtualized-logs-table'

const mockState = vi.hoisted(() => ({
  effects: [] as Array<() => void | (() => void)>,
  parentEl: null as unknown as HTMLDivElement | null,
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useEffect: (effect: () => void | (() => void)) => {
      mockState.effects.push(effect)
    },
  }
})

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: () => ({ data: undefined, isError: false, isLoading: false }),
    useInfiniteQuery: () => ({
      data: { pages: [{ logs: [], nextCursor: null, hasMore: false }] },
      error: null,
      isLoading: false,
      isFetching: false,
      isFetchingNextPage: false,
      hasNextPage: false,
      isPlaceholderData: false,
      fetchNextPage: () => {},
      refetch: () => {},
    }),
  }
})

vi.mock('@/hooks/use-mobile', () => ({
  useIsMobile: () => false,
}))

vi.mock('@/hooks/use-virtualized-infinite-list', () => ({
  useVirtualizedInfiniteList: () => ({
    parentRef: {
      get current() {
        return mockState.parentEl
      },
      set current(_v: HTMLDivElement | null) {},
    },
    rowVirtualizer: {
      getTotalSize: () => 0,
      measure: () => {},
    },
    virtualItems: [],
    showScrollToTop: false,
    handleScroll: () => {},
    scrollToTop: () => {},
    resetScrollPosition: () => {},
  }),
}))

vi.mock('@/components/ui/tooltip', () => ({
  Tooltip: ({ children }: { children?: React.ReactNode }) => <>{children}</>,
  TooltipTrigger: ({ children }: { children?: React.ReactNode }) => (
    <>{children}</>
  ),
  TooltipContent: ({ children }: { children?: React.ReactNode }) => (
    <div>{children}</div>
  ),
}))

vi.mock('@/components/ui/dialog', () => ({
  Dialog: ({ children }: { children?: React.ReactNode }) => <>{children}</>,
  DialogContent: ({ children }: { children?: React.ReactNode }) => (
    <div>{children}</div>
  ),
  DialogTitle: ({ children }: { children?: React.ReactNode }) => (
    <h2>{children}</h2>
  ),
  DialogDescription: ({ children }: { children?: React.ReactNode }) => (
    <p>{children}</p>
  ),
}))

vi.mock('@/components/ui/popover', () => ({
  Popover: ({ children }: { children?: React.ReactNode }) => <>{children}</>,
  PopoverTrigger: ({ children }: { children?: React.ReactNode }) => (
    <>{children}</>
  ),
  PopoverContent: ({ children }: { children?: React.ReactNode }) => (
    <div>{children}</div>
  ),
}))

afterEach(() => {
  mockState.effects = []
  mockState.parentEl = null
  vi.unstubAllGlobals()
  vi.useRealTimers()
})

describe('logs live animations, reduced-motion cascade, and fullscreen poll interval', () => {
  it('places prefers-reduced-motion overrides AFTER base [data-logs-table] animation and transition rules', () => {
    const here = path.dirname(fileURLToPath(import.meta.url))
    const cssPath = path.resolve(here, '../../styles/index.css')
    const css = fs.readFileSync(cssPath, 'utf8')

    // MatchMedia mock confirming reduced-motion media query format
    const matchMedia = vi.fn((query: string) => ({
      matches: query === '(prefers-reduced-motion: reduce)',
      media: query,
      addEventListener: () => {},
      removeEventListener: () => {},
    }))
    vi.stubGlobal('window', { matchMedia })
    expect(window.matchMedia('(prefers-reduced-motion: reduce)').matches).toBe(
      true
    )

    const baseRowTransitionIdx = css.indexOf(
      'transform var(--motion-live-shift)'
    )
    const baseInnerAnimIdx = css.indexOf(
      'animation: logs-live-enter var(--motion-live-enter)'
    )
    const baseFailFlashIdx = css.indexOf(
      "[data-logs-table] [data-logs-row][data-live-enter='fail']::after"
    )
    expect(baseRowTransitionIdx).toBeGreaterThan(-1)
    expect(baseInnerAnimIdx).toBeGreaterThan(-1)
    expect(baseFailFlashIdx).toBeGreaterThan(-1)

    const lastBaseRuleEnd = Math.max(
      baseRowTransitionIdx,
      baseInnerAnimIdx,
      baseFailFlashIdx
    )

    // Extract all @media (prefers-reduced-motion: reduce) blocks that appear AFTER lastBaseRuleEnd
    const tailCss = css.slice(lastBaseRuleEnd)
    const reducedMediaIdx = tailCss.indexOf(
      '@media (prefers-reduced-motion: reduce)'
    )
    expect(reducedMediaIdx).toBeGreaterThan(-1)

    const reducedBlock = tailCss.slice(reducedMediaIdx)
    expect(reducedBlock).toContain('[data-logs-table] [data-logs-row]')
    expect(reducedBlock).toContain('transition: none')
    expect(reducedBlock).toContain('[data-logs-row-inner]')
    expect(reducedBlock).toContain('animation: none')
    expect(reducedBlock).toContain('[data-live-enter]::after')
    expect(reducedBlock).toContain('opacity: 0.55')
    expect(reducedBlock).toContain('transition: opacity 0s 1.6s')
  })

  it('filters animationend by animationName=logs-live-flash and recycles completed rAF IDs', () => {
    vi.useFakeTimers()
    const rafQueue = new Map<number, FrameRequestCallback>()
    let nextRafId = 1
    const canceledIds: number[] = []
    vi.stubGlobal('requestAnimationFrame', (cb: FrameRequestCallback) => {
      const id = nextRafId++
      rafQueue.set(id, cb)
      return id
    })
    vi.stubGlobal('cancelAnimationFrame', (id: number) => {
      canceledIds.push(id)
      rafQueue.delete(id)
    })

    const listeners = new Map<string, Set<(ev: unknown) => void>>()
    const fakeRowEl = {
      dataset: { rowKey: 'req:r1' } as Record<string, string | undefined>,
      addEventListener(type: string, cb: (ev: unknown) => void) {
        let set = listeners.get(type)
        if (!set) {
          set = new Set()
          listeners.set(type, set)
        }
        set.add(cb)
      },
      removeEventListener(type: string, cb: (ev: unknown) => void) {
        listeners.get(type)?.delete(cb)
      },
      dispatch(type: string, ev: unknown) {
        for (const cb of [...(listeners.get(type) ?? [])]) cb(ev)
      },
    }
    mockState.parentEl = {
      querySelectorAll: () => [fakeRowEl],
    } as unknown as HTMLDivElement

    let busListener: ((meta: LiveMergeMeta) => void) | null = null
    const liveAnimationBus: LiveAnimationBus = {
      subscribe: (fn) => {
        busListener = fn
        return () => {
          busListener = null
        }
      },
    }

    renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled
        onOpenDetail={() => {}}
        liveAnimationBus={liveAnimationBus}
      />
    )
    const cleanups = mockState.effects
      .map((effect) => effect())
      .filter((c): c is () => void => typeof c === 'function')

    expect(busListener).not.toBeNull()

    // Drain any mount-time rAFs (e.g. remeasuring) before testing liveAnimationBus rAF recycling
    for (const [id, cb] of [...rafQueue.entries()]) {
      rafQueue.delete(id)
      cb(16)
    }

    // Trigger enter animation and run rAF for liveAnimationBus
    busListener!({ enteredKeys: ['req:r1'], settledKeys: [] })
    const completedIds: number[] = []
    for (const [id, cb] of [...rafQueue.entries()]) {
      rafQueue.delete(id)
      completedIds.push(id)
      cb(16)
    }
    expect(completedIds).toHaveLength(1)
    expect(fakeRowEl.dataset.liveEnter).toBe('enter')

    // Inner 160ms animation bubbling up MUST NOT clear data-live-enter
    fakeRowEl.dispatch('animationend', { animationName: 'logs-live-enter' })
    expect(fakeRowEl.dataset.liveEnter).toBe('enter')

    // Outer 900ms flash animation finishing MUST clear data-live-enter
    fakeRowEl.dispatch('animationend', { animationName: 'logs-live-flash' })
    expect(fakeRowEl.dataset.liveEnter).toBeUndefined()

    // Trigger another rAF and leave it pending, then unmount
    busListener!({
      enteredKeys: [],
      settledKeys: [{ key: 'req:r1', kind: 'settle' }],
    })
    const pendingId = [...rafQueue.keys()][0]
    expect(pendingId).toBeGreaterThan(0)

    for (const cleanup of cleanups) cleanup()

    // Only the still-pending rAF ID should be canceled; already-completed rAF IDs must have been recycled
    expect(canceledIds).toContain(pendingId)
    for (const doneId of completedIds) {
      expect(canceledIds).not.toContain(doneId)
    }
  })

  it('passes the real 3s polling interval to LiveStatusBadge inside LogsFullscreen', () => {
    const html = renderToStaticMarkup(
      <LogsFullscreen
        open
        title='实时日志'
        filters={{}}
        onOpenDetail={() => {}}
        onExit={() => {}}
        liveStatus='polling'
      />
    )
    expect(html).toContain('轮询中 · 每 3 秒')
    expect(html).not.toContain('轮询中 · 每 5 秒')
  })
})
