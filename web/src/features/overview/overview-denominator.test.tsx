import type * as ReactQueryModule from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import * as vmStatus from '@/lib/vm-status'
import { OverviewPage } from './index'

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: React.ReactNode }) => <a>{children}</a>,
}))

type HookHarness = {
  memoCursor: number
  stateCursor: number
  effectCursor: number
  memos: Array<{ deps: readonly unknown[]; value: unknown }>
  states: unknown[]
  effects: Array<{
    deps?: readonly unknown[]
    effect: () => void | (() => void)
    cleanup?: void | (() => void)
  }>
}

const mockQueryState = vi.hoisted(() => ({
  role: 'user' as 'admin' | 'super' | 'user',
  vmsOverride: null as null | Vm[],
  geminiLoading: false,
  geminiEnvironments: [] as Array<Record<string, unknown>>,
  geminiCalls: [] as Array<{ enabled?: boolean; refetchInterval?: unknown }>,
  hookHarness: null as null | HookHarness,
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useMemo: <T,>(factory: () => T, deps: readonly unknown[]): T => {
      const h = mockQueryState.hookHarness
      if (!h) return actual.useMemo(factory, deps)
      const idx = h.memoCursor++
      const prev = h.memos[idx]
      if (
        prev &&
        prev.deps.length === deps.length &&
        deps.every((d, i) => Object.is(d, prev.deps[i]))
      ) {
        return prev.value as T
      }
      const value = factory()
      h.memos[idx] = { deps, value }
      return value
    },
    useState: <T,>(initial: T | (() => T)) => {
      const h = mockQueryState.hookHarness
      if (!h) return actual.useState(initial as never)
      const idx = h.stateCursor++
      if (idx >= h.states.length) {
        h.states[idx] =
          typeof initial === 'function' ? (initial as () => T)() : initial
      }
      return [
        h.states[idx] as T,
        (next: T | ((prev: T) => T)) => {
          h.states[idx] =
            typeof next === 'function'
              ? (next as (prev: T) => T)(h.states[idx] as T)
              : next
        },
      ] as const
    },
    useEffect: (
      effect: () => void | (() => void),
      deps?: readonly unknown[]
    ) => {
      const h = mockQueryState.hookHarness
      if (!h) return actual.useEffect(effect, deps)
      const idx = h.effectCursor++
      const prev = h.effects[idx]
      const sameDeps =
        prev &&
        prev.deps &&
        deps &&
        prev.deps.length === deps.length &&
        deps.every((d, i) => Object.is(d, prev.deps![i]))
      if (!sameDeps) {
        if (prev?.cleanup) prev.cleanup()
        h.effects[idx] = { deps, effect, cleanup: effect() }
      }
    },
  }
})

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof ReactQueryModule>()
  return {
    ...actual,
    useQuery: (options?: {
      queryKey?: readonly unknown[]
      enabled?: boolean
      refetchInterval?: unknown
    }) => {
      const key = Array.isArray(options?.queryKey) ? options.queryKey : []
      if (key.includes('me')) {
        return {
          data: { user: 'u1', role: mockQueryState.role },
          isLoading: false,
          error: null,
        }
      }
      if (key.includes('gemini-environments')) {
        mockQueryState.geminiCalls.push({
          enabled: options?.enabled,
          refetchInterval: options?.refetchInterval,
        })
        if (options?.enabled === false) {
          return { data: undefined, isLoading: false, error: null }
        }
        if (mockQueryState.geminiLoading) {
          return { data: undefined, isLoading: true, error: null }
        }
        return {
          data: {
            available: true,
            environments: mockQueryState.geminiEnvironments,
          },
          isLoading: false,
          error: null,
        }
      }
      return {
        data: {
          vms: mockQueryState.vmsOverride ?? [
            { id: 'a', has_token: true },
            { id: 'b', has_token: false },
          ],
          summary: {},
          totals: {},
          ops: {},
        },
        isLoading: false,
        error: null,
      }
    },
  }
})

describe('overview denominator wording', () => {
  it('names the different denominators beside the two ratios', () => {
    const html = renderToStaticMarkup(<OverviewPage />)
    expect(html).toContain('分母：有凭证的账号')
    expect(html).toContain('分母：全部虚拟机')
  })
})

