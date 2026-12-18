import {
  Children,
  isValidElement,
  type ReactElement,
  type ReactNode,
} from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { QuickFiltersBar } from './filters/quick-filters-bar'
import { UsageLogsFilters } from './filters/usage-logs-filters'
import type { LogsFilterState } from './search'

type HookHarness = {
  values: unknown[]
  cursor: number
  effects: Array<{
    index: number
    fn: () => void | (() => void)
    deps?: readonly unknown[]
  }>
  cleanups: Array<(() => void) | undefined>
  prevDeps: Array<readonly unknown[] | undefined>
}

const harnessState = vi.hoisted(() => ({
  active: null as null | HookHarness,
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      const h = harnessState.active
      if (!h) return actual.useState(initial as never)
      const i = h.cursor++
      if (i >= h.values.length) {
        h.values[i] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        h.values[i],
        (next: unknown) => {
          h.values[i] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(h.values[i])
              : next
        },
      ]
    },
    useEffect: (fn: () => void | (() => void), deps?: readonly unknown[]) => {
      const h = harnessState.active
      if (!h) return actual.useEffect(fn, deps)
      const i = h.cursor++
      const prev = h.prevDeps[i]
      const changed =
        !prev ||
        !deps ||
        prev.length !== deps.length ||
        deps.some((d, idx) => !Object.is(d, prev[idx]))
      if (changed) {
        h.prevDeps[i] = deps
        h.effects.push({ index: i, fn, deps })
      }
    },
  }
})

vi.mock('@/lib/api', () => ({ api: vi.fn() }))

afterEach(() => {
  harnessState.active = null
  vi.useRealTimers()
})

function findElement(
  node: ReactNode,
  pred: (el: ReactElement<Record<string, unknown>>) => boolean
): ReactElement<Record<string, unknown>> | undefined {
  if (!isValidElement<Record<string, unknown>>(node)) return undefined
  if (pred(node)) return node
  for (const child of Children.toArray(node.props.children as ReactNode)) {
    const hit = findElement(child, pred)
    if (hit) return hit
  }
  return undefined
}

function createHarness(): HookHarness {
  return { values: [], cursor: 0, effects: [], cleanups: [], prevDeps: [] }
}

function flushEffects(h: HookHarness) {
  const pending = h.effects.splice(0, h.effects.length)
  for (const e of pending) {
    h.cleanups[e.index]?.()
    const cleanup = e.fn()
    h.cleanups[e.index] = typeof cleanup === 'function' ? cleanup : undefined
  }
}

function renderFilters(model?: string) {
  return renderToStaticMarkup(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <UsageLogsFilters
        isAdmin={false}
        filters={model ? { model } : {}}
        onApply={() => {}}
        onReset={() => {}}
      />
    </QueryClientProvider>
  )
}

describe('log draft action wording', () => {
  it('explains apply and immediate clear beside the actions', () => {
    const html = renderFilters()
    expect(html).toContain('单项修改需应用；清空全部立即生效')
    expect(html).toContain('>应用筛选<')
    expect(html).toContain('>重置<')
  })

  it('calls draft chips filter conditions rather than active filters', () => {
    const html = renderFilters('claude')
    expect(html).toContain('筛选条件:')
    expect(html).toContain('claude')
    expect(html).not.toContain('已激活筛选')
  })

  it('preserves quick preset, debounced search input, and unapplied draft across re-renders until apply or reset', () => {
    vi.useFakeTimers()
    vi.stubGlobal('window', {
      setTimeout: globalThis.setTimeout.bind(globalThis),
      clearTimeout: globalThis.clearTimeout.bind(globalThis),
    })

    const filtersHarness = createHarness()
    const quickHarness = createHarness()
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const applied: LogsFilterState[] = []
    let resetCount = 0
    const urlFilters: LogsFilterState = {}

    function step() {
      harnessState.active = filtersHarness
      filtersHarness.cursor = 0
      let filtersTree: ReactElement | null = null
      function FiltersProbe() {
        filtersTree = UsageLogsFilters({
          isAdmin: false,
          filters: urlFilters,
          onApply: (f) => applied.push(f),
          onReset: () => {
            resetCount++
          },
        }) as ReactElement
        return null
      }
      renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <FiltersProbe />
        </QueryClientProvider>
      )
      flushEffects(filtersHarness)

      const quickEl = findElement(
        filtersTree,
        (el) => el.type === QuickFiltersBar
      )!
      harnessState.active = quickHarness
      quickHarness.cursor = 0
      let quickTree: ReactElement | null = null
      function QuickProbe() {
        quickTree = QuickFiltersBar(
          quickEl.props as Parameters<typeof QuickFiltersBar>[0]
        ) as ReactElement
        return null
      }
      renderToStaticMarkup(<QuickProbe />)
      flushEffects(quickHarness)
      harnessState.active = null

      return { filtersTree: filtersTree!, quickTree: quickTree! }
    }

    // 1. 初始展开：未选中「有重试」，搜索词为空。
    let { filtersTree, quickTree } = step()
    const retryBtn = findElement(
      quickTree,
      (el) =>
        el.type === Button &&
        Children.toArray(el.props.children as ReactNode).includes('有重试')
    )!
    expect(retryBtn.props['aria-pressed']).toBe(false)
    const searchInput = findElement(quickTree, (el) => el.type === Input)!
    expect(searchInput.props.value).toBe('')

    // 2. 点击「有重试」并输入 "sample"，等待 400 ms 去抖写回 draft。
    ;(retryBtn.props.onClick as () => void)()
    ;({ filtersTree, quickTree } = step())
    ;(
      findElement(quickTree, (el) => el.type === Input)!.props.onChange as (e: {
        target: { value: string }
      }) => void
    )({ target: { value: 'sample' } })
    ;({ filtersTree, quickTree } = step())
    vi.advanceTimersByTime(400)
    ;({ filtersTree, quickTree } = step())

    // 3. 模拟父组件保持挂载折叠再展开（urlFilters 仍为 {}）：草稿与搜索词保留。
    ;({ filtersTree, quickTree } = step())
    const retryAfter = findElement(
      quickTree,
      (el) =>
        el.type === Button &&
        Children.toArray(el.props.children as ReactNode).includes('有重试')
    )!
    expect(retryAfter.props['aria-pressed']).toBe(true)
    expect(findElement(quickTree, (el) => el.type === Input)!.props.value).toBe(
      'sample'
    )
    expect(applied).toEqual([])

    // 4. 点击「应用筛选」与「重置」仍正常同步。
    const applyBtn = findElement(
      filtersTree,
      (el) =>
        el.type === Button &&
        Children.toArray(el.props.children as ReactNode).includes('应用筛选')
    )!
    ;(applyBtn.props.onClick as () => void)()
    expect(applied).toEqual([{ minRetry: 1, q: 'sample' }])

    const resetBtn = findElement(
      filtersTree,
      (el) =>
        el.type === Button &&
        Children.toArray(el.props.children as ReactNode).includes('重置')
    )!
    ;(resetBtn.props.onClick as () => void)()
    expect(resetCount).toBe(1)
    ;({ filtersTree, quickTree } = step())
    ;({ filtersTree, quickTree } = step())
    expect(
      findElement(
        quickTree,
        (el) =>
          el.type === Button &&
          Children.toArray(el.props.children as ReactNode).includes('有重试')
      )!.props['aria-pressed']
    ).toBe(false)
    expect(findElement(quickTree, (el) => el.type === Input)!.props.value).toBe(
      ''
    )
  })
})
