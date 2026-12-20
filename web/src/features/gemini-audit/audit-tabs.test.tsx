import type { ReactElement, ReactNode } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { Button } from '@/components/ui/button'
import { Textarea } from '@/components/ui/textarea'
import { BindingsTab, LogsTab } from './index'

// 轻量 hooks 驱动：直接调用组件函数，useState 按调用顺序存在这里；
// 渲染期之外（renderToStaticMarkup）走真实 React。
const h = vi.hoisted(() => ({
  active: false,
  states: [] as unknown[],
  cursor: 0,
  mutations: [] as Array<{
    options: {
      mutationFn: (v: unknown) => Promise<unknown>
      onSuccess?: (data: unknown, vars: unknown) => void
    }
    mutate: ReturnType<typeof vi.fn>
  }>,
  queryData: {} as Record<string, unknown>,
}))
vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!h.active) return actual.useState(initial as never)
      const i = h.cursor++
      if (i >= h.states.length) h.states[i] = initial
      return [
        h.states[i],
        (next: unknown) => {
          h.states[i] =
            typeof next === 'function'
              ? (next as (p: unknown) => unknown)(h.states[i])
              : next
        },
      ]
    },
  }
})
vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQueryClient: () => ({ invalidateQueries: vi.fn() }),
    useQuery: (opts: { queryKey: readonly unknown[] }) => ({
      data: h.queryData[String(opts.queryKey[2])],
      isLoading: false,
      error: null,
    }),
    useInfiniteQuery: (opts: { queryKey: readonly unknown[] }) => ({
      data: h.queryData[String(opts.queryKey[2])],
      isLoading: false,
      error: null,
      hasNextPage: false,
    }),
    useMutation: (options: (typeof h.mutations)[number]['options']) => {
      const mutate = vi.fn()
      h.mutations.push({ options, mutate })
      return { mutate, isPending: false }
    },
  }
})
const toast = vi.hoisted(() => ({
  success: vi.fn(),
  error: vi.fn(),
  warning: vi.fn(),
}))
vi.mock('sonner', () => ({ toast }))
const apiMock = vi.hoisted(() => vi.fn())
vi.mock('@/lib/api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api')>()),
  api: apiMock,
}))

type El = ReactElement<Record<string, unknown> & { children?: ReactNode }>
function find(node: ReactNode, pred: (el: El) => boolean, out: El[] = []) {
  if (!node || typeof node !== 'object') return out
  if (Array.isArray(node)) {
    for (const c of node) find(c, pred, out)
    return out
  }
  const el = node as El
  if (pred(el)) out.push(el)
  find(el.props?.children, pred, out)
  return out
}
function renderFn<P>(C: (p: P) => ReactNode, props: P) {
  h.active = true
  h.cursor = 0
  h.mutations.length = 0
  try {
    return C(props) as ReactNode
  } finally {
    h.active = false
  }
}

beforeEach(() => {
  h.states = []
  h.queryData = {}
  apiMock.mockReset()
  toast.success.mockReset()
  toast.warning.mockReset()
})

describe('BindingsTab (P1-4)', () => {
  const type = (text: string) => {
    const tree = renderFn(BindingsTab, {})
    ;(
      find(tree, (el) => el.type === Textarea)[0].props.onChange as (e: {
        target: { value: string }
      }) => void
    )({ target: { value: text } })
  }
  const clickSave = () => {
    const tree = renderFn(BindingsTab, {})
    ;(find(tree, (el) => el.type === Button)[0].props.onClick as () => void)()
  }

  it.each([
    '{"alice":"key_demo"}',
    '{"alice":[1]}',
    '{"alice":null}',
    '{"alice":{"k":["key_demo"]}}',
    '[]',
  ])('blocks %s with an inline error and sends no PUT', (text) => {
    h.queryData.bindings = { bindings: { alice: ['key_demo'] } }
    type(text)
    clickSave()
    const tree = renderFn(BindingsTab, {})
    expect(h.mutations[0].mutate).not.toHaveBeenCalled()
    expect(apiMock).not.toHaveBeenCalled()
    const html = renderToStaticMarkup(tree as ReactElement)
    expect(html).toContain('role="alert"')
    expect(html).toContain('aria-invalid="true"')
  })

  it('submits the normalized map and warns when the server drops entries', async () => {
    type('{" alice ":["key_demo"," key_two "]}')
    clickSave()
    // 提交的是规整后的映射。
    const call = h.mutations[0].mutate.mock.calls[0]
    expect(call[0]).toEqual({ alice: ['key_demo', 'key_two'] })

    // PUT 的请求体就是这份映射。
    apiMock.mockResolvedValueOnce({ bindings: { alice: ['key_demo'] } })
    await h.mutations[0].options.mutationFn(call[0])
    expect(apiMock).toHaveBeenCalledWith('/api/panel/gv/bindings', {
      method: 'PUT',
      body: JSON.stringify({ bindings: { alice: ['key_demo', 'key_two'] } }),
    })

    // 服务端丢掉了 key_two：不能只说「已保存」。
    h.active = true
    h.cursor = 0
    h.mutations[0].options.onSuccess?.(
      { bindings: { alice: ['key_demo'] } },
      call[0]
    )
    h.active = false
    expect(toast.success).not.toHaveBeenCalled()
    expect(toast.warning).toHaveBeenCalled()
    const html = renderToStaticMarkup(renderFn(BindingsTab, {}) as ReactElement)
    expect(html).toContain('「alice」的 Key「key_two」被丢弃')
  })

  it('says 已保存 only when the server kept exactly what was sent', () => {
    type('{"alice":["key_demo"]}')
    clickSave()
    const vars = h.mutations[0].mutate.mock.calls[0][0]
    h.mutations[0].options.onSuccess?.(
      { bindings: { alice: ['key_demo'] } },
      vars
    )
    expect(toast.success).toHaveBeenCalledWith('已保存')
    expect(toast.warning).not.toHaveBeenCalled()
  })
})

describe('LogsTab preview switch (P2-10)', () => {
  it('collapses the expanded request when the preview customer changes', () => {
    h.queryData.logs = {
      pages: [
        {
          items: [{ request_id: 'session-alice', created_at: null }],
          next_cursor: null,
          bound_keys: 1,
        },
      ],
    }
    const rowOpen = (as: string) => {
      // 换客户时组件在渲染期 setState 再渲染一次（React 的做法），这里照做。
      renderFn(LogsTab, { as })
      const tree = renderFn(LogsTab, { as })
      return find(
        tree,
        (el) => (el.props as { row?: unknown }).row !== undefined
      )[0].props as { open: boolean; onToggle: () => void }
    }
    const row = rowOpen('alice')
    expect(row.open).toBe(false)
    h.active = true
    row.onToggle()
    h.active = false
    expect(rowOpen('alice').open).toBe(true)
    expect(rowOpen('bob').open).toBe(false)
  })
})
