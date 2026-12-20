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
      onSuccess?: (data: unknown, vars: unknown) => unknown
    }
    mutate: ReturnType<typeof vi.fn>
  }>,
  queryData: {} as Record<string, unknown>,
  pending: false,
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
    // 这组测试只驱动单个组件；真实 QueryClient 下的重挂与读写时序见 bindings-save-race.test.tsx。
    useQueryClient: () => ({
      invalidateQueries: vi.fn(async () => {}),
      cancelQueries: vi.fn(async () => {}),
      setQueryData: vi.fn(),
      isMutating: () => (h.pending ? 1 : 0),
      isFetching: () => 0,
      prefetchQuery: vi.fn(async () => {}),
      resetQueries: vi.fn(async () => {}),
      getQueryState: (key: readonly unknown[]) => ({
        status: 'success',
        fetchStatus: 'idle',
        data: h.queryData[String(key[2])],
      }),
    }),
    useIsMutating: () => (h.pending ? 1 : 0),
    useQuery: (opts: { queryKey: readonly unknown[] }) => ({
      data: h.queryData[String(opts.queryKey[2])],
      status: 'success',
      fetchStatus: 'idle',
      isLoading: false,
      isFetching: false,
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
      return { mutate, isPending: h.pending }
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
  // 已读到的绑定表（合法空表）；可编辑判定要求有一份已确认的整表。
  h.queryData = { bindings: { bindings: {} } }
  h.pending = false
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
    expect(call[0]).toMatchObject({
      bindings: { alice: ['key_demo', 'key_two'] },
    })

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
    await h.mutations[0].options.onSuccess?.(
      { bindings: { alice: ['key_demo'] } },
      call[0]
    )
    h.active = false
    expect(toast.success).not.toHaveBeenCalled()
    expect(toast.warning).toHaveBeenCalled()
    const html = renderToStaticMarkup(renderFn(BindingsTab, {}) as ReactElement)
    expect(html).toContain('「alice」的 Key「key_two」被丢弃')
  })

  it('says 已保存 only when the server kept exactly what was sent', async () => {
    type('{"alice":["key_demo"]}')
    clickSave()
    const vars = h.mutations[0].mutate.mock.calls[0][0]
    await h.mutations[0].options.onSuccess?.(
      { bindings: { alice: ['key_demo'] } },
      vars
    )
    expect(toast.success).toHaveBeenCalledWith('已保存')
    expect(toast.warning).not.toHaveBeenCalled()
  })
})

// Round 2 P1-2 / P2-5：超过后端 64 KiB 读取上限、或顶层客户名重复，都在发 PUT 前拦下。
describe('BindingsTab pre-submit guards (Round 2)', () => {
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

  it('rejects a valid map whose PUT body exceeds 65,536 bytes, with 0 PUTs', () => {
    const big: Record<string, string[]> = {}
    for (let i = 0; i < 1300; i += 1) {
      big[`customer_${String(i).padStart(5, '0')}`] = [
        `key_${String(i).padStart(32, '0')}`,
      ]
    }
    const bytes = new TextEncoder().encode(
      JSON.stringify({ bindings: big })
    ).length
    expect(bytes).toBeGreaterThan(65536)
    type(JSON.stringify(big))
    clickSave()
    const tree = renderFn(BindingsTab, {})
    expect(h.mutations[0].mutate).not.toHaveBeenCalled()
    expect(apiMock).not.toHaveBeenCalled()
    const html = renderToStaticMarkup(tree as ReactElement)
    expect(html).toContain('role="alert"')
    expect(html).toContain(`提交内容 ${bytes} 字节`)
    expect(html).toContain('上限 65536 字节')
  })

  it.each([
    '{"alice":["key_1"],"alice":["key_2"]}',
    '{"alice":["key_1"],"a\\u006cice":["key_2"]}',
  ])('rejects duplicate top-level names in %s, with 0 PUTs', (text) => {
    type(text)
    clickSave()
    const tree = renderFn(BindingsTab, {})
    expect(h.mutations[0].mutate).not.toHaveBeenCalled()
    expect(apiMock).not.toHaveBeenCalled()
    const html = renderToStaticMarkup(tree as ReactElement)
    expect(html).toContain('role="alert"')
    expect(html).toContain('客户用户名「alice」出现了不止一次')
  })
})

// Round 2 P2-6：慢 PUT 期间锁定输入；回包只清掉与提交时相同的草稿。
describe('BindingsTab slow save (Round 2 P2-6)', () => {
  const textarea = () =>
    find(renderFn(BindingsTab, {}), (el) => el.type === Textarea)[0]
  const type = (text: string) =>
    (textarea().props.onChange as (e: { target: { value: string } }) => void)({
      target: { value: text },
    })
  const clickSave = () => {
    const tree = renderFn(BindingsTab, {})
    ;(find(tree, (el) => el.type === Button)[0].props.onClick as () => void)()
  }
  const succeed = async (vars: unknown) => {
    h.active = true
    h.cursor = 0
    try {
      await h.mutations[0].options.onSuccess?.(
        { bindings: { alice: ['key_1'] } },
        vars
      )
    } finally {
      h.active = false
    }
  }

  it('locks the textarea while the PUT is pending', () => {
    expect(textarea().props.disabled).toBe(false)
    h.pending = true
    expect(textarea().props.disabled).toBe(true)
    const saveBtn = find(renderFn(BindingsTab, {}), (el) => el.type === Button)
    expect(saveBtn[0].props.disabled).toBe(true)
  })

  it('refuses edits made while a PUT is in flight and shows the saved table', async () => {
    type('{"alice":["key_1"]}')
    clickSave()
    const { mutate, options } = h.mutations[0]
    const vars = mutate.mock.calls[0][0]
    expect(vars).toEqual({ bindings: { alice: ['key_1'] } })
    // 即使绕过 disabled（如程序化输入），保存期间的修改也不接受：它基于的表马上就过时了。
    h.pending = true
    type('{"alice":["key_2"]}')
    expect(textarea().props.value).toBe('{"alice":["key_1"]}')
    h.pending = false
    h.queryData.bindings = { bindings: { alice: ['key_1'] } }
    h.active = true
    h.cursor = 0
    try {
      await options.onSuccess?.({ bindings: { alice: ['key_1'] } }, vars)
    } finally {
      h.active = false
    }
    expect(textarea().props.value).toBe(
      JSON.stringify({ alice: ['key_1'] }, null, 2)
    )
    expect(mutate).toHaveBeenCalledTimes(1)
  })

  it('clears the draft when nothing changed during the save', async () => {
    h.queryData.bindings = { bindings: { alice: ['key_1'] } }
    type('{"alice":["key_1"],"bob":[]}')
    clickSave()
    const vars = h.mutations[0].mutate.mock.calls[0][0]
    await succeed(vars)
    // 草稿清空后回到服务端数据。
    expect(textarea().props.value).toBe(
      JSON.stringify({ alice: ['key_1'] }, null, 2)
    )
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
