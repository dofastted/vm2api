import type { ReactElement, ReactNode } from 'react'
import type { Vm } from '@/types/panel-vm'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { VmHeatmapMatrix } from './vm-heatmap-matrix'
import { VmTable } from './vm-list-table'

// Round 2 P2-3：Shift+Enter 与详情按钮是交互路径，SSR 看不到；这里用轻量 hooks 驱动
// 直接调用组件函数，拿到行 / 卡片的回调后手动触发。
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
function texts(node: unknown, out: string[] = []): string[] {
  if (typeof node === 'string') out.push(node)
  else if (Array.isArray(node)) for (const c of node) texts(c, out)
  else if (node && typeof node === 'object') {
    texts((node as El).props?.children, out)
  }
  return out
}
function renderFn<P>(C: (p: P) => ReactNode, props: P) {
  h.active = true
  h.cursor = { s: 0, r: 0, m: 0 }
  try {
    return C(props) as ReactNode
  } finally {
    h.active = false
  }
}
/** memo(Component) 的元素：取出内层函数再调用一次（行组件本身没有 hook）。 */
function expand(el: El): ReactNode {
  const type = el.type as unknown as
    ((p: unknown) => ReactNode) | { type: (p: unknown) => ReactNode }
  return typeof type === 'function' ? type(el.props) : type.type(el.props)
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
const shiftEnter = () => {
  const target = {}
  return {
    key: 'Enter',
    shiftKey: true,
    target,
    currentTarget: target,
    preventDefault: vi.fn(),
  }
}

describe('Round 2 P2-3 list table detail triggers', () => {
  const rowsOf = () =>
    find(renderFn(VmTable, { vms: VMS }), (el) => 'onRunRowAction' in el.props)

  it('viewer rows: no detail button, Shift+Enter inert, expansion still works', () => {
    h.ctx = ctx(true)
    let rows = rowsOf()
    expect(rows).toHaveLength(2)
    expect(rows[0].props.onOpenDetail).toBeUndefined()
    const row = expand(rows[0])
    expect(
      find(row, (el) => el.props['aria-label'] === '打开 vm-01 详情页')
    ).toEqual([])
    const prod = find(row, (el) => 'onPrimaryShiftEnter' in el.props)[0]
    expect(prod.props.onPrimaryShiftEnter).toBeUndefined()
    // 主按钮照常展开明细。
    ;(rows[0].props.onRunRowAction as (e: unknown, vm: Vm) => void)(
      { shiftKey: false },
      VMS[0]
    )
    rows = rowsOf()
    expect(rows[0].props.open).toBe(true)
    expect(openDetail).not.toHaveBeenCalled()
  })

  it('admin rows keep the detail button and Shift+Enter (control)', () => {
    h.ctx = ctx(false)
    const rows = rowsOf()
    const row = expand(rows[0])
    const btn = find(
      row,
      (el) => el.props['aria-label'] === '打开 vm-01 详情页'
    )[0]
    ;(btn.props.onClick as () => void)()
    const prod = find(row, (el) => 'onPrimaryShiftEnter' in el.props)[0]
    ;(prod.props.onPrimaryShiftEnter as () => void)()
    expect(openDetail).toHaveBeenCalledTimes(2)
    expect(openDetail).toHaveBeenCalledWith(VMS[0])
  })
})

describe('Round 2 P2-3 heatmap detail triggers', () => {
  const grid = () => {
    const tree = renderFn(VmHeatmapMatrix, { vms: VMS })
    return {
      tree,
      section: find(tree, (el) => 'onCardKeyDown' in el.props)[0],
    }
  }

  it('viewer: Shift+Enter on a card does not open details, hint omits it', () => {
    h.ctx = ctx(true)
    const { tree, section } = grid()
    const e = shiftEnter()
    ;(section.props.onCardKeyDown as (e: unknown, vm: Vm) => void)(e, VMS[0])
    expect(openDetail).not.toHaveBeenCalled()
    expect(e.preventDefault).not.toHaveBeenCalled()
    expect(texts(tree).join('')).not.toContain('详情页')
  })

  it('admin: Shift+Enter opens details and the hint mentions it (control)', () => {
    h.ctx = ctx(false)
    const { tree, section } = grid()
    ;(section.props.onCardKeyDown as (e: unknown, vm: Vm) => void)(
      shiftEnter(),
      VMS[0]
    )
    expect(openDetail).toHaveBeenCalledWith(VMS[0])
    expect(texts(tree).join('')).toContain('详情页')
  })
})
