import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import * as poolQuotaMod from '@/lib/pool-quota'
import { PoolQuota } from './pool-quota'

type PoolHookHarness = {
  memoCursor: number
  stateCursor: number
  effectCursor: number
  memos: Array<{ deps: readonly unknown[]; value: unknown }>
  states: unknown[]
  effects: Array<{
    deps?: readonly unknown[]
    cleanup?: void | (() => void)
  }>
}

const poolTestState = vi.hoisted(() => ({
  now: 0,
  harness: null as null | PoolHookHarness,
}))

vi.mock('@/hooks/use-now', () => ({
  useNow: () => poolTestState.now || Date.now(),
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useMemo: <T,>(factory: () => T, deps: readonly unknown[]): T => {
      const h = poolTestState.harness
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
      const h = poolTestState.harness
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
      const h = poolTestState.harness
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
        h.effects[idx] = { deps, cleanup: effect() }
      }
    },
  }
})

describe('overview pool quota', () => {
  it('adds the credential lifetime cost to each bar without changing quota readings', () => {
    const html = renderToStaticMarkup(
      <PoolQuota
        vms={[
          {
            id: 'paid',
            has_token: true,
            utilization_5h: 0.42,
            lifetime_usage: { cost: 33.5, tokens: 33 },
          },
          { id: 'zero', has_token: true, utilization_5h: 0, total_cost: 0 },
        ]}
      />
    )
    expect(html).toContain('title="paid · 已用 42% · 全周期总消耗 $33.50"')
    expect(html).toContain('title="paid · 未探测 · 全周期总消耗 $33.50"')
    expect(html).toContain('title="zero · 已用 0%"')
    expect(html).toContain('scaleY(')
    expect(html).toContain('motion-reduce:transition-none')
    expect(html).not.toContain('transition-[height]')
  })

  it('uses Fable empty wording only for Fable and credential wording for 5h/7d', () => {
    const html = renderToStaticMarkup(<PoolQuota vms={[]} />)
    expect(html.match(/无 Fable 窗口数据/g)).toHaveLength(1)
    expect(html.match(/暂无有效凭证/g)).toHaveLength(2)
    expect(html.match(/mt-2 h-9/g)).toHaveLength(3)
  })

  it('keeps poolQuota cached across ordinary useNow ticks and invalidates at credential expiry', () => {
    vi.useFakeTimers()
    const t0 = 1_700_000_000_000
    vi.setSystemTime(t0)
    const sameVms: Vm[] = [
      {
        id: 'vm-off',
        has_token: true,
        has_refresh: false,
        availability: { key: 'off', text: '调度关', usable: false },
        expires_at: new Date(t0 + 40_000).toISOString(),
      },
      {
        id: 'vm-worker',
        has_token: true,
        has_refresh: false,
        availability: { key: 'off', text: '调度关', usable: false },
        worker_credential: {
          expires_at: new Date(t0 + 70_000).toISOString(),
        },
      },
    ]
    const harness: PoolHookHarness = {
      memoCursor: 0,
      stateCursor: 0,
      effectCursor: 0,
      memos: [],
      states: [],
      effects: [],
    }
    const spy = vi.spyOn(poolQuotaMod, 'poolQuota')
    vi.stubGlobal('requestAnimationFrame', () => 1)
    vi.stubGlobal('cancelAnimationFrame', () => {})
    const renderQuota = (now: number) => {
      poolTestState.now = now
      vi.setSystemTime(now)
      harness.memoCursor = 0
      harness.stateCursor = 0
      harness.effectCursor = 0
      poolTestState.harness = harness
      const element = PoolQuota({ vms: sameVms })
      poolTestState.harness = null
      return renderToStaticMarkup(element)
    }

    try {
      expect(renderQuota(t0)).toContain('2 张有效凭证 / 共 2')
      expect(spy).toHaveBeenCalledTimes(1)

      // 30s useNow 普通心跳未跨过 40s 截止点：保持缓存命中，不重算 poolQuota。
      expect(renderQuota(t0 + 30_000)).toContain('2 张有效凭证 / 共 2')
      expect(spy).toHaveBeenCalledTimes(1)

      // 跨过 40s expires_at 到期（43s 时段）后失效重算，剩余 1 张有效凭证。
      vi.advanceTimersByTime(43_000)
      expect(renderQuota(t0 + 43_000)).toContain('1 张有效凭证 / 共 2')
      expect(spy).toHaveBeenCalledTimes(2)

      // 60s 普通心跳未跨过 70s worker_credential.expires_at：继续命中缓存。
      expect(renderQuota(t0 + 60_000)).toContain('1 张有效凭证 / 共 2')
      expect(spy).toHaveBeenCalledTimes(2)

      // 跨过 70s worker_credential.expires_at 后归零。
      vi.advanceTimersByTime(30_000)
      expect(renderQuota(t0 + 73_000)).toContain('0 张有效凭证 / 共 2')
      expect(spy).toHaveBeenCalledTimes(3)
    } finally {
      spy.mockRestore()
      for (const eff of harness.effects) {
        if (eff.cleanup) eff.cleanup()
      }
      vi.unstubAllGlobals()
      poolTestState.harness = null
      poolTestState.now = 0
      vi.useRealTimers()
    }
  })
})
