import type {
  ButtonHTMLAttributes,
  ElementType,
  InputHTMLAttributes,
} from 'react'
import type {
  useMutation,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { SettingsPage } from './index'
import {
  PoolLivePanel,
  formatScheduleRankBadge,
  isNextScheduledSeat,
  liveSeatRows,
  resolvePoolLiveQueueDepth,
} from './pool-live-panel'

type ReactQuery = {
  useQueryClient: typeof useQueryClient
  useMutation: typeof useMutation
  useQuery: typeof useQuery
}

const settingsTestState = vi.hoisted(() => ({
  enabled: false,
  tab: 'logs',
  values: [] as unknown[],
  refs: [] as Array<{ current: unknown }>,
  cursor: 0,
  refCursor: 0,
  effects: [] as Array<() => void | (() => void)>,
  inputs: [] as Array<InputHTMLAttributes<HTMLInputElement>>,
  buttons: [] as Array<ButtonHTMLAttributes<HTMLButtonElement>>,
  savedBodies: [] as Array<Record<string, unknown>>,
}))

const queryMockState = {
  tab: 'logs',
  isLoading: false,
  data: { logging: { mode: 'normal', retain_days: 7 } } as unknown,
}

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!settingsTestState.enabled) return actual.useState(initial)
      const index = settingsTestState.cursor++
      if (index >= settingsTestState.values.length) {
        settingsTestState.values[index] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        settingsTestState.values[index],
        (next: unknown) => {
          settingsTestState.values[index] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(
                  settingsTestState.values[index]
                )
              : next
        },
      ]
    },
    useRef: (initial: unknown) => {
      if (!settingsTestState.enabled) return actual.useRef(initial)
      const index = settingsTestState.refCursor++
      settingsTestState.refs[index] ??= { current: initial }
      return settingsTestState.refs[index]
    },
    useEffect: (effect: () => void | (() => void)) => {
      if (!settingsTestState.enabled) return actual.useEffect(effect)
      settingsTestState.effects.push(effect)
    },
  }
})

function captureSettingsInputs<Rest extends unknown[], Result>(
  jsx: (type: ElementType, props: unknown, ...rest: Rest) => Result
) {
  return (type: ElementType, props: unknown, ...rest: Rest) => {
    if (settingsTestState.enabled && type === 'input') {
      settingsTestState.inputs.push(
        props as InputHTMLAttributes<HTMLInputElement>
      )
    }
    if (settingsTestState.enabled && type === 'button') {
      settingsTestState.buttons.push(
        props as ButtonHTMLAttributes<HTMLButtonElement>
      )
    }
    return jsx(type, props, ...rest)
  }
}

vi.mock('react/jsx-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react/jsx-runtime')>()
  return {
    ...actual,
    jsx: captureSettingsInputs(actual.jsx),
    jsxs: captureSettingsInputs(actual.jsxs),
  }
})

vi.mock('react/jsx-dev-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react/jsx-dev-runtime')>()
  return {
    ...actual,
    jsxDEV: captureSettingsInputs(actual.jsxDEV),
  }
})

vi.mock('@tanstack/react-router', () => ({
  useParams: () => ({
    tab: settingsTestState.enabled ? settingsTestState.tab : queryMockState.tab,
  }),
  Link: ({ children }: { children?: React.ReactNode }) => <a>{children}</a>,
}))

vi.mock('@/features/vm/use-pool-seat-stream', () => ({
  usePoolSeatStream: () => {},
}))

vi.mock('@/features/settings/queries', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/features/settings/queries')>()
  return {
    ...actual,
    updatePanelRouting: vi.fn(async (body: Record<string, unknown>) => {
      settingsTestState.savedBodies.push(body)
      return { ok: true }
    }),
  }
})

vi.mock('@tanstack/react-query', async (importOriginal) => ({
  ...((await importOriginal()) as ReactQuery),
  useQueryClient: () => ({ invalidateQueries: vi.fn() }),
  useMutation: (opts?: { mutationFn?: () => Promise<unknown> }) => ({
    isPending: false,
    mutate: () => void opts?.mutationFn?.(),
  }),
  useQuery: () => ({
    data: queryMockState.data,
    isLoading: queryMockState.isLoading,
    isError: false,
    error: null,
  }),
}))

vi.mock('@/features/settings/settings-nav', () => ({
  SettingsNav: () => <nav>设置导航</nav>,
}))

async function renderSettingsAfterLazy(node: React.ReactElement) {
  return vi.waitFor(
    () => {
      const html = renderToStaticMarkup(node)
      expect(html).not.toContain('data-slot="skeleton"')
      return html
    },
    { timeout: 5000 }
  )
}