describe('OverviewPage Google main-pool counter', () => {
  const sampleGeminiEnv = {
    id: 'gem-01',
    name: 'Gemini Env 01',
    proxy_id: 'px-1',
    proxy_ready: true,
    auth_state: 'authorized',
    auth_method: 'oauth',
    runtime_ready: true,
    billing_ready: true,
    availability_state: 'available',
    restricted: false,
    kernel_version: '0.6.13',
    created_at: '2026-12-08T00:00:00Z',
    updated_at: '2026-12-08T00:00:00Z',
    models: [],
    account: null,
  }

  it('includes authorized Gemini environments for admins without high-frequency polling', () => {
    mockQueryState.role = 'admin'
    mockQueryState.geminiCalls = []
    mockQueryState.geminiEnvironments = [sampleGeminiEnv]
    try {
      const html = renderToStaticMarkup(<OverviewPage />)
      const googleIdx = html.indexOf('Google')
      expect(googleIdx).toBeGreaterThan(-1)
      expect(html.slice(googleIdx, googleIdx + 240)).toContain('可用 1')
      expect(mockQueryState.geminiCalls).toEqual([
        { enabled: true, refetchInterval: false },
      ])
    } finally {
      mockQueryState.role = 'user'
      mockQueryState.geminiCalls = []
      mockQueryState.geminiEnvironments = []
    }
  })

  it('does not query gemini-environments for super role', () => {
    mockQueryState.role = 'super'
    mockQueryState.geminiCalls = []
    mockQueryState.geminiEnvironments = [sampleGeminiEnv]
    try {
      const html = renderToStaticMarkup(<OverviewPage />)
      const googleIdx = html.indexOf('Google')
      expect(googleIdx).toBeGreaterThan(-1)
      expect(html.slice(googleIdx, googleIdx + 240)).toContain('可用 0')
      expect(mockQueryState.geminiCalls).toEqual([
        { enabled: false, refetchInterval: false },
      ])
    } finally {
      mockQueryState.role = 'user'
      mockQueryState.geminiCalls = []
      mockQueryState.geminiEnvironments = []
    }
  })

  it('drops expired Fable cooldown alert when time crosses deadline with same vms reference', () => {
    vi.useFakeTimers()
    const t0 = 1_700_000_000_000
    vi.setSystemTime(t0)
    const sameVms: Vm[] = [
      { id: 'vm-1', has_token: true, fable_cooldown_until: t0 + 500 },
    ]
    const harness: HookHarness = {
      memoCursor: 0,
      stateCursor: 0,
      effectCursor: 0,
      memos: [],
      states: [],
      effects: [],
    }
    const bucketsSpy = vi.spyOn(vmStatus, 'vmBuckets')

    mockQueryState.role = 'admin'
    mockQueryState.vmsOverride = sameVms
    mockQueryState.geminiLoading = true
    mockQueryState.geminiEnvironments = []
    try {
      const renderOnce = () => {
        harness.memoCursor = 0
        harness.stateCursor = 0
        harness.effectCursor = 0
        mockQueryState.hookHarness = harness
        const element = OverviewPage()
        mockQueryState.hookHarness = null
        return renderToStaticMarkup(element)
      }

      const initialHtml = renderOnce()
      expect(initialHtml).toContain('Fable 冷却 1')
      expect(bucketsSpy).toHaveBeenCalledTimes(1)

      // 500ms 到期点触发定时刷新；随后 1150ms Gemini 返回，vms 引用保持不变。
      vi.advanceTimersByTime(500)
      vi.setSystemTime(t0 + 1150)
      mockQueryState.geminiLoading = false
      mockQueryState.geminiEnvironments = [sampleGeminiEnv]

      const nextHtml = renderOnce()
      expect(nextHtml).not.toContain('Fable 冷却')
      // vms 引用未变且凭证未过期，vmBuckets 聚合不因 Gemini 返回或冷却到期而重算。
      expect(bucketsSpy).toHaveBeenCalledTimes(1)
    } finally {
      bucketsSpy.mockRestore()
      for (const eff of harness.effects) {
        if (eff.cleanup) eff.cleanup()
      }
      mockQueryState.hookHarness = null
      mockQueryState.role = 'user'
      mockQueryState.vmsOverride = null
      mockQueryState.geminiLoading = false
      mockQueryState.geminiEnvironments = []
      vi.useRealTimers()
    }
  })

  it('invalidates usable account and pool counts when credential expires with same vms reference', () => {
    vi.useFakeTimers()
    const t0 = 1_700_000_000_000
    vi.setSystemTime(t0)
    const sameVms: Vm[] = [
      {
        id: 'vm-off',
        has_token: true,
        has_refresh: false,
        availability: { key: 'off', text: '调度关', usable: false },
        expires_at: new Date(t0 + 800).toISOString(),
      },
      {
        id: 'vm-worker',
        has_token: true,
        has_refresh: false,
        availability: { key: 'off', text: '调度关', usable: false },
        worker_credential: {
          expires_at: new Date(t0 + 5_000).toISOString(),
        },
      },
    ]
    const harness: HookHarness = {
      memoCursor: 0,
      stateCursor: 0,
      effectCursor: 0,
      memos: [],
      states: [],
      effects: [],
    }
    const bucketsSpy = vi.spyOn(vmStatus, 'vmBuckets')

    mockQueryState.role = 'admin'
    mockQueryState.vmsOverride = sameVms
    mockQueryState.geminiLoading = true
    mockQueryState.geminiEnvironments = []
    try {
      const renderOnce = () => {
        harness.memoCursor = 0
        harness.stateCursor = 0
        harness.effectCursor = 0
        mockQueryState.hookHarness = harness
        const element = OverviewPage()
        mockQueryState.hookHarness = null
        return renderToStaticMarkup(element)
      }

      const initialHtml = renderOnce()
      expect(initialHtml).toContain('2 张有效凭证')
      expect(initialHtml).toContain(
        '可用账号</div><div class="mt-0.5 text-[24px] leading-tight font-semibold tracking-tight tabular-nums">2<small'
      )
      expect(initialHtml).not.toContain('无可用账号')
      expect(bucketsSpy).toHaveBeenCalledTimes(1)

      // 未到首个过期点（500ms）时即使 Gemini 返回，vms 聚合保持命中缓存。
      vi.setSystemTime(t0 + 500)
      mockQueryState.geminiLoading = false
      mockQueryState.geminiEnvironments = [sampleGeminiEnv]
      const beforeExpiryHtml = renderOnce()
      expect(beforeExpiryHtml).toContain('2 张有效凭证')
      expect(bucketsSpy).toHaveBeenCalledTimes(1)

      // 跨过 800ms expires_at 到期（定时器在 800ms 触发，随后 1400ms 重绘），仅 1 张有效。
      vi.advanceTimersByTime(800)
      vi.setSystemTime(t0 + 1400)
      const afterFirstExpiryHtml = renderOnce()
      expect(afterFirstExpiryHtml).toContain('1 张有效凭证')
      expect(afterFirstExpiryHtml).toContain(
        '可用账号</div><div class="mt-0.5 text-[24px] leading-tight font-semibold tracking-tight tabular-nums">1<small'
      )
      expect(afterFirstExpiryHtml).not.toContain('无可用账号')
      expect(bucketsSpy).toHaveBeenCalledTimes(2)

      // 跨过 5000ms worker_credential.expires_at 后归零并弹出「无可用账号」。
      vi.advanceTimersByTime(3600)
      vi.setSystemTime(t0 + 5000)
      const afterSecondExpiryHtml = renderOnce()
      expect(afterSecondExpiryHtml).toContain('0 张有效凭证')
      expect(afterSecondExpiryHtml).toContain(
        '可用账号</div><div class="mt-0.5 text-[24px] leading-tight font-semibold tracking-tight tabular-nums">0<small'
      )
      expect(afterSecondExpiryHtml).toContain('无可用账号')
      expect(bucketsSpy).toHaveBeenCalledTimes(3)
    } finally {
      bucketsSpy.mockRestore()
      for (const eff of harness.effects) {
        if (eff.cleanup) eff.cleanup()
      }
      mockQueryState.hookHarness = null
      mockQueryState.role = 'user'
      mockQueryState.vmsOverride = null
      mockQueryState.geminiLoading = false
      mockQueryState.geminiEnvironments = []
      vi.useRealTimers()
    }
  })
})
