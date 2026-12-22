import type { ReactElement, ReactNode } from 'react'
import type { Vm } from '@/types/panel-vm'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { VmTable } from './vm-list-table'
import { useTableColumns } from './vm-table-columns'

// Round 2 P2-3：Shift+Enter 与详情按钮是交互路径，SSR 看不到；这里用轻量 hooks 驱动
// 直接调用组件函数，拿到行的回调后手动触发。
const h = vi.hoisted(() => ({
  active: false,
  states: [] as unknown[],
  refs: [] as Array<{ current: unknown }>,
  memos: [] as Array<{ value: unknown; deps?: readonly unknown[] }>,
  cursor: { s: 0, r: 0, m: 0 },
  ctx: null as null | Record<string, unknown>,
}))
const sameDeps = (prev?: readonly unknown[], next?: readonly unknown[]) =>
  !!prev &&
  !!next &&
  prev.length === next.length &&
  prev.every((v, i) => Object.is(v, next[i]))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useContext: () => null,
    useState: (initial: unknown) => {
      if (!h.active) return actual.useState(initial as never)
      const idx = h.cursor.s++
      if (idx >= h.states.length) {
        h.states[idx] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        h.states[idx],
        (next: unknown) => {
          h.states[idx] =
            typeof next === 'function'
              ? (next as (p: unknown) => unknown)(h.states[idx])
              : next
        },
      ] as const
    },
    useRef: (initial: unknown) => {
      if (!h.active) return actual.useRef(initial)
      const idx = h.cursor.r++
      if (idx >= h.refs.length) h.refs[idx] = { current: initial }
      return h.refs[idx]
    },
    useMemo: (fn: () => unknown, deps?: readonly unknown[]) => {
      if (!h.active) return actual.useMemo(fn, deps as unknown[])
      const idx = h.cursor.m++
      const prev = h.memos[idx]
      if (prev && sameDeps(prev.deps, deps)) return prev.value
      const value = fn()
      h.memos[idx] = { value, deps }
      return value
    },
    useCallback: (fn: unknown, deps?: readonly unknown[]) => {
      if (!h.active) return actual.useCallback(fn as never, deps as unknown[])
      const idx = h.cursor.m++
      const prev = h.memos[idx]
      if (prev && sameDeps(prev.deps, deps)) return prev.value
      h.memos[idx] = { value: fn, deps }
      return fn
    },
    useReducer: (reducer: unknown, initial: unknown) =>
      h.active
        ? [initial, () => {}]
        : actual.useReducer(reducer as never, initial as never),
    useSyncExternalStore: (
      subscribe: unknown,
      getSnapshot: () => unknown,
      getServerSnapshot?: () => unknown
    ) =>
      h.active
        ? getSnapshot()
        : actual.useSyncExternalStore(
            subscribe as never,
            getSnapshot,
            getServerSnapshot
          ),
    useLayoutEffect: (...args: Parameters<typeof actual.useLayoutEffect>) =>
      h.active ? undefined : actual.useLayoutEffect(...args),
    useEffect: (...args: Parameters<typeof actual.useEffect>) =>
      h.active ? undefined : actual.useEffect(...args),
  }
})
vi.mock('@tanstack/react-query', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@tanstack/react-query')>()),
  useQueryClient: () => ({}),
  useQuery: () => ({ data: undefined }),
  useMutation: () => ({ mutate: vi.fn(), isPending: false }),
}))
vi.mock('./vm-actions-context', async (importOriginal) => ({
  ...(await importOriginal<typeof import('./vm-actions-context')>()),
  useVmActions: () => h.ctx,
  useOptionalVmActions: () => h.ctx,
}))
vi.mock('@/hooks/use-mobile', () => ({ useIsMobile: () => false }))

type El = ReactElement<Record<string, unknown> & { children?: ReactNode }>
function find(node: unknown, pred: (el: El) => boolean, out: El[] = []) {
  if (!node || typeof node !== 'object') return out
  if (Array.isArray(node)) {
    for (const c of node) find(c, pred, out)
    return out
  }
  const el = node as El
  if (el.props && pred(el)) out.push(el)
  find(el.props?.children, pred, out)
  return out
}
function renderFn<P, R>(C: (p: P) => R, props: P) {
  h.active = true
  h.cursor = { s: 0, r: 0, m: 0 }
  try {
    return C(props)
  } finally {
    h.active = false
  }
}
const VMS: Vm[] = [
  { id: 'vm-01', email: 'a@example.com', has_token: true, schedulable: true },
  { id: 'vm-02', email: 'b@example.com', has_token: true, schedulable: true },
]

const openDetail = vi.fn()
beforeEach(() => {
  h.states = []
  h.refs = []
  h.memos = []
  openDetail.mockReset()
})
const ctx = (readOnly: boolean) => ({
  openDetail,
  openSupplierTag: vi.fn(),
  openSubscriptionExpiry: vi.fn(),
  readOnly,
})
describe('slot list opens the drawer instead of the privileged detail page', () => {
  it.each([true, false])(
    'readOnly=%s keeps quick look and blocks direct navigation',
    (readOnly) => {
      h.ctx = ctx(readOnly)
      const onOpen = vi.fn()
      const tree = renderFn(VmTable, {
        vms: VMS,
        columns: renderFn(() => useTableColumns('all'), {}),
        sort: [],
        onSortChange: vi.fn(),
        onPageChange: vi.fn(),
        onOpen,
      })
      const row = find(tree, (el) => 'r' in el.props && 'onOpen' in el.props)[0]
      type Component = (props: El['props']) => ReactNode
      const rowBody = renderFn(
        (row.type as unknown as { type: Component }).type,
        row.props
      )
      const account = find(
        rowBody,
        (el) => 'onOpen' in el.props && 'showSlotCode' in el.props
      )[0]
      expect(account.props.readOnly).toBe(readOnly)
      const cell = renderFn(account.type as Component, account.props)
      const trigger = find(
        cell,
        (el) => el.props['data-vm-open'] === VMS[0].id
      )[0]
      ;(trigger.props.onClick as () => void)()
      expect(onOpen).toHaveBeenCalledWith(VMS[0])
      expect(trigger.props.onKeyDown).toBeUndefined()
      expect(openDetail).not.toHaveBeenCalled()
    }
  )
})