describe('settings log boundary', () => {
  it('describes retention settings separately from the request log page', async () => {
    const html = await renderSettingsAfterLazy(<SettingsPage />)

    expect(html).toContain(
      '设置请求日志的记录模式、保留天数与 Debug 载荷上限。逐条记录在日志页查看。'
    )
    expect(html).toContain('日志保留')
  })

  it('does not block non-routing tabs like socks5 behind routing QueryGate', async () => {
    queryMockState.tab = 'socks5'
    queryMockState.isLoading = true
    queryMockState.data = undefined
    try {
      const html = await renderSettingsAfterLazy(<SettingsPage />)
      expect(html).toContain('bind_limit')
      expect(html).not.toContain('data-slot="skeleton"')
    } finally {
      queryMockState.tab = 'logs'
      queryMockState.isLoading = false
      queryMockState.data = { logging: { mode: 'normal', retain_days: 7 } }
    }
  })

  it('renders loading skeleton with status semantics while routing is loading', () => {
    queryMockState.tab = 'sticky'
    queryMockState.isLoading = true
    queryMockState.data = undefined
    try {
      const html = renderToStaticMarkup(<SettingsPage />)
      expect(html).toContain('role="status"')
      expect(html).toContain('aria-busy="true"')
      expect(html).toContain('data-slot="skeleton"')
      expect(html).not.toContain('<input')
      expect(html).not.toContain('role="switch"')
    } finally {
      queryMockState.tab = 'logs'
      queryMockState.isLoading = false
      queryMockState.data = { logging: { mode: 'normal', retain_days: 7 } }
    }
  })
})

describe('PoolLivePanel queue depth deduplication and 0-based schedule_rank', () => {
  it('does not multiply pool queue depth across every VM row and splits default vs named pool queues', () => {
    const vms = [
      {
        id: 'vm-1',
        name: 'Claude 01',
        seats_used: 2,
        seats_max: 2,
        queue_depth: 3,
        schedule_rank: 0,
        availability_state: 'available' as const,
      },
      {
        id: 'vm-2',
        name: 'Claude 02',
        seats_used: 2,
        seats_max: 2,
        queue_depth: 3,
        schedule_rank: 1,
        availability_state: 'available' as const,
      },
      {
        id: 'vm-3',
        name: 'Claude VIP',
        seats_used: 2,
        seats_max: 2,
        queue_depth: 2,
        schedule_rank: 2,
        availability_state: 'available' as const,
      },
    ]
    queryMockState.data = {
      items: vms,
      pool_queue: {
        global_queue_depth: 3,
        claude_queue_depth: 5,
        queue_max: 50,
      },
      main_pools: {
        anthropic: {
          available_count: 3,
          restricted_count: 0,
          unavailable_count: 0,
          queue_depth: 3,
          queue_max: 50,
          strategy: 'balanced',
        },
      },
    }
    try {
      const html = renderToStaticMarkup(<PoolLivePanel queueMax={50} />)
      expect(html).toContain('排队 5/50')
      expect(html).not.toContain('排队 11/50')

      const rows = liveSeatRows(vms)
      expect(
        resolvePoolLiveQueueDepth({
          rows,
          mainPools: {
            anthropic: {
              available_count: 3,
              restricted_count: 0,
              unavailable_count: 0,
              queue_depth: 3,
              queue_max: 50,
            },
          },
          poolQueue: { global_queue_depth: 3, claude_queue_depth: 5 },
        })
      ).toEqual({
        defaultPoolDepth: 3,
        namedPoolDepth: 2,
        queuedAll: 5,
      })

      expect(formatScheduleRankBadge(rows[0].rank)).toBe('1')
      expect(isNextScheduledSeat(rows[0].rank)).toBe(true)
      expect(formatScheduleRankBadge(rows[1].rank)).toBe('2')
      expect(isNextScheduledSeat(rows[1].rank)).toBe(false)
      expect(formatScheduleRankBadge(null)).toBe('—')
    } finally {
      queryMockState.data = { logging: { mode: 'normal', retain_days: 7 } }
    }
  })
})

describe('SettingsPage Cmd/Ctrl+S stepper settlement', () => {
  afterEach(() => {
    vi.unstubAllGlobals()
    settingsTestState.enabled = false
    settingsTestState.tab = 'logs'
    settingsTestState.values = []
    settingsTestState.refs = []
    settingsTestState.savedBodies = []
    settingsTestState.buttons = []
    queryMockState.data = { logging: { mode: 'normal', retain_days: 7 } }
  })

  it('settles and clamps out-of-range StepperSetting draft synchronously on Cmd+S', async () => {
    const keyListeners = new Set<(e: KeyboardEvent) => void>()
    vi.stubGlobal('window', {
      addEventListener: (type: string, fn: (e: KeyboardEvent) => void) => {
        if (type === 'keydown') keyListeners.add(fn)
      },
      removeEventListener: (type: string, fn: (e: KeyboardEvent) => void) => {
        if (type === 'keydown') keyListeners.delete(fn)
      },
    })

    settingsTestState.enabled = true
    settingsTestState.tab = 'protocol'
    queryMockState.data = {
      inference: { session_idle_ttl_seconds: 1800 },
    }

    const renderPage = () => {
      settingsTestState.cursor = 0
      settingsTestState.refCursor = 0
      settingsTestState.effects = []
      settingsTestState.inputs = []
      settingsTestState.buttons = []
      const html = renderToStaticMarkup(<SettingsPage />)
      const cleanups: Array<() => void> = []
      for (const eff of settingsTestState.effects) {
        const cleanup = eff()
        if (typeof cleanup === 'function') cleanups.push(cleanup)
      }
      return { html, cleanups }
    }

    // 首次渲染并挂载：等待懒加载 ProtocolPane 就绪，并完成 hydration + StepperSetting committer + keydown 监听器
    await vi.waitFor(() => {
      const { html, cleanups: warmCleanups } = renderPage()
      for (const c of warmCleanups) c()
      expect(html).not.toContain('data-slot="skeleton"')
    })
    const { cleanups } = renderPage()

    const ttlInput = settingsTestState.inputs.find(
      (input) => input.id === 'inference-session-idle-ttl'
    )
    expect(ttlInput).toBeDefined()

    // 逐键输入 9999 -> 99999，期间不提前提交 9999
    ttlInput?.onChange?.({ target: { value: '9999' } } as never)
    ttlInput?.onChange?.({ target: { value: '99999' } } as never)
    renderPage()
    expect(settingsTestState.savedBodies).toHaveLength(0)

    // 保持焦点按 Cmd+S：统一结算并夹紧到 max=86400（而非 9999）
    const preventDefault = vi.fn()
    const listeners = [...keyListeners]
    const activeListener = listeners[listeners.length - 1]
    expect(activeListener).toBeDefined()
    activeListener?.({
      metaKey: true,
      ctrlKey: false,
      key: 's',
      preventDefault,
    } as never)

    expect(preventDefault).toHaveBeenCalledOnce()
    expect(settingsTestState.savedBodies).toHaveLength(1)
    expect(settingsTestState.savedBodies[0]).toMatchObject({
      inference: { session_idle_ttl_seconds: 86400 },
    })

    for (const c of cleanups) c()
  })

  it('passes pendingCards.gemini to GeminiConfigPane and shows 待保存 when gemini strategy draft is dirty', async () => {
    vi.stubGlobal('window', {
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
      location: { origin: 'http://localhost' },
    })

    settingsTestState.enabled = true
    settingsTestState.tab = 'gemini-config'
    queryMockState.data = {
      pool: { strategy: 'balanced' },
      gemini: { pool: { strategy: null, accounts_per_daemon: 50 } },
    }

    const renderPage = () => {
      settingsTestState.cursor = 0
      settingsTestState.refCursor = 0
      settingsTestState.effects = []
      settingsTestState.inputs = []
      settingsTestState.buttons = []
      const html = renderToStaticMarkup(<SettingsPage />)
      const cleanups: Array<() => void> = []
      for (const eff of settingsTestState.effects) {
        const cleanup = eff()
        if (typeof cleanup === 'function') cleanups.push(cleanup)
      }
      return { html, cleanups }
    }

    const strategySectionSlice = (html: string) => {
      const start = html.indexOf('调度策略与粘性会话')
      const end = html.indexOf('aria-label="Gemini 调度策略"', start)
      return html.slice(start, end)
    }

    await vi.waitFor(() => {
      const { html, cleanups: warmCleanups } = renderPage()
      for (const c of warmCleanups) c()
      expect(html).not.toContain('data-slot="skeleton"')
    })
    const clean = renderPage()
    expect(clean.html).toContain('调度策略与粘性会话')
    expect(strategySectionSlice(clean.html)).not.toContain('待保存')

    const cacheFirstBtn = settingsTestState.buttons.find(
      (btn) =>
        btn.role === 'radio' &&
        renderToStaticMarkup(<>{btn.children}</>).includes('缓存优先')
    )
    expect(cacheFirstBtn).toBeDefined()
    cacheFirstBtn?.onClick?.({} as never)

    const dirty = renderPage()
    expect(strategySectionSlice(dirty.html)).toContain('待保存')

    const inheritBtn = settingsTestState.buttons.find(
      (btn) =>
        btn.role === 'radio' &&
        renderToStaticMarkup(<>{btn.children}</>).includes('跟随全局')
    )
    expect(inheritBtn).toBeDefined()
    inheritBtn?.onClick?.({} as never)

    const reverted = renderPage()
    expect(strategySectionSlice(reverted.html)).not.toContain('待保存')
    for (const c of clean.cleanups) c()
    for (const c of dirty.cleanups) c()
    for (const c of reverted.cleanups) c()
  })
})
